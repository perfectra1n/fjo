//! `fjo release` — releases and their assets.
//!
//! # Uploads stream; they are never buffered
//!
//! `forgejo_core::http::multipart` builds the body from a `Part::file`, which is read as a
//! stream, so a 2 GB asset never lands in RAM. Nothing here reads a file into a `Vec` — that is
//! the single most important property of this module, and it is why `upload` hands the client a
//! `Part` and a `Progress` rather than bytes.
//!
//! # HTTP 413 is Forgejo's quota, not a size limit
//!
//! Forgejo counts LFS objects, packages and release assets against one quota and answers 413
//! when it is exceeded. `ErrorKind::QuotaExceeded` already renders that with a remedy, so every
//! upload error is returned untouched: wrapping it in a local "upload failed" would throw away
//! both the reason and the remedy. See [`upload_one`].
//!
//! # Assets are downloaded from the web root, not from the API
//!
//! There is no API route that returns an asset's bytes:
//! `GET /repos/{o}/{r}/releases/{id}/assets/{attachment_id}` answers with JSON metadata.
//! Downloads therefore go to `Attachment.browser_download_url`, which is under the instance's
//! *web* root. See [`web_get`] for how that is reached.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::query::RepoCompareDiffQuery;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::{Part, Progress};
use forgejo_core::types::sha::abbreviate;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_model::{Attachment, AttachmentType, Release};
use futures::StreamExt;

use crate::args::YesArg;
use crate::cmd::issue::shared::{self, Cx, ReleasePatch};
use crate::cmd::support;
use crate::cmd::support::editor::{BodyNames, BodySource};
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::render::Blank;
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;
use crate::output::{self, Dest, Table, Term, escape};

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage releases and their assets.

