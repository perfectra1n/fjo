//! A release's assets: `upload`, `download`, `edit-asset` and `delete-asset`, and the uploads of
//! `create`. The bytes, and the files on disk, are [`transfer`]'s.

use std::path::{Path, PathBuf};

use forgejo_core::dry_run::withheld;
use forgejo_core::error::render::Carried;
use forgejo_core::error::{Error, ErrorKind, NotFound, Result};
use forgejo_model::{Attachment, Release};

use super::{Archive, DeleteAssetArgs, DownloadArgs, EditAssetArgs, UploadArgs};
use crate::args::bytes;
use crate::cmd::issue::shared::{self, Cx};
use crate::cmd::support;
use crate::cmd::support::resolve::{self, Noun};
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::transfer::{self, Holder};
use crate::global::GlobalOpts;

/// A release's asset, called by its name.
const ASSET: Noun =
    Noun { one: "asset", many: "assets", called: "called", keys: "names", field: "name" };

/// The part of a repository that `release`'s assets are, in the API.
fn part(release: &Release) -> String {
    format!("releases/{}/assets", release.id)
}

/// The one asset of `release` called exactly `name`.
/// Forgejo accepts two of one name, which no name tells apart: they are refused, with the
/// commands that reach one by its id.
fn named<'a>(cx: &Cx, release: &'a Release, name: &str) -> Result<&'a Attachment> {
    let collection = format!("repos/{}/{}", cx.repo()?, part(release));
    let apart = |id: &str| resolve::by_id(ASSET, &collection, id);
    let holder = Holder { noun: ASSET, name: &release.tag_name, apart: &apart };
    holder.named(&release.assets, name)
}

pub(super) async fn delete(cx: &mut Cx, a: &DeleteAssetArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let plan = Plan::resolve(
        &a.names,
        async |name: &String| named(cx, &release, name).cloned(),
        |asset| asset.id,
    )
    .await?;
    plan.confirm(a.yes, |asset| {
        format!("Delete asset {:?} from {}", asset.name, release.tag_name)
    })?;
    plan.run(async |asset| {
        delete_one(cx, &release, &asset).await?;
        cx.emit.one_text(&asset, |_| {
            format!("Deleted asset {:?} from {}\n", asset.name, release.tag_name)
        })
    })
    .await
}

async fn delete_one(cx: &Cx, release: &Release, asset: &Attachment) -> Result<()> {
    let (owner, name) = (cx.owner()?, cx.name()?);
    let (release, asset) = (release.id.get(), asset.id.get());
    cx.api.repo().delete_release_attachment(owner, name, release, asset).await
}

pub(super) async fn edit(cx: &mut Cx, a: &EditAssetArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let asset = named(cx, &release, &a.name)?;
    if a.new_name == asset.name {
        return Err(support::usage(format!("the asset is already called {:?}", asset.name)));
    }
    if release.assets.iter().any(|other| other.name == a.new_name) {
        let delete =
            cx.command("release delete-asset").operand(&release.tag_name).operand(&a.new_name);
        return Err(support::usage(format!(
            "{} already has an asset called {:?}, and Forgejo would keep both under that name; \
             delete it first with `{delete}`",
            release.tag_name, a.new_name
        )));
    }
    let renamed = rename(cx, &release, asset, &a.new_name).await?;
    cx.emit.one_text(&renamed, |_| {
        format!("Renamed asset {:?} to {:?} on {}\n", asset.name, renamed.name, release.tag_name)
    })
}

async fn rename(cx: &Cx, release: &Release, asset: &Attachment, to: &str) -> Result<Attachment> {
    let body = forgejo_model::EditAttachmentOptions {
        name: Some(to.to_owned()),
        ..forgejo_model::EditAttachmentOptions::default()
    };
    let (owner, name) = (cx.owner()?, cx.name()?);
    let (release, asset) = (release.id.get(), asset.id.get());
    cx.api.repo().edit_release_attachment(owner, name, release, asset, &body).await
}

// -------------------------------------------------------------------------------- upload

