//! Files on their way to and from the server as attachments. Nothing here reads one into memory.
//!
//! # Uploads stream
//!
//! `forgejo_core::http::multipart` builds the body from a [`Part::file`], which is read as a
//! stream, so a 2 GB asset never lands in RAM. [`upload`] hands the client a `Part` and a
//! [`Progress`] rather than bytes.
//!
//! # Upload errors are returned untouched
//!
//! Forgejo counts LFS objects, packages and attachments against one quota and answers 413 when it
//! is used up. `ErrorKind::QuotaExceeded` already renders that with a remedy, so wrapping it in a
//! local "upload failed" would throw away both the reason and the remedy.
//!
//! # Attachments are downloaded from the web root, not from the API
//!
//! No API route returns an attachment's bytes: `GET …/assets/{id}` answers with JSON metadata.
//! Downloads go to `Attachment.browser_download_url`, under the instance's *web* root. See
//! [`web_get`] for how that is reached.

use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::{Error, Resource, Result};
use forgejo_core::http::{ByteStream, Part, Progress, redact};
use forgejo_model::{Attachment, AttachmentType};
use futures::StreamExt;

use super::glob::{self, Glob};
use super::resolve::{self, Matching, Miss, Noun, same_name_ci};
use super::{Emit, usage};
use crate::args::{Refusal, bytes};
use crate::output::{self, Dest, Term, escape};

// ---------------------------------------------------------------------------------- upload

/// Refuse a path that is missing, a directory or unreadable, before anything is created for it.
pub fn check_readable(path: &Path) -> Result<()> {
    let cannot = |e: std::io::Error| usage(format!("cannot attach {}: {e}", path.display()));
    let meta = std::fs::metadata(path).map_err(cannot)?;
    if meta.is_dir() {
        return Err(usage(format!(
            "{} is a directory; name the files instead (a shell glob such as ./dist/* expands to \
             them)",
            path.display()
        )));
    }
    // Only a regular file: opening a FIFO waits for whoever writes to it.
    if meta.is_file() {
        std::fs::File::open(path).map_err(cannot)?;
    }
    Ok(())
}

/// The value parser for the name of an attachment: one a download can save it under.
pub fn file_name(s: &str) -> std::result::Result<String, Refusal> {
    if s.trim().is_empty() {
        return Err(Refusal::new("the name of a file cannot be empty"));
    }
    if s.contains(['/', '\\']) || matches!(s.trim(), "." | "..") {
        return Err(Refusal::new(format!("{s:?} is not the name of a file")));
    }
    Ok(s.to_owned())
}

/// Upload the file at `path` as `name`, with a progress bar on a terminal. `send` makes the
/// request, from the multipart [`Part`] (the field `attachment`, which every attachment route
/// reads) and the [`Progress`] that drives the bar.
pub async fn upload<T, F, Fut>(term: &Term, path: &Path, name: &str, send: F) -> Result<T>
where
    F: FnOnce(Part, Progress) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let bar = ProgressBar::new(term, name, std::fs::metadata(path).ok().map(|m| m.len()));
    let part = Part::file("attachment", path.to_path_buf()).with_filename(name.to_owned());
    let result = send(part, bar.hook()).await;
    bar.finish();
    result
}

/// An `indicatif` bar on a terminal, and nothing at all otherwise.
///
/// A progress bar drawn into a pipe becomes thousands of carriage-return-separated lines in a CI
/// log, so this is a no-op unless stdout is a terminal. It also draws to **stderr**, so
/// `fjo release upload … --json` stays parseable while the bar is running.
struct ProgressBar(Option<indicatif::ProgressBar>);