Pass asset paths to `create` or `upload`; shell wildcards are supported.
Uploads are streamed. Downloads use the server's web URLs.

  fjo release create v1.0.0 ./dist/* --generate-notes
  fjo release upload v1.0.0 ./dist/extra.tar.gz
  fjo release download v1.0.0 -p '*.tar.gz' -D ./dl
  fjo release download v1.0.0 -A tar.gz -O - | tar tzf -";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List releases
    List(ListArgs),
    /// Create a release, optionally with assets
    Create(CreateArgs),
    /// Show one release
    View(ViewArgs),
    /// Change a release's title, notes or flags
    Edit(EditArgs),
    /// Delete a release
    Delete(DeleteArgs),
    /// Upload assets to an existing release
    Upload(UploadArgs),
    /// Download a release's assets, or its source archive
    Download(DownloadArgs),
    /// Delete one asset from a release
    DeleteAsset(DeleteAssetArgs),
}

/// A release, by tag.
#[derive(Debug, ClapArgs)]
pub struct TagArgs {
    /// Tag name, e.g. v1.0.0
    #[arg(value_name = "TAG", value_parser = crate::args::ref_name)]
    pub tag: String,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only drafts, or only published releases
    #[arg(long, value_name = "BOOL")]
    pub draft: Option<bool>,

    /// Only prereleases, or only stable releases
    #[arg(long, value_name = "BOOL")]
    pub prerelease: Option<bool>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Tag to release. Created from --target if it does not exist
    #[arg(value_name = "TAG", value_parser = crate::args::ref_name)]
    pub tag: String,

    /// Files to attach. Shell globs work: ./dist/*
    #[arg(value_name = "FILE")]
    pub assets: Vec<PathBuf>,

    /// Release title. Defaults to the tag
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Release notes
    #[arg(short = 'n', long, value_name = "TEXT")]
    pub notes: Option<String>,

    /// Read the notes from a file; '-' reads stdin
    #[arg(short = 'F', long = "notes-file", value_name = "FILE")]
    pub notes_file: Option<String>,

    /// Write the notes from the commits since the previous release
    #[arg(long)]
    pub generate_notes: bool,

    /// Save as a draft rather than publishing
    #[arg(short = 'd', long)]
    pub draft: bool,

    /// Mark as a prerelease
    #[arg(short = 'p', long)]
    pub prerelease: bool,

    /// Branch or commit the tag should point at, when the tag does not exist yet
    #[arg(long, value_name = "REF", value_parser = crate::args::ref_name)]
    pub target: Option<String>,

    /// Refuse to create the release unless the tag already exists
    #[arg(long)]
    pub verify_tag: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Open the release in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// New notes
    #[arg(short = 'n', long, value_name = "TEXT")]
    pub notes: Option<String>,

    /// Read the new notes from a file; '-' reads stdin
    #[arg(short = 'F', long = "notes-file", value_name = "FILE")]
    pub notes_file: Option<String>,

    /// Make it a draft, or publish it
    #[arg(long, value_name = "BOOL")]
    pub draft: Option<bool>,

    /// Mark or unmark as a prerelease
    #[arg(long, value_name = "BOOL")]
    pub prerelease: Option<bool>,

    /// Rename the tag the release points at
    ///
    /// The field is `new_tag` so that its clap id does not collide with the positional `tag`
    /// flattened in above; clap answers two arguments with one id with a panic.
    #[arg(long = "tag", value_name = "TAG", value_parser = crate::args::ref_name)]
    pub new_tag: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Also delete the git tag
    #[arg(long)]
    pub cleanup_tag: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct UploadArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Files to attach
    #[arg(value_name = "FILE", required = true)]
    pub assets: Vec<PathBuf>,

    /// Replace an asset of the same name instead of failing
    #[arg(long)]
    pub clobber: bool,

    /// Name the asset something other than the file's basename. Only with one file
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// Only assets whose name matches this glob. Repeatable
    #[arg(short = 'p', long, value_name = "GLOB")]
    pub pattern: Vec<String>,

    /// Download the source archive instead of the assets
    #[arg(short = 'A', long, value_name = "FORMAT", value_enum)]
    pub archive: Option<Archive>,

    /// Directory to write into. Created if missing
    #[arg(short = 'D', long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Write to this file; '-' is stdout. Only with a single asset
    #[arg(short = 'O', value_name = "FILE")]
    pub output: Option<String>,

    /// Overwrite files that already exist
    #[arg(long, conflicts_with = "skip_existing")]
    pub clobber: bool,

    /// Leave files that already exist alone
    #[arg(long)]
    pub skip_existing: bool,
}

/// The two archive formats Forgejo serves for a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Archive {
    Zip,
    #[value(name = "tar.gz")]
    TarGz,
}

impl Archive {
    /// The suffix `GET /archive/{archive}` wants: the route is `{tag}.zip`, not `{tag}?fmt=zip`.
    fn suffix(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
        }
    }
}

#[derive(Debug, ClapArgs)]
pub struct DeleteAssetArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// The asset's name, as `fjo release view` prints it
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::Upload(_) | Cmd::DeleteAsset(_) => {
            FieldTable::Model(forgejo_client::fields::FIELDS_ATTACHMENT)
        }
        Cmd::Download(_) => FieldTable::Prose("`release download` writes files, not a document"),
        Cmd::List(_) | Cmd::Create(_) | Cmd::View(_) | Cmd::Edit(_) | Cmd::Delete(_) => {
            FieldTable::Model(forgejo_client::fields::FIELDS_RELEASE)
        }
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else {
        return Ok(());
    };

    support::with_runtime(globals, async |rt| {
        let cx = &mut Cx::in_repo(rt, globals, emit)?;
        match &args.command {
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::Create(a) => create(cx, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Upload(a) => upload(cx, a).await,
            Cmd::Download(a) => download(cx, globals, a).await,
            Cmd::DeleteAsset(a) => delete_asset(cx, a).await,
        }
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    let mut query = forgejo_client::query::RepoListReleasesQuery::default();
    if let Some(v) = a.draft {
        query = query.with_draft(v);
    }
    if let Some(v) = a.prerelease {
        query = query.with_pre_release(v);
    }
    // Scoped so the borrow of `cx.api` ends before the table is written.
    let support::Fetched { items: releases, total, window } = {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.repo();
        support::fetch(
            globals,
            support::Window::new(globals),
            ops.list_releases(owner, name, &query),
            |p| ops.list_releases_page(owner, name, &query, p),
        )
        .await?
    };

    if cx.emit.machine() {
        return cx.emit.json(&releases);
    }
    let repo = cx.repo()?.clone();
    if releases.is_empty() {
        let otherwise = format!("no releases in {repo}");
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(releases.len() as u64);
    let noun = format!("release{} in {repo}", support::plural_s(n));
    cx.emit.one(&releases, |table| {
        if releases.is_empty() {
            return;
        }
        table.headers(["TAG", "TITLE", "KIND", "ASSETS", "PUBLISHED"]);
        for r in &releases {
            table.row([
                r.tag_name.clone(),
                r.name.clone(),
                kind(r).to_owned(),
                r.assets.len().to_string(),
                support::render::ago(r.published_at.as_ref(), Blank::EmDash),
            ]);
        }
        table.banner(support::banner(releases.len(), total, &noun));
    })
}

/// The one word that matters most about a release, and the one the table has room for.
fn kind(r: &Release) -> &'static str {
    match (r.draft, r.prerelease) {
        (true, _) => "draft",
        (false, true) => "prerelease",
        (false, false) => "release",
    }
}

// -------------------------------------------------------------------------------- create

/// `--verify-tag` found no such tag: say how to get one, on the 404 itself, which stays a
/// not-found (exit 5) with its request.
fn unverified_tag(e: Error, slug: Option<&RepoSlug>, tag: &str) -> Error {
    if !e.is_not_found() {
        return e;
    }
    e.with_hint(format!(
        "--verify-tag: {} has no tag {tag:?}; push the tag first, or drop --verify-tag to have \
         Forgejo create it from --target",
        slug.map(ToString::to_string).unwrap_or_default(),
    ))
}

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    // Every asset is checked before the release exists. Creating a release and *then* failing on
    // a mistyped path leaves a published, empty release behind, which somebody has to clean up
    // by hand — and which a CI job has already announced.
    for path in &a.assets {
        check_readable(path)?;
    }
    distinct_names(&a.assets)?;

    if a.verify_tag {
        // gh's `--verify-tag`: refuse rather than create the tag. Forgejo creates a tag from
        // `target_commitish` silently, which in a release pipeline is how you get `v1.0.0`
        // pointing at whatever the default branch happened to be.
        cx.api
            .repo()
            .get_tag(cx.owner()?, cx.name()?, &a.tag)
            .await
            .map_err(|e| unverified_tag(e, cx.repo().ok(), &a.tag))?;
    }

    let mut notes =
        BodySource { text: a.notes.as_deref(), file: a.notes_file.as_deref(), names: NOTES }
            .read(&mut std::io::stdin())?
            .unwrap_or_default();

    if a.generate_notes {
        let generated = generate_notes(cx, &a.tag).await?;
        // Appended rather than replacing: `-n 'headline' --generate-notes` is how a changelog
        // usually wants to read, and silently dropping the text the user typed would be worse.
        if notes.trim().is_empty() {
            notes = generated;
        } else {
            notes = format!("{}\n\n{generated}", notes.trim_end());
        }
    }

    let body = forgejo_model::CreateReleaseOption {
        tag_name: a.tag.clone(),
        target_commitish: a.target.clone(),
        name: Some(a.title.clone().unwrap_or_else(|| a.tag.clone())),
        body: Some(notes),
        draft: Some(a.draft),
        prerelease: Some(a.prerelease),
        ..forgejo_model::CreateReleaseOption::default()
    };
    let release = cx.api.repo().create_release(cx.owner()?, cx.name()?, &body).await?;

    let mut steps = Steps::default();
    steps.done(format!("release {} was created ({})", release.tag_name, release.html_url));
    let to = Upload { release: &release, rename: None, clobber: false };
    let uploaded = upload_all(cx, &to, &a.assets, &mut steps).await?;

    if cx.emit.machine() {
        // The release as it is *after* the uploads, so `--json assets` is not empty.
        let full = cx.api.repo().get_release(cx.owner()?, cx.name()?, release.id.get()).await;
        let full = full.map_err(|e| {
            let retry = cx.command("release view").operand(&release.tag_name);
            steps.failed("read the release back", e, [retry.into()])
        })?;
        return cx.emit.json(&full);
    }
    let mut text =
        format!("Created {} {}\n{}\n", kind(&release), release.tag_name, release.html_url);
    if !uploaded.is_empty() {
        text.push_str(&format!(
            "Uploaded {}\n",
            uploaded.iter().map(|a| a.name.clone()).collect::<Vec<_>>().join(", ")
        ));
    }
    cx.emit.text(&text)
}

/// `-n/--notes` and `-F/--notes-file`, as a refusal names them.
const NOTES: BodyNames = BodyNames { text: "-n/--notes", file: "-F/--notes-file", what: "notes" };

/// Notes from the commits between the previous release's tag and this one.
///
/// Forgejo has no "generate release notes" endpoint — this is `GET /compare/{prev}...{tag}` plus
/// formatting, which is exactly the kind of multi-call orchestration a porcelain command is for.
/// With no previous release there is nothing to compare against, so the notes say so rather than
/// comparing against the root commit and printing the whole history.
async fn generate_notes(cx: &Cx, tag: &str) -> Result<String> {
    let query = forgejo_client::query::RepoListReleasesQuery::default();
    let mut stream = cx.api.repo().list_releases(cx.owner()?, cx.name()?, &query).take(10);
    let mut previous: Option<String> = None;
    while let Some(item) = stream.next().await {
        let r = item?;
        if r.tag_name != tag && !r.draft {
            previous = Some(r.tag_name);
            break;
        }
    }

    let Some(prev) = previous else {
        cx.trace("--generate-notes: no previous release to compare against");
        return Ok(format!("First release, {tag}.\n"));
    };

    // Only each commit's subject and sha are read, so the server can skip the per-commit file
    // lists and signature checks it otherwise computes for every commit in the range. 16.0.5's
    // handler already honoured both parameters; v17's specification is the first to document
    // them.
    let query = RepoCompareDiffQuery { files: Some(false), verification: Some(false) };
    let compare = cx
        .api
        .repo()
        .compare_diff(cx.owner()?, cx.name()?, &format!("{prev}...{tag}"), &query)
        .await?;
    let mut notes = format!("## Changes since {prev}\n\n");
    for commit in &compare.commits {
        let subject = commit
            .commit
            .as_ref()
            .map(|c| c.message.lines().next().unwrap_or_default().to_owned())
            .unwrap_or_default();
        let short = abbreviate(&commit.sha, CommitSha::SHORT);
        notes.push_str(&format!("- {subject} ({short})\n"));
    }
    if compare.commits.is_empty() {
        notes.push_str(&format!("- no commits between {prev} and {tag}\n"));
    }
    Ok(notes)
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    if a.web {
        return cx.interact.open(&support::WebUrl::from_server(&release.html_url));
    }
    let shown = escape::shown(cx.emit.term(), release.clone())?;
    cx.emit.one_text(&release, |term| view_text(term, &shown))
}

/// `release view`'s human form: the headline, the notes, the assets and the URL.
fn view_text(term: &Term, release: &Release) -> String {
    let mut text = String::new();
    text.push_str(&format!("{} — {}\n", release.tag_name, release.name));
    let mut facts = Vec::from([kind(release).to_owned()]);
    if let Some(author) = &release.author {
        facts.push(format!("published by {}", author.login));
    }
    if release.published_at.is_some_and(|t| !t.is_unset()) {
        facts.push(support::render::ago(release.published_at.as_ref(), Blank::EmDash));
    }
    text.push_str(&format!("{}\n", facts.join(" • ")));
    text.push('\n');
    if release.body.trim().is_empty() {
        text.push_str("No release notes.\n");
    } else {
        text.push_str(&support::render::markdown(term, &release.body));
    }

    if !release.assets.is_empty() {
        let mut table = Table::new(term);
        table.headers(["ASSET", "SIZE", "DOWNLOADS"]);
        for asset in &release.assets {
            table.row([
                asset.name.clone(),
                crate::args::bytes::human(asset.size),
                asset.download_count.to_string(),
            ]);
        }
        text.push('\n');
        text.push_str(&table.render_to_string());
    }
    text.push_str(&format!("\n{}\n", release.html_url));
    text
}

// ---------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let notes =
        BodySource { text: a.notes.as_deref(), file: a.notes_file.as_deref(), names: NOTES }
            .read(&mut std::io::stdin())?;

    let patch = ReleasePatch {
        tag_name: a.new_tag.clone(),
        name: a.title.clone(),
        body: notes,
        draft: a.draft,
        prerelease: a.prerelease,
        ..ReleasePatch::default()
    };
    if patch.is_empty() {
        return Err(support::usage(
            "nothing to change; pass --title, -n/--notes, -F/--notes-file, --draft, \
             --prerelease or --tag",
        ));
    }

    let existing = shared::release_by_tag(cx, &a.target.tag).await?;
    // A sparse patch matters most here: `EditReleaseOption` sends `draft: false` whether or not
    // the user asked, so a `-n notes` edit of a draft release would publish it.
    let release = shared::patch_release(cx, existing.id, &patch).await?;
    cx.emit.one_text(&release, |_| {
        format!("Updated {} {}\n{}\n", kind(&release), release.tag_name, release.html_url)
    })
}

// -------------------------------------------------------------------------------- delete

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = Plan::resolve(
        &[a.target.tag.as_str()],
        async |tag: &&str| shared::release_by_tag(cx, tag).await,
        |release| release.id,
    )
    .await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |release| {
        format!(
            "Delete {} {} and its {} asset(s) from {repo}",
            kind(release),
            release.tag_name,
            release.assets.len()
        )
    })?;
    plan.run(async |release| {
        cx.api.repo().delete_release(cx.owner()?, cx.name()?, release.id.get()).await?;
        let mut tag = "";
        if a.cleanup_tag {
            tag = delete_tag(cx, &release.tag_name).await?;
        }
        cx.emit.one_text(&release, |_| format!("Deleted release {}{tag}\n", release.tag_name))
    })
    .await
}

/// Delete the git tag `tag`, whose release was just deleted, and answer how that ends the
/// sentence about the release. A draft may never have had one.
async fn delete_tag(cx: &Cx, tag: &str) -> Result<&'static str> {
    match cx.api.repo().delete_tag(cx.owner()?, cx.name()?, tag).await {
        Ok(()) => Ok(" and its git tag"),
        Err(e) if e.answered_not_found() => {
            support::note(&cx.term, &format!("there is no git tag {tag} to delete"));
            Ok("")
        }
        Err(e) => {
            let mut steps = Steps::default();
            steps.done(format!("release {tag} was deleted"));
            let retry = [steps::delete("tag delete", cx.repo()?, tag)];
            Err(steps.failed(format!("delete the git tag {tag}"), e, retry))
        }
    }
}

async fn delete_asset(cx: &mut Cx, a: &DeleteAssetArgs) -> Result<()> {
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let plan = Plan::resolve(
        &[a.name.as_str()],
        async |name: &&str| {
            shared::asset_by_name(&release, name)
                .cloned()
                .ok_or_else(|| unknown_asset(&release, name))
        },
        |asset| asset.id,
    )
    .await?;
    plan.confirm(a.yes, |asset| {
        format!("Delete asset {:?} from {}", asset.name, release.tag_name)
    })?;
    plan.run(async |asset| {
        cx.api
            .repo()
            .delete_release_attachment(cx.owner()?, cx.name()?, release.id.get(), asset.id.get())
            .await?;
        cx.emit.one_text(&asset, |_| {
            format!("Deleted asset {:?} from {}\n", asset.name, release.tag_name)
        })
    })
    .await
}

fn unknown_asset(release: &Release, name: &str) -> Error {
    let mut names: Vec<&str> = release.assets.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    support::usage(format!(
        "{} has no asset called {name:?}; it has: {}",
        release.tag_name,
        if names.is_empty() { "none".to_owned() } else { names.join(", ") }
    ))
}

// -------------------------------------------------------------------------------- upload

async fn upload(cx: &mut Cx, a: &UploadArgs) -> Result<()> {
    if a.name.is_some() && a.assets.len() > 1 {
        return Err(support::usage(
            "--name renames one asset, so it cannot be used with several files",
        ));
    }
    for path in &a.assets {
        check_readable(path)?;
    }
    distinct_names(&a.assets)?;
    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let to = Upload { release: &release, rename: a.name.as_deref(), clobber: a.clobber };
    // Every name is checked before the first upload, so one already taken changes nothing.
    for path in &a.assets {
        to.replaces(path)?;
    }
    let uploaded = upload_all(cx, &to, &a.assets, &mut Steps::default()).await?;

    cx.emit.one_text(&uploaded, |_| {
        uploaded
            .iter()
            .map(|asset| {
                format!("Uploaded {} ({})\n", asset.name, crate::args::bytes::human(asset.size))
            })
            .collect()
    })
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
struct Upload<'a> {
    release: &'a Release,
    rename: Option<&'a str>,
    clobber: bool,
}

impl Upload<'_> {
    /// The asset name `path` is uploaded as.
    fn name(&self, path: &Path) -> Result<String> {
        match self.rename {
            Some(n) => Ok(n.to_owned()),
            None => asset_name(path),
        }
    }

    /// The asset that `path` replaces, which only `--clobber` allows.
    fn replaces(&self, path: &Path) -> Result<Option<&Attachment>> {
        let name = self.name(path)?;
        let old = self.release.assets.iter().find(|a| a.name == name);
        if old.is_some() && !self.clobber {
            // `Usage`, not `ErrorKind::Conflict`: nothing has been sent, so a headline saying
            // the *server* refused a conflict would point at the wrong place.
            return Err(support::usage(format!(
                "an asset called {name:?} is already attached to this release (uploading {}); \
                 pass --clobber to replace it",
                path.display()
            )));
        }
        Ok(old)
    }
}

/// Upload each of `paths`, in order. One that fails ends the command, with what `steps` holds by
/// then said to be done and a command for the files left.
async fn upload_all(
    cx: &Cx,
    to: &Upload<'_>,
    paths: &[PathBuf],
    steps: &mut Steps,
) -> Result<Vec<Attachment>> {
    let mut uploaded = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        match upload_one(cx, to, path, steps).await {
            Ok(asset) => {
                steps.done(format!("{} was uploaded", asset.name));
                uploaded.push(asset);
            }
            Err(e) => {
                let mut retry = cx.command("release upload").operand(&to.release.tag_name);
                for left in &paths[i..] {
                    retry = retry.operand(&left.to_string_lossy());
                }
                if let Some(name) = to.rename {
                    retry = retry.flag_value("--name", name);
                }
                if to.clobber {
                    retry = retry.flag("--clobber");
                }
                return Err(steps.failed(format!("upload {}", path.display()), e, [retry.into()]));
            }
        }
    }
    Ok(uploaded)
}

/// Upload one file, streaming it, with a progress bar on a terminal.
///
/// **Errors are returned untouched.** A 413 here is `ErrorKind::QuotaExceeded`, which the
/// renderer turns into a message naming the quota and what to delete; replacing it with
/// "could not upload asset.tar.gz" would discard the only useful part.
async fn upload_one(
    cx: &Cx,
    to: &Upload<'_>,
    path: &Path,
    steps: &mut Steps,
) -> Result<Attachment> {
    let name = to.name(path)?;
    let release = to.release.id;
    if let Some(old) = to.replaces(path)? {
        // Deleted first: Forgejo happily accepts two assets with the same name, and a release
        // with two `fjo-x86_64.tar.gz` files is worse than a failed upload.
        cx.api
            .repo()
            .delete_release_attachment(cx.owner()?, cx.name()?, release.get(), old.id.get())
            .await?;
        steps.done(format!("the old {name} was deleted"));
    }

    let bar =
        ProgressBar::for_upload(&cx.term, &name, std::fs::metadata(path).ok().map(|m| m.len()));
    let progress = bar.hook();
    let part = Part::file("attachment", path.to_path_buf()).with_filename(name.clone());
    let query = forgejo_client::query::RepoCreateReleaseAttachmentQuery::default().with_name(&name);

    let result = cx
        .api
        .repo()
        .create_release_attachment(
            cx.owner()?,
            cx.name()?,
            release.get(),
            Some(part),
            None,
            &query,
            progress,
        )
        .await;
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
    fn for_upload(term: &Term, name: &str, total: Option<u64>) -> Self {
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

    fn set(&self, sent: u64, total: Option<u64>) {
        if let Some(bar) = &self.0 {
            if let Some(t) = total {
                bar.set_length(t);
            }
            bar.set_position(sent);
        }
    }

    fn finish(&self) {
        if let Some(bar) = &self.0 {
            bar.finish_and_clear();
        }
    }
}

// ------------------------------------------------------------------------------ download

async fn download(cx: &mut Cx, globals: &GlobalOpts, a: &DownloadArgs) -> Result<()> {
    if let Some(format) = a.archive {
        return download_archive(cx, globals, a, format).await;
    }

    let release = shared::release_by_tag(cx, &a.target.tag).await?;
    let wanted: Vec<&Attachment> = if a.pattern.is_empty() {
        release.assets.iter().collect()
    } else {
        release
            .assets
            .iter()
            .filter(|asset| a.pattern.iter().any(|p| glob_match(p, &asset.name)))
            .collect()
    };

    if wanted.is_empty() {
        // Not an error when the release simply has no assets; a pattern that matched nothing is
        // a mistake worth reporting, because the exit code is what a script checks.
        if a.pattern.is_empty() {
            support::note(&cx.term, &format!("{} has no assets", release.tag_name));
            return Ok(());
        }
        let mut names: Vec<&str> = release.assets.iter().map(|x| x.name.as_str()).collect();
        names.sort_unstable();
        return Err(support::usage(format!(
            "no asset of {} matches {}; it has: {}",
            release.tag_name,
            a.pattern.join(", "),
            if names.is_empty() { "none".to_owned() } else { names.join(", ") }
        )));
    }
    if a.output.is_some() && wanted.len() > 1 {
        return Err(support::usage(format!(
            "-O writes one file, and {} assets matched; use -D/--dir, or narrow -p/--pattern",
            wanted.len()
        )));
    }

    for asset in wanted {
        let dest = destination(a, &asset.name)?;
        if let Some(path) = existing_path(&dest) {
            if a.skip_existing {
                support::note(&cx.term, &format!("{} exists; skipping", path.display()));
                continue;
            }
            if !a.clobber {
                return Err(support::usage(format!(
                    "{} already exists; pass --clobber to overwrite it or --skip-existing to \
                     leave it alone",
                    path.display()
                )));
            }
        }
        stream_to(cx, asset, &dest, globals).await?;
    }
    Ok(())
}

async fn download_archive(
    cx: &mut Cx,
    globals: &GlobalOpts,
    a: &DownloadArgs,
    format: Archive,
) -> Result<()> {
    // `{tag}.zip` / `{tag}.tar.gz` — the format is part of the path, and this is one of the few
    // API routes that answers with bytes rather than JSON.
    let name = format!("{}.{}", a.target.tag, format.suffix());
    let dest = destination(a, &name)?;
    if let Some(path) = existing_path(&dest) {
        if a.skip_existing {
            support::note(&cx.term, &format!("{} exists; skipping", path.display()));
            return Ok(());
        }
        if !a.clobber {
            return Err(support::usage(format!(
                "{} already exists; pass --clobber to overwrite it",
                path.display()
            )));
        }
    }

    let (mime, mut body) = cx.api.repo().get_archive(cx.owner()?, cx.name()?, &name).await?;
    let bar = ProgressBar::for_upload(&cx.term, &name, None);
    let written = write_stream(mime.as_str(), &mut body, &dest, cx, globals, &bar).await?;
    bar.finish();
    report_written(cx, &dest, &name, written)
}

/// Where one asset goes: `-O` wins, then `-D`, then the working directory.
fn destination(a: &DownloadArgs, name: &str) -> Result<Dest> {
    if let Some(out) = &a.output {
        return Ok(if out == "-" { Dest::Stdout } else { Dest::File(PathBuf::from(out)) });
    }
    let dir = a.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    // Created up front so that a whole multi-asset download does not fail on the second file.
    std::fs::create_dir_all(&dir)
        .map_err(|e| support::usage(format!("-D/--dir {}: {e}", dir.display())))?;
    // The server chose the name, so it must not be able to choose the *directory*: an asset
    // called `../../.ssh/authorized_keys` would otherwise escape `-D`.
    let base = Path::new(name).file_name().ok_or_else(|| {
        support::usage(format!("the asset name {name:?} is not a usable file name"))
    })?;
    Ok(Dest::File(dir.join(base)))
}

fn existing_path(dest: &Dest) -> Option<PathBuf> {
    match dest {
        Dest::File(p) if p.exists() => Some(p.clone()),
        _ => None,
    }
}

async fn stream_to(
    cx: &mut Cx,
    asset: &Attachment,
    dest: &Dest,
    globals: &GlobalOpts,
) -> Result<()> {
    let name = &asset.name;
    // The server does not know how large a file on another host is.
    let size = u64::try_from(asset.size).ok().filter(|_| asset.r#type != AttachmentType::External);
    let (mime, mut body) = web_get(cx, asset).await?;
    let bar = ProgressBar::for_upload(&cx.term, name, size);
    let written = write_stream(&mime, &mut body, dest, cx, globals, &bar).await?;
    bar.finish();
    report_written(cx, dest, name, written)
}

/// Copy a byte stream to its destination, refusing to put binary on a terminal.
///
/// The guard runs **before the first byte is written**: a few kilobytes of a tarball interpreted
/// as terminal input can leave a session needing `reset`. `--force` overrides it, and a pipe or a
/// file never triggers it.
async fn write_stream(
    mime: &str,
    body: &mut forgejo_core::http::ByteStream,
    dest: &Dest,
    cx: &Cx,
    globals: &GlobalOpts,
    bar: &ProgressBar,
) -> Result<u64> {
    let mut sink = output::open_body(mime, dest, &cx.term, globals.force)?;
    let mut total = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        total += chunk.len() as u64;
        sink.write_all(&chunk)?;
        bar.set(total, None);
    }
    sink.finish()?;
    Ok(total)
}

fn report_written(cx: &mut Cx, dest: &Dest, name: &str, bytes: u64) -> Result<()> {
    match dest {
        // Nothing on stdout: the bytes *are* the output, and a "wrote N bytes" line would be
        // appended to the file the user is piping into.
        Dest::Stdout => {
            support::note(
                &cx.term,
                &format!("wrote {} of {name} to stdout", crate::args::bytes::human(bytes as i64)),
            );
            Ok(())
        }
        Dest::File(path) => cx.emit.text(&format!(
            "Downloaded {} ({})\n",
            path.display(),
            crate::args::bytes::human(bytes as i64)
        )),
    }
}

/// GET a release asset. No API route returns its bytes — `GET /releases/{id}/assets/{id}` answers
/// with JSON — so the only way to fetch one is `Attachment.browser_download_url`. The instance's
/// own is asked for at the configured address with the token; an external one, a link the release's
/// author gave, at its own without.
async fn web_get(cx: &Cx, asset: &Attachment) -> Result<(String, forgejo_core::http::ByteStream)> {
    let client = cx.api.client();
    let given = &asset.browser_download_url;
    let trace = |url: &str| cx.trace(&format!("GET {}", forgejo_core::http::redact::url(url)));
    let (mime, body) = if asset.r#type == AttachmentType::External {
        trace(given);
        client.external_bytes(given).await?
    } else {
        let url = own_asset_path(given, &asset.uuid)
            .map_or_else(|| given.clone(), |path| format!("{}/{path}", client.web_base()));
        trace(&url);
        client.web_bytes(&url).await?
    };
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

// ------------------------------------------------------------------------------- helpers

fn check_readable(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path)
        .map_err(|e| support::usage(format!("cannot attach {}: {e}", path.display())))?;
    if meta.is_dir() {
        return Err(support::usage(format!(
            "{} is a directory; name the files instead (a shell glob such as ./dist/* expands to \
             them)",
            path.display()
        )));
    }
    Ok(())
}

/// `*` and `?` globbing on a single asset name.
///
/// Hand-written because `-p '*.tar.gz'` is the whole use case and a glob crate would be a new
/// dependency for eleven lines. There is no `/` to be special about: an asset name is one
/// segment, so `*` may match anything including dots.
fn glob_match(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    // Classic two-pointer wildcard match: `star`/`mark` remember where to resume after a `*`,
    // which keeps it linear instead of exponential on patterns like `*a*a*a*`.
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::capture::Buffer;
    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts, term: Term) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = forgejo_client::Api::new(client);
        let slug = Some(RepoSlug::new("perf3ct", "fjo"));
        Cx::for_test(api, slug, term, globals, forgejo_client::fields::FIELDS_RELEASE, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const RELEASE: &str = r#"{
        "id": 3, "tag_name": "v1.0.0", "name": "First", "draft": false, "prerelease": false,
        "body": "notes here", "html_url": "https://git.example.org/perf3ct/fjo/releases/tag/v1.0.0",
        "author": {"login": "alice"},
        "assets": [
            {"id": 11, "name": "fjo-x86_64.tar.gz", "size": 2048, "download_count": 7,
             "browser_download_url": "https://git.example.org/perf3ct/fjo/releases/download/v1.0.0/fjo-x86_64.tar.gz"},
            {"id": 12, "name": "checksums.txt", "size": 64, "download_count": 1,
             "browser_download_url": "https://git.example.org/perf3ct/fjo/releases/download/v1.0.0/checksums.txt"}
        ]
    }"#;

    fn by_tag() -> FakeTransport {
        FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        )
    }

    #[tokio::test]
    async fn view_renders_notes_and_an_asset_table() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        view(&mut cx, &ViewArgs { target: TagArgs { tag: "v1.0.0".to_owned() }, web: false })
            .await
            .unwrap();
        insta::assert_snapshot!("view_human", text(&buf));
    }

    /// The list on a terminal: padded columns and the counted banner.
    #[tokio::test]
    async fn list_renders_a_table_with_a_banner_on_a_terminal() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/releases",
                    Vec::from([
                        Canned::json(200, format!("[{RELEASE}]")),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args = ListArgs { draft: None, prerelease: None };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents: a missing tag reported without its request. Re-pointing the 404 at
    /// the release the user named rebuilt the error from scratch, which dropped the `request:`
    /// line and the status along with the classifier's work.
    #[tokio::test]
    async fn a_missing_release_names_the_tag_and_keeps_the_request() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/releases/tags/v9",
                    Canned::json(404, r#"{"message":"Not Found"}"#),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/fjo", Canned::json(200, "{}")),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let e = view(&mut cx, &ViewArgs { target: TagArgs { tag: "v9".to_owned() }, web: false })
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 5);
        let ErrorKind::ResourceNotFound { kind, id, .. } = e.kind() else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str()), (forgejo_core::error::Resource::Release, "v9"));
        assert_eq!(e.ctx.status, Some(404));
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/perf3ct/fjo/releases/tags/v9"));
    }

    /// Bug this prevents: `--verify-tag` turning the server's 404 into a usage error (exit 2),
    /// so a script testing for "not found" (5) missed it, and the request line was lost.
    #[test]
    fn an_unverified_tag_stays_a_not_found_and_says_how_to_fix_it() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: forgejo_core::error::Resource::Tag,
            id: "v9".into(),
            slug: Some(RepoSlug::new("perf3ct", "fjo")),
            org: None,
            server_message: None,
        })
        .with_ctx(forgejo_core::error::RequestCtx { status: Some(404), ..Default::default() });
        let e = unverified_tag(e, Some(&RepoSlug::new("perf3ct", "fjo")), "v9");
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.ctx.status, Some(404));
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("perf3ct/fjo has no tag \"v9\"; push the tag first"), "{msg}");

        let other = unverified_tag(
            Error::new(ErrorKind::Forbidden { server_message: "no".into() }),
            None,
            "v9",
        );
        assert!(other.ctx.hint.is_none(), "only a not-found is explained");
    }

    #[tokio::test]
    async fn view_json_projects_fields() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts {
            json: Some("tag_name,draft,prerelease".to_owned()),
            ..GlobalOpts::default()
        };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        view(&mut cx, &ViewArgs { target: TagArgs { tag: "v1.0.0".to_owned() }, web: false })
            .await
            .unwrap();
        insta::assert_snapshot!("view_json", text(&buf));
    }

    /// Bug this prevents: `release edit -n notes` on a **draft** release publishing it, which is
    /// what `EditReleaseOption` does — it serialises `draft: false` whether or not the user said
    /// anything about drafts.
    #[tokio::test]
    async fn edit_sends_only_what_was_asked_for() {
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/releases/3",
            Canned::json(200, RELEASE),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            title: None,
            notes: Some("new notes".to_owned()),
            notes_file: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        };
        edit(&mut cx, &args).await.unwrap();
        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/fjo/releases/3");
        assert_eq!(patch[0].body_str(), r#"{"body":"new notes"}"#);
    }

    /// Bug this prevents: uploading a second asset with a name that is already taken, leaving a
    /// release with two files called the same thing and a download that picks one at random.
    #[tokio::test]
    async fn uploading_over_an_existing_asset_needs_clobber() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checksums.txt");
        std::fs::write(&path, b"deadbeef").unwrap();

        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: Vec::from([path.clone()]),
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--clobber"), "{e}");
        assert!(e.to_string().contains("checksums.txt"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "POST"),
            "nothing is uploaded when the name is taken"
        );
    }

    /// The asset download goes to the **web** root, because no API route serves the bytes.
    #[tokio::test]
    async fn an_asset_is_fetched_from_the_web_root_not_the_api() {
        let fake = Arc::new(by_tag().on_fn(
            method!("GET"),
            "/perf3ct/fjo/releases/download/v1.0.0/checksums.txt",
            |_| Canned::new(200).with_header("content-type", "text/plain").with_body("deadbeef"),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let args = DownloadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            pattern: Vec::from(["checksums*".to_owned()]),
            archive: None,
            dir: Some(dir.path().to_path_buf()),
            output: None,
            clobber: false,
            skip_existing: false,
        };
        download(&mut cx, &globals, &args).await.unwrap();

        let get = fake
            .calls()
            .into_iter()
            .find(|c| c.path.ends_with("checksums.txt"))
            .expect("the asset request");
        // From the web root, rather than asking the API for bytes it does not serve.
        assert_eq!(get.path, "/perf3ct/fjo/releases/download/v1.0.0/checksums.txt", "{}", get.url);
        assert_eq!(std::fs::read(dir.path().join("checksums.txt")).unwrap(), b"deadbeef");
    }

    /// Bug this prevents: following an *external* attachment URL with the user's token attached.
    /// Forgejo lets a release point an asset at any host, so the URL is server-controlled data.
    #[tokio::test]
    async fn an_external_asset_is_downloaded_without_a_credential() {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::new(200).with_body("bytes")));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake.clone(), &buf, &globals, Term::piped());
        // The second is on the instance: the author of a release chose it all the same.
        for url in ["https://me:pw@files.example.net/x.tar.gz", "https://git.example.org/x"] {
            let asset = asset(url, AttachmentType::External);
            assert!(web_get(&cx, &asset).await.is_ok(), "{url}");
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
            let Err(e) = web_get(&cx, &odd).await else { panic!("refused: {url}") };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("is outside https://git.example.org"), "{e}");
            assert!(e.to_string().contains("will not send your token"), "{e}");
        }
        assert_eq!(fake.call_count(), sent, "not one byte is sent anywhere");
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
            let cx = Cx::for_test(
                forgejo_client::Api::new(client),
                Some(RepoSlug::new("o", "r")),
                Term::piped(),
                &GlobalOpts::default(),
                forgejo_client::fields::FIELDS_RELEASE,
                &Buffer::default(),
            );
            assert!(web_get(&cx, &asset(given, AttachmentType::Attachment)).await.is_ok());
            let call = fake.calls().pop().expect("one request");
            assert_eq!(call.url, format!("{base}{asked}"));
            assert_eq!(call.header("authorization"), Some("token t"));
        }
    }

    /// Bug this prevents: wrapping an upload failure in a local message. Forgejo answers 413
    /// when a repository's quota is exhausted — counting LFS, packages **and** release assets
    /// together — and `ErrorKind::QuotaExceeded` renders that with the remedy. A local
    /// "could not upload x.tar.gz" would throw away both the reason and the remedy, and would
    /// also lose the 413's exit code.
    #[tokio::test]
    async fn a_413_reaches_the_user_as_quota_exceeded() {
        let fake = Arc::new(by_tag().on(
            method!("POST"),
            "/api/v1/repos/perf3ct/fjo/releases/3/assets",
            Canned::json(413, r#"{"message":"quota exceeded"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.tar.gz");
        std::fs::write(&path, b"payload").unwrap();
        let args = UploadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            assets: Vec::from([path]),
            clobber: false,
            name: None,
        };
        let e = upload(&mut cx, &args).await.unwrap_err();
        assert!(
            matches!(&*e.kind, ErrorKind::QuotaExceeded { .. }),
            "a 413 must stay a quota error, not become a local message: {:?}",
            e.kind
        );
    }

    #[tokio::test]
    async fn a_pattern_that_matches_nothing_is_an_error_naming_the_assets() {
        let fake = Arc::new(by_tag());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = DownloadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            pattern: Vec::from(["*.deb".to_owned()]),
            archive: None,
            dir: None,
            output: None,
            clobber: false,
            skip_existing: false,
        };
        let e = download(&mut cx, &globals, &args).await.unwrap_err();
        assert!(e.to_string().contains("checksums.txt"), "{e}");
    }

    /// Bug this prevents: every file opened after the first in one invocation being appended to
    /// instead of replaced, so `-D dir --clobber` left the second asset as the old bytes with
    /// the new ones tacked on.
    #[tokio::test]
    async fn clobbering_two_assets_replaces_both() {
        let fake =
            Arc::new(by_tag().fallback(Canned::bytes(200, "application/octet-stream", "NEW")));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        crate::session::begin(&globals);
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let dir = tempfile::tempdir().unwrap();
        for name in ["fjo-x86_64.tar.gz", "checksums.txt"] {
            std::fs::write(dir.path().join(name), "OLD CONTENTS").unwrap();
        }
        let args = DownloadArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            pattern: Vec::new(),
            archive: None,
            dir: Some(dir.path().to_path_buf()),
            output: None,
            clobber: true,
            skip_existing: false,
        };
        download(&mut cx, &globals, &args).await.unwrap();
        for name in ["fjo-x86_64.tar.gz", "checksums.txt"] {
            let got = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert_eq!(got, "NEW", "{name}");
        }
    }

    /// Bug this prevents: a server-chosen asset name escaping `-D/--dir`. `browser_download_url`
    /// and the name beside it are both server data.
    #[test]
    fn an_asset_name_cannot_escape_the_download_directory() {
        let dir = tempfile::tempdir().unwrap();
        let args = DownloadArgs {
            target: TagArgs { tag: "v1".to_owned() },
            pattern: Vec::new(),
            archive: None,
            dir: Some(dir.path().to_path_buf()),
            output: None,
            clobber: false,
            skip_existing: false,
        };
        let dest = destination(&args, "../../etc/passwd").unwrap();
        assert_eq!(dest, Dest::File(dir.path().join("passwd")));
    }

    #[test]
    fn dash_means_stdout() {
        let args = DownloadArgs {
            target: TagArgs { tag: "v1".to_owned() },
            pattern: Vec::new(),
            archive: None,
            dir: None,
            output: Some("-".to_owned()),
            clobber: false,
            skip_existing: false,
        };
        assert_eq!(destination(&args, "x.tgz").unwrap(), Dest::Stdout);
    }

    #[test]
    fn globs_match_the_way_a_shell_would() {
        assert!(glob_match("*.tar.gz", "fjo-x86_64.tar.gz"));
        assert!(glob_match("fjo-*", "fjo-x86_64.tar.gz"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("checksums.???", "checksums.txt"));
        assert!(!glob_match("*.deb", "fjo.tar.gz"));
        // The pathological pattern that makes a naive recursive matcher hang.
        assert!(!glob_match("*a*a*a*a*a*a*b", &"a".repeat(40)));
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            title: None,
            notes: None,
            notes_file: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        };
        assert_eq!(edit(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const RELEASE: &str = r#"{
        "id": 3, "tag_name": "v1.0.0", "name": "First", "draft": false, "prerelease": false,
        "body": "notes here", "html_url": "https://forge.test/o/r/releases/tag/v1.0.0",
        "author": {"login": "alice"},
        "assets": [
            {"id": 11, "name": "fjo-x86_64.tar.gz", "size": 2048, "download_count": 7,
             "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/fjo-x86_64.tar.gz"},
            {"id": 12, "name": "checksums.txt", "size": 64, "download_count": 1,
             "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/checksums.txt"}
        ]
    }"#;
    const BARE: &str = r#"{"id": 4, "tag_name": "v0.1.0", "name": "", "draft": true,
        "prerelease": false, "body": "", "html_url": "https://forge.test/o/r/releases/tag/v0.1.0",
        "assets": []}"#;
    const ASSET: &str = r#"{"id": 13, "name": "notes.txt", "size": 5, "download_count": 0,
        "browser_download_url": "https://forge.test/o/r/releases/download/v1.0.0/notes.txt"}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/releases",
            t::one_page(&format!("[{RELEASE},{BARE}]")),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/releases", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/releases/tags/v0.1.0", Canned::json(200, BARE));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/releases/3", Canned::json(200, RELEASE));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/releases", Canned::json(201, RELEASE));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/releases/3", Canned::json(200, RELEASE));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/releases/3/assets/12", t::empty());
        let fake =
            t::on(fake, "POST", "/api/v1/repos/o/r/releases/3/assets", Canned::json(201, ASSET));
        let fake = t::on(
            fake,
            "GET",
            "/o/r/releases/download/v1.0.0/fjo-x86_64.tar.gz",
            Canned::bytes(200, "application/octet-stream", "TARBALL"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/o/r/releases/download/v1.0.0/checksums.txt",
            Canned::bytes(200, "text/plain", "deadbeef\n"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/archive/v1.0.0.tar.gz",
            Canned::bytes(200, "text/plain", "ARCHIVE\n"),
        );

        let dir = tempfile::tempdir().expect("a temporary directory");
        let root = dir.path().display().to_string();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "notes").expect("an asset to upload");
        let file = file.display().to_string();
        let (all, one, both) =
            (format!("{root}/all"), format!("{root}/one"), format!("{root}/both"));

        let runs: Vec<Vec<&str>> = vec![
            vec!["release", "list"],
            vec!["release", "list", "--json", "tag_name,draft"],
            vec!["release", "list", "--jq", ".[].tag_name"],
            vec!["release", "list", "--json"],
            vec!["release", "list", "-R", "o/empty"],
            vec!["release", "list", "-R", "o/empty", "--json", "id"],
            vec!["release", "view", "v1.0.0"],
            vec!["release", "view", "v0.1.0"],
            vec!["release", "view", "v1.0.0", "--json", "tag_name,name"],
            vec!["release", "view", "v1.0.0", "--jq", ".assets[].name"],
            vec!["release", "view", "v1.0.0", "--json"],
            vec!["release", "create", "v1.0.0", "-n", "notes here"],
            vec!["release", "create", "v1.0.0", "-n", "notes here", "--json", "id,tag_name"],
            vec!["release", "create", "v1.0.0", "-n", "notes here", "--jq", ".assets | length"],
            vec!["release", "create", "v1.0.0", &file],
            vec!["release", "edit", "v1.0.0", "--title", "First"],
            vec!["release", "edit", "v1.0.0", "--title", "First", "--json", "name"],
            vec!["release", "edit", "v1.0.0", "--title", "First", "--jq", ".html_url"],
            vec!["release", "delete", "v1.0.0", "--yes"],
            vec!["release", "delete", "v1.0.0", "--yes", "--json", "tag_name"],
            vec!["release", "delete", "v1.0.0", "--yes", "--jq", ".id"],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--yes"],
            vec![
                "release",
                "delete-asset",
                "v1.0.0",
                "checksums.txt",
                "--yes",
                "--json",
                "id,name",
            ],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--yes", "--jq", ".size"],
            vec!["release", "delete-asset", "v1.0.0", "checksums.txt", "--json"],
            vec!["release", "upload", "v1.0.0", &file],
            vec!["release", "upload", "v1.0.0", &file, "--json", "name,size"],
            vec!["release", "upload", "v1.0.0", &file, "--jq", ".[].name"],
            vec!["release", "upload", "v1.0.0", &file, "--json"],
            vec!["release", "download", "v1.0.0", "-D", &all],
            vec!["release", "download", "v1.0.0", "-D", &one, "-p", "*.txt", "--json", "id"],
            vec!["release", "download", "v1.0.0", "-D", &all, "--skip-existing"],
            vec!["release", "download", "v1.0.0", "-D", &both, "--jq", "."],
            vec!["release", "download", "v0.1.0"],
            vec!["release", "download", "v1.0.0", "-A", "tar.gz", "-O", "-"],
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        let report = t::output_report(&runs, &Arc::new(fake), t::checkout);
        insta::assert_snapshot!(report.replace(&root, "[tmp]"));
    }

    /// Bug this prevents: `--output` keeping only the last line of a download of several
    /// assets, because each line reopened (and so truncated) the file.
    #[test]
    fn a_download_of_several_assets_keeps_every_line_in_output() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/releases/tags/v1.0.0",
            Canned::json(200, RELEASE),
        )
        .fallback(Canned::bytes(200, "application/octet-stream", "NEW"));
        let dir = tempfile::tempdir().expect("a temporary directory");
        let (assets, report) = (dir.path().join("assets"), dir.path().join("report.txt"));
        let (assets, report_arg) = (assets.display().to_string(), report.display().to_string());
        let argv = ["release", "download", "v1.0.0", "-D", &assets, "--output", &report_arg];
        let (result, stdout) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        result.expect("the download succeeds");
        assert_eq!(stdout, "", "everything went to --output");
        let written = std::fs::read_to_string(&report).expect("--output was written");
        assert_eq!(
            written.replace(&assets, "[dir]"),
            "Downloaded [dir]/fjo-x86_64.tar.gz (3 B)\nDownloaded [dir]/checksums.txt (3 B)\n"
        );
    }

    /// Bug this prevents: `release create -n x -F notes.md` (and a missing `--notes-file`)
    /// blaming `-b/--body` and `-F/--body-file`, flags `release` does not have.
    #[test]
    fn a_notes_refusal_names_the_notes_flags() {
        for verb in ["create", "edit"] {
            let argv = ["release", verb, "v1.0.0", "-n", "x", "-F", "notes.md"];
            let (result, _) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
            let e = result.expect_err("two sources for the notes");
            assert_eq!(e.exit_code(), 2);
            assert_eq!(
                e.to_string(),
                "-n/--notes and -F/--notes-file both set the notes; use one of them",
                "{verb}"
            );
            let argv = ["release", verb, "v1.0.0", "-F", "/nonexistent/notes.md"];
            let (result, _) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
            let e = result.expect_err("an unreadable notes file").to_string();
            assert!(e.starts_with("-F/--notes-file /nonexistent/notes.md: "), "{verb}: {e}");
        }
    }
}