pub(super) async fn upload(cx: &mut Cx, a: &UploadArgs) -> Result<()> {
    if a.name.is_some() && a.assets.len() > 1 {
        return Err(support::usage(
            "--name renames one asset, so it cannot be used with several files",
        ));
    }
    check(&a.assets)?;
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let to = Upload { release: &release, rename: a.name.as_deref(), clobber: a.clobber };
    // Every name is checked before the first upload, so one already taken changes nothing.
    for path in &a.assets {
        to.check(path)?;
    }
    let mut uploaded = Vec::new();
    let ended = upload_all(cx, &to, &a.assets, &mut uploaded, &mut Steps::default()).await;

    // Those that are there are printed whatever failed after them.
    if ended.is_err() && uploaded.is_empty() {
        return ended;
    }
    support::print_and_end(ended, || {
        cx.emit.one_text(&uploaded, |_| {
            uploaded
                .iter()
                .map(|asset| format!("Uploaded {} ({})\n", asset.name, bytes::human(asset.size)))
                .collect()
        })
    })
}

/// Everything about `paths` that can be refused before a release is made for them, or found.
pub(super) fn check(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        transfer::check_readable(path)?;
    }
    distinct_names(paths)
}

/// The asset name of a file no `--name` renames: its own.
fn asset_name(path: &Path) -> Result<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| {
        support::usage(format!("{} has no file name to use as the asset name", path.display()))
    })
}

/// Refuse two files that would be one asset name: Forgejo keeps both under it, and `--clobber`
/// would replace the first with the second.
fn distinct_names(paths: &[PathBuf]) -> Result<()> {
    let mut seen: Vec<(String, &PathBuf)> = Vec::new();
    for path in paths {
        let name = asset_name(path)?;
        if let Some((_, first)) = seen.iter().find(|(taken, _)| *taken == name) {
            return Err(support::usage(format!(
                "{} and {} would both be the asset {name:?}; rename one, or upload it on its own \
                 with `release upload --name`",
                first.display(),
                path.display()
            )));
        }
        seen.push((name, path));
    }
    Ok(())
}

/// Where `release upload` and `release create` put files, and under which names.
pub(super) struct Upload<'a> {
    pub release: &'a Release,
    pub rename: Option<&'a str>,
    pub clobber: bool,
}

impl Upload<'_> {
    /// The asset name `path` is uploaded as.
    fn name(&self, path: &Path) -> Result<String> {
        match self.rename {
            Some(n) => Ok(n.to_owned()),
            None => asset_name(path),
        }
    }

    /// The assets the one called `name` replaces, which only `--clobber` asks for: those of its
    /// name, since Forgejo accepts several, then what an earlier replacement of it left behind.
    fn replaces(&self, name: &str) -> Vec<&Attachment> {
        let called = |name: String| self.release.assets.iter().filter(move |a| a.name == name);
        if !self.clobber {
            return Vec::new();
        }
        called(name.to_owned()).chain(called(interim_name(name))).collect()
    }

    /// Refuse `path` when the release has an asset of its name, which only `--clobber` replaces.
    fn check(&self, path: &Path) -> Result<()> {
        let name = self.name(path)?;
        if self.clobber || !self.release.assets.iter().any(|a| a.name == name) {
            return Ok(());
        }
        // `Usage`, not `ErrorKind::Conflict`: nothing has been sent, so a headline saying
        // the *server* refused a conflict would point at the wrong place.
        Err(support::usage(format!(
            "an asset called {name:?} is already attached to this release (uploading {}); \
             pass --clobber to replace it",
            path.display()
        )))
    }

    /// `release upload` of `paths`, as this one was asked for.
    fn again(&self, cx: &Cx, paths: &[PathBuf]) -> Option<Carried> {
        if paths.is_empty() {
            return None;
        }
        let mut retry = cx.command("release upload").operand(&self.release.tag_name);
        for left in paths {
            retry = retry.operand(&left.to_string_lossy());
        }
        if let Some(name) = self.rename {
            retry = retry.flag_value("--name", name);
        }
        if self.clobber {
            retry = retry.flag("--clobber");
        }
        Some(retry.into())
    }
}

/// An upload that did not go through.
struct Stopped {
    step: String,
    error: Error,
    /// What finishes it, when the file itself is there and must not be sent again.
    finish: Option<Vec<Carried>>,
}