impl ProgressBar {
    fn new(term: &Term, name: &str, total: Option<u64>) -> Self {
        if !term.tty {
            return Self(None);
        }
        let bar = match total {
            Some(n) => indicatif::ProgressBar::new(n),
            // An unknown length (a stream) gets a spinner rather than a bar that never fills.
            None => indicatif::ProgressBar::new_spinner(),
        };
        bar.set_style(
            indicatif::ProgressStyle::with_template(
                "{msg} {bar:30} {bytes}/{total_bytes} {bytes_per_sec}",
            )
            .unwrap_or_else(|_| indicatif::ProgressStyle::default_bar()),
        );
        bar.set_message(name.to_owned());
        Self(Some(bar))
    }

    /// A [`Progress`] that drives the bar. Safe to hand to the client either way: with no bar
    /// the callback is absent and the client's counter is the only cost.
    fn hook(&self) -> Progress {
        match &self.0 {
            None => Progress::new(),
            Some(bar) => {
                let bar = bar.clone();
                Progress::new().with_callback(move |sent, total| {
                    if let Some(t) = total {
                        bar.set_length(t);
                    }
                    bar.set_position(sent);
                })
            }
        }
    }

    fn set(&self, received: u64) {
        if let Some(bar) = &self.0 {
            bar.set_position(received);
        }
    }

    fn finish(&self) {
        if let Some(bar) = &self.0 {
            bar.finish_and_clear();
        }
    }
}

// ------------------------------------------------------------------------- what to download

/// What a set of attachments belongs to, for messages.
#[derive(Clone, Copy)]
pub struct Holder<'a> {
    /// What one is called here: `asset`.
    pub noun: Noun,
    /// What they are attached to: `v1.0.0`.
    pub name: &'a str,
    /// What reaches one of two of the same name by its id, given that of the first.
    pub apart: &'a dyn Fn(&str) -> String,
}

/// The attachments `patterns` pick, in the server's order: all of them when there are none, which
/// may be none at all.
///
/// Each pattern is a name first, looked up as every name is (ignoring case, an exact match
/// winning), and a [`Glob`] when nothing has that name. Patterns that pick nothing between them are a
/// usage error, because the exit code is what a script checks.
///
/// Two that would be saved to one file are refused before either is.
pub fn select<'a>(
    holder: &Holder<'_>,
    items: &'a [Attachment],
    patterns: &[String],
) -> Result<Vec<&'a Attachment>> {
    let picked = pick(holder, items, patterns)?;
    one_file_each(holder, &picked, cfg!(any(windows, target_os = "macos")))?;
    Ok(picked)
}

fn pick<'a>(
    holder: &Holder<'_>,
    items: &'a [Attachment],
    patterns: &[String],
) -> Result<Vec<&'a Attachment>> {
    if patterns.is_empty() {
        return Ok(items.iter().collect());
    }
    let mut named: Vec<&Attachment> = Vec::new();
    let mut globs: Vec<Glob> = Vec::new();
    // Said only when nothing is picked: with another pattern picking something, a glob that cannot
    // be read is no more a failure than a name that is not there.
    let mut unread = String::new();
    for pattern in patterns {
        match resolve::pick(items, pattern, |a| a.name.as_str(), Matching::IgnoreCase) {
            Ok(one) => named.push(one),
            Err(Miss::None { .. }) if glob::is_glob(pattern) => match Glob::new(pattern) {
                Ok(glob) => globs.push(glob),
                Err(why) => unread = format!(" ({why})"),
            },
            Err(Miss::None { .. }) => {}
            Err(ambiguous) => return Err(holder.refuse(ambiguous, pattern)),
        }
    }
    let wanted = |a: &Attachment| {
        named.iter().any(|n| n.id == a.id) || globs.iter().any(|g| g.matches_name(&a.name))
    };
    let picked: Vec<&Attachment> = items.iter().filter(|a| wanted(a)).collect();
    if picked.is_empty() {
        let mut names: Vec<&str> = items.iter().map(|a| a.name.as_str()).collect();
        names.sort_unstable();
        return Err(usage(format!(
            "no {} of {} matches {}{unread}; it has: {}",
            holder.noun.one,
            holder.name,
            patterns.join(", "),
            if names.is_empty() { "none".to_owned() } else { names.join(", ") }
        )));
    }
    Ok(picked)
}

