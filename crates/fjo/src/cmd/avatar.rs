//! `avatar set|remove`, of `fjo repo`, `fjo org` and `fjo user`: one implementation for the three.
//!
//! Forgejo takes the picture as base64 in a JSON body and answers a `500` to one it cannot
//! use, with the reason only for administrators and in its log. What it checks is therefore
//! checked here as far as it can be known: that there is an image, in one of the four formats it
//! takes. The largest width and height are the instance's own setting (`AVATAR_MAX_WIDTH` and
//! `AVATAR_MAX_HEIGHT`, 4096 each unless changed) and no route tells them, so a larger image is
//! sent, and named as the likely cause when it is refused.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::base64;
use forgejo_core::types::RepoSlug;
use forgejo_model::{UpdateRepoAvatarOption, UpdateUserAvatarOption};

use crate::args::YesArg;
use crate::cmd::support::{self, Emit, FileArg, usage};

/// What Forgejo accepts in each direction unless the instance says otherwise.
const DEFAULT_LIMIT: u32 = 4096;

/// The most that is read of a file: what the largest image Forgejo takes unless told otherwise has
/// uncompressed, 4 bytes for each pixel. Forgejo has no limit of its own on what this route is
/// sent (`AVATAR_MAX_FILE_SIZE` is for the web form and the pictures it fetches itself).
const MOST: u64 = 4 * 4096 * 4096;

/// `W` is the argument that says whose avatar, for a group whose commands take one.
#[derive(Debug, Subcommand)]
pub enum Cmd<W: ClapArgs = Nobody> {
    /// Set the avatar to an image: a PNG, JPEG, GIF or WebP file
    #[command(long_about = "\
Set the avatar to an image: a PNG, JPEG, GIF or WebP file, or - for stdin.

By default Forgejo refuses an image wider or higher than 4096 pixels. One of 256 KiB or more is
cropped to a square, scaled down and stored without its animation, unless that would make the file
larger; a smaller one is kept as it is.")]
    Set(SetArgs<W>),
    /// Remove the avatar, going back to the default one
    Remove(RemoveArgs<W>),
}

/// No argument: the repository comes from `-R` or the checkout, and the account is your own.
#[derive(Debug, Clone, ClapArgs)]
pub struct Nobody {}

#[derive(Debug, ClapArgs)]
pub struct SetArgs<W: ClapArgs> {
    #[command(flatten)]
    pub whose: W,
    /// The image; `-` reads stdin
    #[arg(value_name = "FILE")]
    pub file: FileArg,
}

#[derive(Debug, ClapArgs)]
pub struct RemoveArgs<W: ClapArgs> {
    #[command(flatten)]
    pub whose: W,
    #[command(flatten)]
    pub yes: YesArg,
}

impl<W: ClapArgs> Cmd<W> {
    /// The argument that says whose avatar.
    pub fn whose(&self) -> &W {
        match self {
            Self::Set(a) => &a.whose,
            Self::Remove(a) => &a.whose,
        }
    }

    /// The image to set, read and checked before any request; `None` for `remove`.
    pub fn image(&self) -> Result<Option<Image>> {
        match self {
            Self::Set(a) => Image::read(&a.file).map(Some),
            Self::Remove(_) => Ok(None),
        }
    }
}