/// Upload each of `paths`, in order. One that fails ends the command, with what `steps` holds by
/// then said to be done and the commands that do the rest. A dry run goes through all of them.
pub(super) async fn upload_all(
    cx: &Cx,
    to: &Upload<'_>,
    paths: &[PathBuf],
    uploaded: &mut Vec<Attachment>,
    steps: &mut Steps,
) -> Result<()> {
    let mut preview = None;
    for (i, path) in paths.iter().enumerate() {
        let name = to.name(path)?;
        let old = to.replaces(&name);
        let sent = if old.is_empty() {
            send(cx, to, path, &name).await.map_err(|error| Stopped {
                step: format!("upload {}", path.display()),
                error,
                finish: None,
            })
        } else {
            replace(cx, to, path, &name, &old, steps).await
        };
        match sent {
            Ok(asset) => {
                if old.is_empty() {
                    steps.done(format!("{} was uploaded", asset.name));
                }
                uploaded.push(asset);
            }
            Err(Stopped { error, .. }) if withheld(&error) => {
                preview.get_or_insert(error);
            }
            Err(Stopped { step, error, finish }) => {
                let left = if finish.is_some() { &paths[i + 1..] } else { &paths[i..] };
                let retry = finish.into_iter().flatten().chain(to.again(cx, left));
                return Err(steps.failed(step, error, retry));
            }
        }
    }
    preview.map_or(Ok(()), Err)
}

/// `path` in the place of `old`, in the order that never leaves the release without the asset: it
/// is uploaded under another name, then `old` is deleted, then it is renamed. A failed upload
/// loses nothing, not even when all that is left of the asset is what an earlier replacement did
/// not get to rename.
async fn replace(
    cx: &Cx,
    to: &Upload<'_>,
    path: &Path,
    name: &str,
    old: &[&Attachment],
    steps: &mut Steps,
) -> std::result::Result<Attachment, Stopped> {
    let interim = interim_name(name);
    let stopped =
        |step: String, error: Error, finish: Option<Vec<Carried>>| Stopped { step, error, finish };
    let new = send(cx, to, path, &interim).await;
    let new = match new {
        Ok(new) => {
            steps.done(format!("{} was uploaded as {interim}", path.display()));
            Ok(new)
        }
        Err(e) if withheld(&e) => Err(e),
        Err(mut e) => {
            e = with_room_made(cx, to.release, old, e);
            if e.may_have_arrived() {
                e = e.with_arrival(format!(
                    "if the new file did arrive, it is the asset {interim}, and uploading {name} \
                     again with --clobber replaces that too"
                ));
            }
            return Err(stopped(format!("upload {}", path.display()), e, None));
        }
    };
    let renaming = cx
        .command("release edit-asset")
        .operand(&to.release.tag_name)
        .operand(&interim)
        .flag_value("--name", name);
    // Without an answer nobody knows which of the assets are there, and these commands would be
    // about the wrong ones; another upload with --clobber is right about any of them.
    let finish = |e: &Error, commands: Vec<Carried>| (!e.may_have_arrived()).then_some(commands);
    for (i, one) in old.iter().enumerate() {
        match delete_one(cx, to.release, one).await {
            Ok(()) => steps.done(format!("the old {} was deleted", one.name)),
            Err(e) if withheld(&e) || e.not_found() == Some(NotFound::Object) => {}
            Err(e) => {
                let mut rest = delete_by_id(cx, to.release, &old[i..]);
                rest.push(renaming.into());
                let finish = finish(&e, rest);
                return Err(stopped(format!("delete the old {}", one.name), e, finish));
            }
        }
    }
    // Only a dry run comes this far without the new asset, and there is nothing to rename yet.
    let new = new.map_err(|e| stopped(String::new(), e, None))?;
    let renamed = rename(cx, to.release, &new, name).await.map_err(|e| {
        let e = e.with_hint(format!("until it is renamed, the new file is the asset {interim}"));
        let finish = finish(&e, Vec::from([renaming.into()]));
        stopped(format!("rename {interim} to {name}"), e, finish)
    })?;
    steps.done(format!("{interim} was renamed to {name}"));
    Ok(renamed)
}

/// The commands that delete each of `assets`, by id: they may share a name.
fn delete_by_id(cx: &Cx, release: &Release, assets: &[&Attachment]) -> Vec<Carried> {
    let Ok(repo) = cx.repo() else { return Vec::new() };
    let part = part(release);
    assets.iter().filter_map(|a| steps::delete_by_api(repo, &part, &a.id.to_string())).collect()
}