/// Refuse two of `picked` that [`Save::destination`] would give one file. `folds` is whether the
/// file system takes `A.tgz` and `a.tgz` for one name.
fn one_file_each(holder: &Holder<'_>, picked: &[&Attachment], folds: bool) -> Result<()> {
    let same = |a: &str, b: &str| a == b || folds && same_name_ci(a, b);
    for (i, a) in picked.iter().enumerate() {
        let clash =
            picked[..i].iter().find(|b| match (last_segment(&a.name), last_segment(&b.name)) {
                (Some(a), Some(b)) => same(&a, &b),
                _ => false,
            });
        let Some(b) = clash else { continue };
        if a.name == b.name {
            let hits = picked.iter().copied().filter(|other| other.name == a.name).collect();
            return Err(holder.refuse(Miss::Ambiguous { hits }, &a.name));
        }
        return Err(usage(format!(
            "{} has {} called {:?} and {:?}, which would be saved to one file; pick one of them \
             with -p/--pattern",
            holder.name, holder.noun.many, b.name, a.name
        )));
    }
    Ok(())
}

impl Holder<'_> {
    /// The one of `items` called exactly `name`, for a command that changes or deletes it. Forgejo
    /// keeps `a.txt` and `A.txt` apart, so a `delete` typed twice would otherwise take the other.
    pub fn named<'a>(&self, items: &'a [Attachment], name: &str) -> Result<&'a Attachment> {
        resolve::pick(items, name, |a| a.name.as_str(), Matching::Exact)
            .map_err(|miss| self.refuse(miss, name))
    }

    /// The refusal of `name`, which is not the name of exactly one attachment.
    fn refuse(&self, miss: Miss<'_, Attachment>, name: &str) -> Error {
        miss.refusal(self.noun, name, &self.name, |a| a.id.to_string(), self.apart)
    }
}

// ------------------------------------------------------------------------- where it is saved

/// Where a download goes, and what becomes of a file that is already there.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct Save {
    /// Directory to write into. Created if missing
    #[arg(short = 'D', long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Write to this file; '-' is stdout. Only with a single download
    #[arg(short = 'O', value_name = "FILE")]
    pub output: Option<String>,

    /// Overwrite files that already exist
    #[arg(long, conflicts_with = "skip_existing")]
    pub clobber: bool,

    /// Leave files that already exist alone
    #[arg(long)]
    pub skip_existing: bool,
}

impl Save {
    /// Where the file the server calls `name` goes: `-O` wins, then `-D`, then the working
    /// directory. Nothing is created yet, so a refusal leaves nothing behind.
    pub fn destination(&self, name: &str) -> Result<Dest> {
        if let Some(out) = &self.output {
            return Ok(if out == "-" { Dest::Stdout } else { Dest::File(PathBuf::from(out)) });
        }
        let dir = self.dir.clone().unwrap_or_else(|| PathBuf::from("."));
        // The nearest part of it that exists, which the rest is created in.
        if let Some(meta) = dir.ancestors().find_map(|a| std::fs::metadata(a).ok())
            && !meta.is_dir()
        {
            return Err(usage(format!("-D/--dir {} is not a directory", dir.display())));
        }
        let base = last_segment(name)
            .ok_or_else(|| usage(format!("the name {name:?} is not a usable file name")))?;
        Ok(Dest::File(dir.join(base)))
    }