/// Whose avatar.
#[derive(Debug, Clone, Copy)]
pub enum Of<'a> {
    Repo(&'a RepoSlug),
    Org(&'a str),
    /// The account the request is made as: yours, or the one named with `--sudo`.
    User(Option<&'a str>),
}

impl Of<'_> {
    /// "the avatar of o/r", "your avatar".
    fn avatar(&self) -> String {
        match self {
            Self::Repo(slug) => format!("the avatar of {slug}"),
            Self::Org(name) | Self::User(Some(name)) => format!("the avatar of {name}"),
            Self::User(None) => "your avatar".to_owned(),
        }
    }

    async fn update(&self, api: &Api, image: String) -> Result<()> {
        let image = Some(image);
        match self {
            Self::Repo(slug) => {
                let body = UpdateRepoAvatarOption { image };
                api.repo().update_avatar(&slug.owner, &slug.name, &body).await
            }
            Self::Org(org) => api.org().update_avatar(org, &UpdateUserAvatarOption { image }).await,
            Self::User(_) => api.user().update_avatar(&UpdateUserAvatarOption { image }).await,
        }
    }

    async fn delete(&self, api: &Api) -> Result<()> {
        match self {
            Self::Repo(slug) => api.repo().delete_avatar(&slug.owner, &slug.name).await,
            Self::Org(org) => api.org().delete_avatar(org).await,
            Self::User(_) => api.user().delete_avatar().await,
        }
    }
}

/// `image` is what [`Cmd::image`] read.
pub async fn run<W: ClapArgs>(
    api: &Api,
    emit: &Emit,
    of: &Of<'_>,
    cmd: &Cmd<W>,
    image: Option<Image>,
) -> Result<()> {
    match (cmd, image) {
        (Cmd::Set(_), Some(image)) => {
            of.update(api, base64::encode(&image.bytes)).await.map_err(|e| image.refused(e))?;
            emit.done(&format!("set {}", of.avatar()));
        }
        (Cmd::Set(_), None) => return Err(usage("there is no image to set")),
        (Cmd::Remove(a), _) => {
            support::confirm(a.yes, support::Action::Fragment(&format!("remove {}", of.avatar())))?;
            of.delete(api).await?;
            // Forgejo answers the same whether or not one was uploaded: say what holds either way.
            emit.done(&format!("{} is the default one", of.avatar()));
        }
    }
    Ok(())
}

/// An image file in a format Forgejo takes.
#[derive(Debug)]
pub struct Image {
    bytes: Vec<u8>,
    format: Format,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Image {
    fn read(file: &FileArg) -> Result<Self> {
        let format_of = |bytes: &[u8]| {
            Format::of(bytes).ok_or_else(|| {
                usage(format!(
                    "<FILE> {file} is not a PNG, JPEG, GIF or WebP image, and Forgejo takes no \
                     other as an avatar; nothing was sent"
                ))
            })
        };
        let checked = |head: &[u8]| format_of(head).map(drop);
        let bytes = support::value_file::read_bytes("<FILE>", file, MOST, checked)?;
        let format = format_of(&bytes)?;
        Ok(Self { bytes, format })
    }

    /// `e`, with what may be wrong with this image when it is the `500` Forgejo gives for every
    /// image it cannot use, without the reason.
    fn refused(&self, e: Error) -> Error {
        if !support::gave_no_reason(&e) {
            return e;
        }
        let size = self.format.size(&self.bytes);
        e.with_hint(match size {
            Some((w, h)) if w.max(h) > DEFAULT_LIMIT => format!(
                "Forgejo does not say why; this image is {w}x{h} pixels, and it refuses one wider \
                 or higher than {DEFAULT_LIMIT} unless the instance allows more"
            ),
            _ => "Forgejo does not say why; it answers like this to an image it cannot read, such \
                  as a damaged file or an animated WebP of 256 KiB or more. Try it as a PNG"
                .to_owned(),
        })
    }
}

impl Format {
    /// By the first bytes, as Forgejo does; a file's name says nothing to it.
    fn of(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else {
            None
        }
    }

    /// Width and height as the header has them. `None` where it is cut short.
    fn size(self, bytes: &[u8]) -> Option<(u32, u32)> {
        let be = |at: usize, len: usize| number(bytes.get(at..at.checked_add(len)?)?.iter());
        let le = |at: usize, len: usize| number(bytes.get(at..at.checked_add(len)?)?.iter().rev());
        match self {
            Self::Png => Some((be(16, 4)?, be(20, 4)?)),
            Self::Gif => Some((le(6, 2)?, le(8, 2)?)),
            // The first chunk: the extended header, a lossy key frame, or a lossless image. The
            // last two have 14 bits for each direction.
            Self::Webp => match bytes.get(12..16)? {
                b"VP8X" => Some((le(24, 3)? + 1, le(27, 3)? + 1)),
                b"VP8 " if bytes.get(23..26) == Some(b"\x9d\x01\x2a") => {
                    Some((le(26, 2)? & 0x3fff, le(28, 2)? & 0x3fff))
                }
                b"VP8L" if bytes.get(20) == Some(&0x2f) => {
                    let both = le(21, 4)?;
                    Some(((both & 0x3fff) + 1, ((both >> 14) & 0x3fff) + 1))
                }
                _ => None,
            },
            Self::Jpeg => {
                // Segment after segment, each `FF`, its kind and its length, to the frame header.
                let mut at = 2;
                loop {
                    let kind = be(at, 2)?;
                    match kind {
                        0xffc4 | 0xffc8 | 0xffcc => {}
                        0xffc0..=0xffcf => return Some((be(at + 7, 2)?, be(at + 5, 2)?)),
                        0xff00.. => {}
                        _ => return None,
                    }
                    at += 2 + usize::try_from(be(at + 2, 2)?).ok()?;
                }
            }
        }
    }
}

/// The number whose bytes these are, the most significant first.
fn number<'a>(bytes: impl Iterator<Item = &'a u8>) -> Option<u32> {
    bytes.map(|b| u32::from(*b)).reduce(|n, b| (n << 8) | b)
}

#[cfg(test)]
mod tests;