/// `e`, which refused the new asset. Once a quota is used up Forgejo takes no upload of any size,
/// so when it says that is why, deleting `old` first may be the only way: that is said, with what
/// it risks. A 413 that names no quota is a proxy's limit on the size of the file, and deleting
/// something would not help.
fn with_room_made(cx: &Cx, release: &Release, old: &[&Attachment], e: Error) -> Error {
    let ErrorKind::QuotaExceeded { server_message, .. } = e.kind() else { return e };
    if !server_message.to_lowercase().contains("quota") {
        return e.with_hint("the old asset is still there: the new one is uploaded before it goes");
    }
    let delete = delete_by_id(cx, release, old);
    let delete: Vec<String> = delete.iter().map(|c| format!("`{c}`")).collect();
    e.with_hint(format!(
        "the old asset is still there: the new one is uploaded before it goes. If deleting it \
         makes enough room, delete it with {} and upload again; the release is without it until \
         that is done",
        delete.join(" and ")
    ))
}

/// The name the new asset has while the old `name` is still there. A prefix, not a suffix:
/// Forgejo checks the extension of an upload against `[repository.release] ALLOWED_TYPES`.
/// Always the same, so that what a lost answer left behind is known for that the next time.
fn interim_name(name: &str) -> String {
    format!("fjo-replacing-{name}")
}

/// Upload `path` as `name`. Its error is returned untouched: a 413 is
/// [`ErrorKind::QuotaExceeded`], which the renderer turns into a message naming the quota.
async fn send(cx: &Cx, to: &Upload<'_>, path: &Path, name: &str) -> Result<Attachment> {
    let query = forgejo_client::query::RepoCreateReleaseAttachmentQuery::default().with_name(name);
    let (owner, repo, id) = (cx.owner()?, cx.name()?, to.release.id.get());
    let ops = cx.api.repo();
    transfer::upload(&cx.term, path, name, |part, progress| {
        ops.create_release_attachment(owner, repo, id, Some(part), None, &query, progress)
    })
    .await
}

// ------------------------------------------------------------------------------ download

pub(super) async fn download(cx: &mut Cx, globals: &GlobalOpts, a: &DownloadArgs) -> Result<()> {
    if let Some(format) = a.archive {
        return download_archive(cx, globals, a, format).await;
    }
    let release = shared::release_for(cx, a.target.tag.as_deref()).await?;
    let collection = format!("repos/{}/{}", cx.repo()?, part(&release));
    let apart = |id: &str| resolve::by_id(ASSET, &collection, id);
    let holder = Holder { noun: ASSET, name: &release.tag_name, apart: &apart };
    if release.assets.is_empty() && a.pattern.is_empty() {
        // Not an error: there is nothing wrong with a release that has none.
        support::note(&cx.term, &format!("{} has no assets", release.tag_name));
        return Ok(());
    }
    let wanted = transfer::select(&holder, &release.assets, &a.pattern)?;
    if a.save.output.is_some() && wanted.len() > 1 {
        return Err(support::usage(format!(
            "-O writes one file, and {} assets matched; use -D/--dir, or narrow -p/--pattern",
            wanted.len()
        )));
    }

    // Every destination is checked before the first is written.
    let mut todo = Vec::with_capacity(wanted.len());
    for asset in wanted {
        let dest = a.save.destination(&asset.name)?;
        if a.save.proceed(&cx.term, &dest)? {
            todo.push((asset, dest));
        }
    }
    let mut sink = sink(&mut cx.emit, &cx.term, &a.save, globals);
    for (asset, dest) in todo {
        sink.fetch(&cx.api, asset, &dest).await?;
    }
    Ok(())
}

async fn download_archive(
    cx: &mut Cx,
    globals: &GlobalOpts,
    a: &DownloadArgs,
    format: Archive,
) -> Result<()> {
    let tag = match &a.target.tag {
        Some(tag) => tag.clone(),
        None => shared::release_for(cx, None).await?.tag_name,
    };
    // `{tag}.zip` / `{tag}.tar.gz` — the format is part of the path, and this is one of the few
    // API routes that answers with bytes rather than JSON.
    let name = format!("{tag}.{}", format.suffix());
    let dest = a.save.destination(&name)?;
    if !a.save.proceed(&cx.term, &dest)? {
        return Ok(());
    }
    let (mime, body) = cx.api.repo().get_archive(cx.owner()?, cx.name()?, &name).await?;
    let mut sink = sink(&mut cx.emit, &cx.term, &a.save, globals);
    sink.save(mime.as_str(), body, &dest, &name, None).await
}

fn sink<'a>(
    emit: &'a mut support::Emit,
    term: &'a crate::output::Term,
    save: &'a transfer::Save,
    globals: &GlobalOpts,
) -> transfer::Sink<'a> {
    transfer::Sink { emit, term, save, force: globals.force, debug: globals.debug }
}