    /// Whether to write `dest`. One that exists is refused, unless `--clobber` writes over it or
    /// `--skip-existing` leaves it alone.
    pub fn proceed(&self, term: &Term, dest: &Dest) -> Result<bool> {
        let Dest::File(path) = dest else { return Ok(true) };
        // A dangling symlink is there too: writing through it would create what it points at.
        if self.clobber || std::fs::symlink_metadata(path).is_err() {
            return Ok(true);
        }
        if self.skip_existing {
            super::note(term, &format!("{} exists; skipping", path.display()));
            return Ok(false);
        }
        Err(usage(format!(
            "{} already exists; pass --clobber to overwrite it or --skip-existing to leave it alone",
            path.display()
        )))
    }
}

/// The part of `name` that names a file. The server chose it, so it must not be able to choose the
/// *directory*: `../../.ssh/authorized_keys` would otherwise escape `-D`.
fn last_segment(name: &str) -> Option<String> {
    Path::new(name).file_name().map(|f| f.to_string_lossy().into_owned())
}

/// What a command's downloads have in common: where they are reported, and how.
pub struct Sink<'a> {
    pub emit: &'a mut Emit,
    pub term: &'a Term,
    pub save: &'a Save,
    /// `--force`: write binary data to a terminal.
    pub force: bool,
    /// `--debug`: say which address each file comes from, which is not under the API's root.
    pub debug: bool,
}

impl Sink<'_> {
    /// Download `asset` to `dest`.
    pub async fn fetch(&mut self, api: &Api, asset: &Attachment, dest: &Dest) -> Result<()> {
        // The server does not know how large a file on another host is.
        let external = asset.r#type == AttachmentType::External;
        let size = u64::try_from(asset.size).ok().filter(|_| !external);
        let (mime, body) = web_get(api, asset, self.debug).await?;
        self.save(&mime, body, dest, &asset.name, size).await
    }

    /// Write `body`, which is `name`, to `dest`.
    pub async fn save(
        &mut self,
        mime: &str,
        body: ByteStream,
        dest: &Dest,
        name: &str,
        size: Option<u64>,
    ) -> Result<()> {
        let bar = ProgressBar::new(self.term, name, size);
        let written = self.write(mime, body, dest, &bar).await;
        bar.finish();
        let written = bytes::human(i64::try_from(written?).unwrap_or(i64::MAX));
        match dest {
            // Nothing on stdout: the bytes *are* the output, and a "wrote N bytes" line would be
            // appended to the file the user is piping into.
            Dest::Stdout => {
                super::note(self.term, &format!("wrote {written} of {name} to stdout"));
                Ok(())
            }
            Dest::File(path) => {
                // The server's name for it, and one line whatever is in that.
                let path = path.display().to_string();
                let path = escape::shown_text(self.term, &path).replace('\n', "^J");
                self.emit.text(&format!("Downloaded {path} ({written})\n"))
            }
        }
    }

    /// Copy a byte stream to its destination, refusing to put binary on a terminal.
    ///
    /// The guard runs **before the first byte is written**: a few kilobytes of a tarball
    /// interpreted as terminal input can leave a session needing `reset`.
    async fn write(
        &self,
        mime: &str,
        mut body: ByteStream,
        dest: &Dest,
        bar: &ProgressBar,
    ) -> Result<u64> {
        // Only now that a file has arrived for it, so that a failure leaves no empty directory.
        if self.save.output.is_none()
            && let Some(dir) = &self.save.dir
        {
            std::fs::create_dir_all(dir)
                .map_err(|e| usage(format!("-D/--dir {}: {e}", dir.display())))?;
        }
        let mut sink = output::open_body(mime, dest, self.term, self.force)?;
        let mut total = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            sink.write_all(&chunk)?;
            bar.set(total);
        }
        sink.finish()?;
        Ok(total)
    }
}

/// GET an attachment from its `browser_download_url`. The instance's own is asked for at the
/// configured address with the token; an external one, a link whoever attached it gave, at its
/// own without.
async fn web_get(api: &Api, asset: &Attachment, debug: bool) -> Result<(String, ByteStream)> {
    let client = api.client();
    let given = &asset.browser_download_url;
    let trace = |url: &str| {
        if debug {
            super::warn(&format!("debug: GET {}", redact::url(url)));
        }
    };
    let answer = if asset.r#type == AttachmentType::External {
        trace(given);
        client.external_bytes(given).await
    } else {
        let url = own_asset_path(given, &asset.uuid)
            .map_or_else(|| given.clone(), |path| format!("{}/{path}", client.web_base()));
        trace(&url);
        client.web_bytes(&url).await
    };
    // The address was listed a moment ago, so a 404 is about the file and not about a page this
    // server lacks, which is what the path alone says.
    let (mime, body) = answer.map_err(|e| {
        if !e.is_not_found() {
            return e;
        }
        let e = e.retarget_not_found(Resource::Other("file"), &asset.name, None);
        // The client knows more of a login that signs its requests: the file was asked for as
        // nobody.
        if e.ctx.hint.is_some() {
            return e;
        }
        e.with_hint(
            "it is listed, but its address answers that nothing is there: the file is gone, or \
             you may not read it",
        )
    })?;
    Ok((mime.as_str().to_owned(), body))
}

/// The path of one of the instance's own assets below its root, from the URL the server gives for
/// it: `attachments/UUID`, or `OWNER/REPO/releases/download/TAG/NAME`.
///
/// That URL starts with the server's `ROOT_URL`, which need not be the address fjo reaches it at
/// — in a job that is often an internal `http://forgejo:3000` — so only its end is of use. What
/// comes before is `ROOT_URL`'s own path prefix. `None` for anything else.
fn own_asset_path(url: &str, uuid: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let (_, path) = rest.split(['?', '#']).next()?.split_once('/')?;
    let segments: Vec<&str> = path.split('/').collect();
    let last = |n: usize| segments.len().checked_sub(n).and_then(|at| segments.get(at..));
    let own = match last(2) {
        Some(["attachments", id]) if !id.is_empty() && *id == uuid => last(2),
        _ => last(6).filter(|s| matches!(s, [_, _, "releases", "download", _, _])),
    };
    own.map(|segments| segments.join("/"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::error::render::{Color, render};
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport};

    use super::*;
    use crate::cmd::support::testing;

    const ASSET: Noun =
        Noun { one: "asset", many: "assets", called: "called", keys: "names", field: "name" };
    const RELEASE: Holder<'_> = Holder {
        noun: ASSET,
        name: "v1",
        apart: &|id| resolve::by_id(ASSET, "repos/o/r/releases/3/assets", id),
    };

    fn assets(names: &[&str]) -> Vec<Attachment> {
        let asset = |(i, name): (usize, &&str)| Attachment {
            id: forgejo_core::types::ids::AttachmentId::new(i64::try_from(i).unwrap() + 1),
            name: (*name).to_owned(),
            ..Attachment::default()
        };
        names.iter().enumerate().map(asset).collect()
    }

    fn picks(items: &[Attachment], patterns: &[&str]) -> std::result::Result<Vec<String>, String> {
        let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
        match select(&RELEASE, items, &patterns) {
            Ok(picked) => Ok(picked.iter().map(|a| a.name.clone()).collect()),
            Err(e) => {
                assert_eq!(e.exit_code(), 2, "{e}");
                Err(e.to_string())
            }
        }
    }

    /// Bug this prevents: `-p CHECKSUMS.TXT` finding nothing where `delete-asset` finds the asset,
    /// and a name that holds a glob character not finding itself.
    #[test]
    fn a_pattern_is_a_name_first_and_a_glob_second() {
        let items = assets(&["a.zip", "checksums.txt", "what?.zip", "whatx.zip"]);
        assert_eq!(picks(&items, &["CHECKSUMS.TXT"]).unwrap(), ["checksums.txt"]);
        assert_eq!(picks(&items, &["what?.zip"]).unwrap(), ["what?.zip"]);
        assert_eq!(picks(&items, &["wha??.zip"]).unwrap(), ["what?.zip", "whatx.zip"]);
        // In the server's order, each once, and a pattern that picks nothing is no failure
        // beside one that does.
        assert_eq!(
            picks(&items, &["*.txt", "nope", "a.zip", "a*"]).unwrap(),
            ["a.zip", "checksums.txt"]
        );
        assert_eq!(picks(&items, &[]).unwrap().len(), 4);
        assert_eq!(
            picks(&items, &["*.deb"]).unwrap_err(),
            "no asset of v1 matches *.deb; it has: a.zip, checksums.txt, what?.zip, whatx.zip"
        );
    }

    /// Bug this prevents: two assets of one name, which Forgejo accepts, saved to one file: the
    /// second refused as already there, or with `--clobber` in the place of the first.
    #[test]
    fn two_assets_that_would_be_one_file_are_refused() {
        let twins = picks(&assets(&["a.zip", "b", "a.zip"]), &[]).unwrap_err();
        assert!(twins.contains("ids 1, 3"), "{twins}");
        assert!(twins.contains("api -X DELETE repos/o/r/releases/3/assets/1"), "{twins}");
        let paths = picks(&assets(&["x/a.zip", "y/a.zip"]), &[]).unwrap_err();
        assert!(paths.contains("saved to one file"), "{paths}");

        let cases = assets(&["A.zip", "a.zip"]);
        let both: Vec<&Attachment> = cases.iter().collect();
        assert!(one_file_each(&RELEASE, &both, false).is_ok(), "two files where case counts");
        assert!(one_file_each(&RELEASE, &both, true).is_err());
    }

    /// Bug this prevents: a server-chosen name escaping `-D/--dir`.
    #[test]
    fn a_name_cannot_escape_the_download_directory() {
        let dir = tempfile::tempdir().unwrap();
        let save = Save { dir: Some(dir.path().join("new")), ..Save::default() };
        let dest = save.destination("../../etc/passwd").unwrap();
        assert_eq!(dest, Dest::File(dir.path().join("new/passwd")));
        assert!(!dir.path().join("new").exists(), "nothing is made while still checking");
        assert_eq!(save.destination("..").unwrap_err().exit_code(), 2);
        let save = Save { output: Some("-".to_owned()), ..Save::default() };
        assert_eq!(save.destination("x.tgz").unwrap(), Dest::Stdout);
    }

    /// Bug this prevents: `-D notes.txt` found to be a file only once the first asset is there.
    #[test]
    fn a_directory_that_is_a_file_is_refused_before_a_download() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "x").unwrap();
        for below in [file.clone(), file.join("sub")] {
            let e = Save { dir: Some(below), ..Save::default() }.destination("a").unwrap_err();
            assert!(e.to_string().contains("is not a directory"), "{e}");
        }
    }

    /// Bug this prevents: writing through a dangling link, which creates the file it points at.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_a_file_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("a.zip");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).unwrap();
        let dest = Dest::File(link);
        let refused = Save::default().proceed(&testing::term(), &dest).unwrap_err();
        assert!(refused.to_string().contains("--skip-existing"), "{refused}");
        let skip = Save { skip_existing: true, ..Save::default() };
        assert!(!skip.proceed(&testing::term(), &dest).unwrap());
        assert!(
            Save { clobber: true, ..Save::default() }.proceed(&testing::term(), &dest).unwrap()
        );
    }

    /// Bug this prevents: a release made, and announced, before a file nobody may read is found.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret");
        std::fs::write(&file, "x").unwrap();
        assert!(check_readable(&file).is_ok());
        assert!(check_readable(dir.path()).unwrap_err().to_string().contains("is a directory"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it all the same.
        if std::fs::File::open(&file).is_err() {
            assert_eq!(check_readable(&file).unwrap_err().exit_code(), 2);
        }
    }

    #[test]
    fn the_name_of_a_file_is_one_a_download_can_use() {
        assert_eq!(file_name("fjo 1.tgz").unwrap(), "fjo 1.tgz");
        for bad in ["", " ", ".", "..", "a/b", "a\\b"] {
            assert!(file_name(bad).is_err(), "{bad:?}");
        }
    }

    /// Bug this prevents: `-p` reading `*` and `?` only, so `-p '*.{deb,rpm}'` and
    /// `-p 'fjo-[ab].zip'` matched nothing, though `pr diff --path` reads both.
    #[test]
    fn a_pattern_is_a_name_first_and_then_a_glob_as_a_path_is() {
        let holder = Holder { noun: ASSET, name: "v1", apart: &|id| id.to_owned() };
        let items: Vec<Attachment> = [
            "fjo-a.zip",
            "fjo-c.zip",
            "fjo.deb",
            "fjo.rpm",
            "report[1].pdf",
            "x*.txt",
            "xy.txt",
            "a/b.iso",
            "scan1.pdf",
            "a{x}b.gz",
            r"c\d.gz",
        ]
        .into_iter()
        .zip(1..)
        .map(|(name, id)| Attachment {
            id: id.into(),
            name: name.to_owned(),
            ..Attachment::default()
        })
        .collect();
        let pick = |patterns: &[&str]| {
            let patterns: Vec<String> = patterns.iter().map(|&p| p.to_owned()).collect();
            select(&holder, &items, &patterns)
                .map(|picked| picked.iter().map(|a| a.name.clone()).collect::<Vec<_>>())
        };
        for (patterns, names) in [
            (&["fjo-?.zip"][..], &["fjo-a.zip", "fjo-c.zip"][..]),
            (&["fjo-[ab].zip"], &["fjo-a.zip"]),
            (&["fjo-[^a].zip"], &["fjo-c.zip"]),
            (&["*.{deb,rpm}"], &["fjo.deb", "fjo.rpm"]),
            // A name is not a path.
            (&["*.iso"], &["a/b.iso"]),
            // The brackets of a name are not a class, in whatever case it is typed.
            (&["Report[1].PDF"], &["report[1].pdf"]),
            (&["x\\*.t?t"], &["x*.txt"]),
            // As docs/gh-differences.md says to write them.
            (&["*[1].pdf"], &["scan1.pdf"]),
            (&[r"*\[1\].pdf"], &["report[1].pdf"]),
            (&[r"a\{x\}*"], &["a{x}b.gz"]),
            (&[r"c\\d*"], &[r"c\d.gz"]),
            // One that cannot be read is no more a failure than one that picks nothing.
            (&["fjo-[ab.zip", "*.deb"], &["fjo.deb"]),
        ] {
            assert_eq!(pick(patterns).unwrap(), names, "{patterns:?}");
        }
        let e = pick(&["fjo-[ab.zip", "*.exe"]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(
            said.contains("has a '[' with no ']'") && said.contains("it has: a/b.iso"),
            "{said}"
        );
        let e = pick(&["*.exe"]).unwrap_err().to_string();
        assert!(e.starts_with("no asset of v1 matches *.exe; it has: "), "{e}");
    }

    /// Bug this prevents: following an *external* attachment URL with the user's token attached.
    /// Forgejo lets a release point an asset at any host, so the URL is server-controlled data.
    #[tokio::test]
    async fn an_external_asset_is_downloaded_without_a_credential() {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::new(200).with_body("bytes")));
        let client = Client::builder("https://git.example.org", Auth::token("t"));
        let api = Api::new(client.transport(fake.clone()).build().unwrap());
        // The second is on the instance: the author of a release chose it all the same.
        for url in ["https://me:pw@files.example.net/x.tar.gz", "https://git.example.org/x"] {
            let asset = asset(url, AttachmentType::External);
            assert!(web_get(&api, &asset, false).await.is_ok(), "{url}");
            let call = fake.calls().pop().expect("one request");
            assert_eq!(call.url, url.replace("me:pw@", ""));
            assert!(call.header("authorization").is_none(), "{url}");
        }
        // One the server calls its own and whose address says otherwise is not asked for.
        // The second shares the instance's name as a prefix.
        let sent = fake.call_count();
        for url in [
            "https://evil.example.net/x.tar.gz",
            "https://git.example.org.evil.example/x.tar.gz",
            "http://git.example.org/x.tar.gz",
        ] {
            let odd = asset(url, AttachmentType::Attachment);
            // `unwrap_err` would need `Debug` on a `ByteStream`, which is a trait object.
            let Err(e) = web_get(&api, &odd, false).await else { panic!("refused: {url}") };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("is outside https://git.example.org"), "{e}");
            assert!(e.to_string().contains("will not send your token"), "{e}");
        }
        assert_eq!(fake.call_count(), sent, "not one byte is sent anywhere");
    }

    /// Bug this prevents: a file that was deleted meanwhile, or that you may not read, reported as
    /// an endpoint that this Forgejo lacks.
    #[tokio::test]
    async fn a_listed_file_that_is_not_there_is_no_missing_endpoint() {
        let page = Canned::html(404, "<html>404</html>");
        for answer in [page, Canned::new(404)] {
            let fake = Arc::new(FakeTransport::new().fallback(answer));
            let client = Client::builder("https://git.example.org", Auth::token("t"));
            let api = Api::new(client.transport(fake).build().unwrap());
            for (url, kind) in [
                ("https://git.example.org/attachments/6f1c", AttachmentType::Attachment),
                ("https://git.example.org/o/r/releases/download/v1/x", AttachmentType::Attachment),
                ("https://files.example.net/x", AttachmentType::External),
            ] {
                let asset = Attachment { name: "x.tgz".to_owned(), ..asset(url, kind) };
                let Err(e) = web_get(&api, &asset, false).await else { panic!("{url}") };
                let said = render(&e, Color::Never);
                let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(said.contains("there is no file x.tgz (HTTP 404)"), "{said}");
                assert!(said.contains("the file is gone") && !said.contains("endpoint"), "{said}");
            }
        }
    }

    fn asset(url: &str, r#type: AttachmentType) -> Attachment {
        Attachment {
            browser_download_url: url.to_owned(),
            r#type,
            uuid: "6f1c".to_owned(),
            ..Attachment::default()
        }
    }

    /// Bug this prevents: `release download` failing wherever the instance is reached by another
    /// address than its `ROOT_URL`, as in most jobs.
    #[tokio::test]
    async fn an_asset_is_fetched_at_the_address_the_instance_is_configured_with() {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::new(200).with_body("bytes")));
        for (base, given, asked) in [
            (
                "http://forgejo:3000",
                "https://git.example.org/attachments/6f1c",
                "/attachments/6f1c",
            ),
            (
                "http://forgejo:3000",
                "https://example.org/git/attachments/6f1c",
                "/attachments/6f1c",
            ),
            (
                "https://example.org/in",
                "http://example.org:3000/a/b/o/r/releases/download/v1%2F0/x%20y.tgz",
                "/o/r/releases/download/v1%2F0/x%20y.tgz",
            ),
            (
                "http://forgejo:3000",
                "https://git.example.org/attachments/attachments/releases/download/attachments/x",
                "/attachments/attachments/releases/download/attachments/x",
            ),
        ] {
            let client = Client::builder(base, Auth::token("t"))
                .transport(fake.clone())
                .build()
                .expect("a well-formed base URL");
            let api = Api::new(client);
            assert!(web_get(&api, &asset(given, AttachmentType::Attachment), false).await.is_ok());
            let call = fake.calls().pop().expect("one request");
            assert_eq!(call.url, format!("{base}{asked}"));
            assert_eq!(call.header("authorization"), Some("token t"));
        }
    }
}
