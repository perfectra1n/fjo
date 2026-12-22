//! `fjo release` — releases and their assets.
//!
//! Their assets are in [`assets`].

use std::path::PathBuf;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::query::RepoCompareDiffQuery;
use forgejo_core::dry_run::withheld;
use forgejo_core::error::{Error, NotFound, Result};
use forgejo_core::types::sha::abbreviate;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_model::Release;
use futures::{StreamExt, TryStreamExt};

use crate::args::{SortOrder, YesArg};
use crate::cmd::issue::shared::{self, Cx, ReleasePatch};
use crate::cmd::support;
use crate::cmd::support::editor::{BodyNames, BodySource};
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::interact::{self, Holds};
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::transfer::{self, Save};
use crate::global::GlobalOpts;
use crate::output::{Table, Term, escape};

mod assets;

use assets::Upload;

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
  fjo release download v1.0.0 -A tar.gz -O - | tar tzf -
  fjo release view                       # the latest release
  fjo release edit v1.0.0 -e             # its notes, in your editor
  fjo release edit-asset v1.0.0 fjo.tgz --name fjo-linux.tgz";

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
    /// Delete releases
    Delete(DeleteArgs),
    /// Upload assets to an existing release
    Upload(UploadArgs),
    /// Download a release's assets, or its source archive
    Download(DownloadArgs),
    /// Delete assets from a release
    DeleteAsset(DeleteAssetArgs),
    /// Rename an asset of a release
    EditAsset(EditAssetArgs),
}

/// A release, by tag.
#[derive(Debug, ClapArgs)]
pub struct TagArgs {
    /// Tag name, e.g. v1.0.0
    #[arg(value_name = "TAG", value_parser = crate::args::ref_name)]
    pub tag: String,
}

/// A release by tag, or the latest one.
#[derive(Debug, Default, ClapArgs)]
pub struct MaybeTagArgs {
    /// Tag name. Defaults to the latest release that is neither a draft nor a prerelease
    #[arg(value_name = "TAG", value_parser = crate::args::ref_name)]
    pub tag: Option<String>,
}

#[derive(Debug, Default, ClapArgs)]
pub struct ListArgs {
    /// Only drafts, or only published releases
    #[arg(long, value_name = "BOOL")]
    pub draft: Option<bool>,

    /// Only prereleases, or only stable releases
    #[arg(long, value_name = "BOOL")]
    pub prerelease: Option<bool>,

    /// Newest first (desc, the default), or oldest first
    #[arg(long, value_enum, value_name = "ORDER")]
    pub order: Option<SortOrder>,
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

    /// Write the notes in the editor, starting from the ones the other flags give
    #[arg(short = 'e', long)]
    pub editor: bool,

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
    pub target: MaybeTagArgs,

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

    /// Edit the notes in the editor, starting from the ones it has
    #[arg(short = 'e', long, conflicts_with_all = ["notes", "notes_file"])]
    pub editor: bool,

    /// Branch or commit the tag is made at when a draft is published
    #[arg(long = "target", value_name = "REF", value_parser = crate::args::ref_name)]
    pub commitish: Option<String>,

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
    /// The releases to delete, by tag. All are checked before any is deleted
    #[arg(value_name = "TAG", required = true, value_parser = crate::args::ref_name)]
    pub tags: Vec<String>,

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

    /// Replace an asset of the same name instead of failing. The new file is uploaded as
    /// `fjo-replacing-NAME` first, and an asset already called that, which an interrupted
    /// replacement leaves, is deleted as well
    #[arg(long)]
    pub clobber: bool,

    /// Name the asset something other than the file's basename. Only with one file
    #[arg(long, value_name = "NAME", value_parser = transfer::file_name)]
    pub name: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs {
    #[command(flatten)]
    pub target: MaybeTagArgs,

    /// Only the asset with this name, or those whose name matches this glob (*, ?). Repeatable
    #[arg(short = 'p', long, value_name = "GLOB")]
    pub pattern: Vec<String>,

    /// Download the source archive instead of the assets
    #[arg(short = 'A', long, value_name = "FORMAT", value_enum, conflicts_with = "pattern")]
    pub archive: Option<Archive>,

    #[command(flatten)]
    pub save: Save,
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

    /// The assets to delete, by name. All are checked before any is deleted
    #[arg(value_name = "NAME", required = true)]
    pub names: Vec<String>,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct EditAssetArgs {
    #[command(flatten)]
    pub target: TagArgs,

    /// The asset's name, as `fjo release view` prints it
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Its new name
    #[arg(long = "name", value_name = "NEW-NAME", value_parser = transfer::file_name)]
    pub new_name: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::Upload(_) | Cmd::DeleteAsset(_) | Cmd::EditAsset(_) => {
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
            Cmd::Upload(a) => assets::upload(cx, a).await,
            Cmd::Download(a) => assets::download(cx, globals, a).await,
            Cmd::DeleteAsset(a) => assets::delete(cx, a).await,
            Cmd::EditAsset(a) => assets::edit(cx, a).await,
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
        let window = support::Window::new(globals);
        if a.order == Some(SortOrder::Asc) {
            // Forgejo lists them newest first and takes no order, so the oldest are at the end.
            let mut items: Vec<Release> =
                ops.list_releases(owner, name, &query).try_collect().await?;
            items.reverse();
            let total = Some(items.len() as u64);
            window.apply_vec(&mut items);
            support::Fetched { items, total, window }
        } else {
            support::fetch(globals, window, ops.list_releases(owner, name, &query), |p| {
                ops.list_releases_page(owner, name, &query, p)
            })
            .await?
        }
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

/// The repository's git tags, all of them in one request.
async fn git_tags(cx: &Cx) -> Result<Vec<String>> {
    match cx.api.repo().list_git_refs(cx.owner()?, cx.name()?, "tags").await {
        Ok(refs) => Ok(refs
            .iter()
            .filter_map(|r| r.r#ref.strip_prefix("refs/tags/").map(str::to_owned))
            .collect()),
        // Its answer when nothing matches.
        Err(e) if e.not_found() == Some(NotFound::Object) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// The tag of every release there is, drafts among them for who may write releases.
async fn release_tags(cx: &Cx) -> Result<Vec<String>> {
    let query = forgejo_client::query::RepoListReleasesQuery::default();
    let all = cx.api.repo().list_releases(cx.owner()?, cx.name()?, &query);
    all.map_ok(|release| release.tag_name).try_collect().await
}

/// The tag of `tags` that Forgejo may take for `tag`: it looks a release or a tag up by the lower
/// case of the name (`GetRelease` in `models/repo/release.go`).
fn twin<'a>(tags: &'a [String], tag: &str) -> Option<&'a str> {
    tags.iter().map(String::as_str).find(|t| *t != tag && same_name_ci(t, tag))
}

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    // Every asset is checked before the release exists. Creating a release and *then* failing on
    // a mistyped path leaves a published, empty release behind, which somebody has to clean up
    // by hand — and which a CI job has already announced.
    assets::check(&a.assets)?;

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

    // Forgejo makes the release for the tag it already has in another case, `v1` for `V1`. Who
    // may write releases but not read the code cannot be told beforehand.
    let tags = git_tags(cx).await.unwrap_or_else(|e| {
        cx.trace(&format!("could not list the git tags: {e}"));
        Vec::new()
    });
    if let Some(twin) = twin(&tags, &a.tag) {
        return Err(support::usage(format!(
            "the repository has a tag {twin}, and Forgejo ignores case when it looks for {}: it \
             could make the release for {twin}. Pick a tag that differs in more than case",
            a.tag
        )));
    }

    if a.target.is_some() && tags.contains(&a.tag) {
        support::warn(&target_does_not_move(&a.tag));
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

    if a.editor {
        // Saved empty, it is a release without notes, as in `gh`.
        notes = cx.interact.edit(&notes, support::Ext::Markdown, Holds::Notes)?;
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
    interact::delivered();

    if release.tag_name != a.tag && same_name_ci(&release.tag_name, &a.tag) {
        support::warn(&format!(
            "note: Forgejo already knew the tag {} and made the release for it, not for {}",
            release.tag_name, a.tag
        ));
    }

    let mut steps = Steps::default();
    steps.done(format!("release {} was created ({})", release.tag_name, release.html_url));
    let to = Upload { release: &release, rename: None, clobber: false };
    let uploaded = assets::upload_all(cx, &to, &a.assets, &mut steps).await?;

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
    let release = shared::release_for(cx, a.target.tag.as_deref()).await?;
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
    if a.title.as_deref().is_some_and(str::is_empty) {
        return Err(kept_as_is("title", "--title"));
    }
    if notes.as_deref().is_some_and(str::is_empty) {
        return Err(kept_as_is("notes", "the notes"));
    }

    let mut patch = ReleasePatch {
        tag_name: a.new_tag.clone(),
        target_commitish: a.commitish.clone(),
        name: a.title.clone(),
        body: notes,
        draft: a.draft,
        prerelease: a.prerelease,
    };
    if patch.is_empty() && !a.editor {
        return Err(support::usage(
            "nothing to change; pass --title, -n/--notes, -F/--notes-file, -e/--editor, --draft, \
             --prerelease, --tag or --target",
        ));
    }

    let existing = shared::release_by_tag(cx, &a.target.tag).await?;
    if a.editor {
        let seed = support::editor::prose(&existing.body);
        let edited = cx.interact.edit(&seed, support::Ext::Markdown, Holds::Notes)?;
        if edited.is_empty() && !seed.is_empty() {
            return Err(kept_as_is("notes", "the notes"));
        }
        patch.body = (edited != seed).then_some(edited);
        if patch.is_empty() {
            return Err(support::usage("nothing to change: the notes were saved as they were"));
        }
    }
    if let Some(note) = unused_target(cx, a, &existing).await? {
        support::warn(&note);
    }
    // A sparse patch matters most here: `EditReleaseOption` sends `draft: false` whether or not
    // the user asked, so a `-n notes` edit of a draft release would publish it.
    let release = shared::patch_release(cx, existing.id, &patch).await?;
    interact::delivered();
    cx.emit.one_text(&release, |_| {
        format!("Updated {} {}\n{}\n", kind(&release), release.tag_name, release.html_url)
    })
}

/// That the `--target` of an edit does nothing, when the release ends with a git tag that exists:
/// `--tag`'s, or the one it has. Whether it is published does not say so either way.
async fn unused_target(cx: &Cx, a: &EditArgs, existing: &Release) -> Result<Option<String>> {
    if a.commitish.is_none() {
        return Ok(None);
    }
    let tag = a.new_tag.as_deref().unwrap_or(&existing.tag_name);
    // Only a note: the edit does not depend on it.
    match cx.api.repo().get_tag(cx.owner()?, cx.name()?, tag).await {
        Ok(_) => Ok(Some(target_does_not_move(tag))),
        Err(e) => {
            cx.trace(&format!("no git tag {tag}: {e}"));
            Ok(None)
        }
    }
}

/// `--target` is for a tag that has yet to be made: a release takes the git tag `tag` where it is
/// (`createTag` in `services/release/release.go`).
fn target_does_not_move(tag: &str) -> String {
    format!("note: the git tag {tag} exists already, and --target does not move it")
}

/// Forgejo takes an empty title or empty notes in an edit for ones that were not sent, and answers
/// as though the edit had been made.
fn kept_as_is(what: &str, empty: &str) -> Error {
    support::usage(format!(
        "{empty} cannot be empty: Forgejo keeps the {what} a release has when an edit gives none"
    ))
}

// -------------------------------------------------------------------------------- delete

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let (tags, releases) = if a.cleanup_tag {
        (git_tags(cx).await?, release_tags(cx).await?)
    } else {
        (Vec::new(), Vec::new())
    };
    let plan = Plan::resolve(
        &a.tags,
        async |tag: &String| {
            let release = shared::release_by_tag(cx, tag).await?;
            // Forgejo makes a draft's tag when it is published, so one that never was has none.
            // Asked now, because deleting the tag of such a draft answers as though it had one.
            let tagged = a.cleanup_tag && (!release.draft || tags.contains(&release.tag_name));
            // Its tag is deleted by name, which Forgejo looks up ignoring case, among releases:
            // one of a draft, which has no git tag, stops it as well.
            let other = twin(&tags, &release.tag_name).map(|t| ("git tag", t));
            let other =
                other.or_else(|| twin(&releases, &release.tag_name).map(|t| ("release", t)));
            if let Some((what, twin)) = other.filter(|_| tagged) {
                return Err(support::usage(format!(
                    "the repository also has a {what} {twin}, and Forgejo ignores case when it \
                     looks for the tag to delete; leave out --cleanup-tag, and delete {} with git",
                    release.tag_name
                )));
            }
            Ok((release, tagged))
        },
        |(release, _)| release.id,
    )
    .await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |(release, _)| {
        format!(
            "Delete {} {} and its {} asset(s) from {repo}",
            kind(release),
            release.tag_name,
            release.assets.len()
        )
    })?;
    let several = a.tags.len() > 1;
    plan.run(async |(release, tagged)| {
        let tag = &release.tag_name;
        let deleted = cx.api.repo().delete_release(cx.owner()?, cx.name()?, release.id.get()).await;
        // A dry run goes on to the tag, which the release's own write says nothing about.
        let preview = match deleted {
            Err(e) if withheld(&e) => Some(e),
            other => other.map(|()| None)?,
        };
        let how = if tagged {
            match delete_tag(cx, tag).await {
                Err(e) if withheld(&e) => "",
                Err(e) => {
                    // Its release is one of those deleted, whatever the error says of the tag.
                    if several {
                        cx.emit.one_text(&release, |_| {
                            format!("Deleted release {tag}, but not its git tag\n")
                        })?;
                    }
                    return Err(e);
                }
                Ok(how) => how,
            }
        } else {
            if a.cleanup_tag {
                support::note(&cx.term, &format!("there is no git tag {tag} to delete"));
            }
            ""
        };
        match preview {
            Some(e) => Err(e),
            None => cx.emit.one_text(&release, |_| format!("Deleted release {tag}{how}\n")),
        }
    })
    .await
}

/// Delete the git tag `tag`, whose release was just deleted, and answer how that ends the
/// sentence about the release.
async fn delete_tag(cx: &Cx, tag: &str) -> Result<&'static str> {
    match cx.api.repo().delete_tag(cx.owner()?, cx.name()?, tag).await {
        Ok(()) => Ok(" and its git tag"),
        Err(e) if e.not_found() == Some(NotFound::Object) => {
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

#[cfg(test)]
mod command_tests;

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

    fn maybe(tag: &str) -> MaybeTagArgs {
        MaybeTagArgs { tag: Some(tag.to_owned()) }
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
        view(&mut cx, &ViewArgs { target: maybe("v1.0.0"), web: false }).await.unwrap();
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
        let args = ListArgs::default();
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
                .on(method!("GET"), "/api/v1/repos/perf3ct/fjo", Canned::json(200, "{}"))
                .on(method!("GET"), "/api/v1/repos/perf3ct/fjo/releases", Canned::json(200, "[]")),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let e = view(&mut cx, &ViewArgs { target: maybe("v9"), web: false }).await.unwrap_err();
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
        view(&mut cx, &ViewArgs { target: maybe("v1.0.0"), web: false }).await.unwrap();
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
            editor: false,
            commitish: None,
        };
        edit(&mut cx, &args).await.unwrap();
        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/fjo/releases/3");
        assert_eq!(patch[0].body_str(), r#"{"body":"new notes"}"#);
    }

    /// `release edit v1.0.0 -e`, with `script` as the editor: the outcome, the notes it was given,
    /// and the body of each PATCH.
    #[cfg(unix)]
    async fn edited(script: &str) -> (Result<()>, String, Vec<String>) {
        use std::os::unix::fs::PermissionsExt as _;
        let fake = Arc::new(by_tag().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/releases/3",
            Canned::json(200, RELEASE),
        ));
        let dir = tempfile::tempdir().unwrap();
        let (editor, seed) = (dir.path().join("editor"), dir.path().join("seed"));
        let text = format!("#!/bin/sh\ncp \"$1\" '{}'\n{script}\n", seed.display());
        std::fs::write(&editor, text).unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (buf, globals) = (Buffer::default(), GlobalOpts::default());
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        cx.interact = support::Interact::for_test(&editor.display().to_string());
        let args = EditArgs {
            target: TagArgs { tag: "v1.0.0".to_owned() },
            title: None,
            notes: None,
            notes_file: None,
            editor: true,
            commitish: None,
            draft: None,
            prerelease: None,
            new_tag: None,
        };
        let result = edit(&mut cx, &args).await;
        let sent = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/fjo/releases/3");
        let sent = sent.iter().map(|c| c.body_str().to_owned()).collect();
        (result, std::fs::read_to_string(seed).unwrap(), sent)
    }

    /// `edit -e` starts from the notes there are, and sends only what became of them.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_editor_starts_from_the_notes_there_are() {
        let (result, seed, sent) = edited("printf 'more\\n' >> \"$1\"").await;
        result.unwrap();
        assert_eq!(seed.trim_end(), "notes here");
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("notes here") && sent[0].contains("more"), "{sent:?}");
        assert!(!sent[0].contains("draft"), "{sent:?}");

        let (result, _, sent) = edited("true").await;
        assert!(result.unwrap_err().to_string().contains("nothing to change"));
        assert!(sent.is_empty(), "{sent:?}");

        // Forgejo would keep the old notes, and answer as though they had been cleared.
        let (result, _, sent) = edited(": > \"$1\"").await;
        assert!(result.unwrap_err().to_string().contains("Forgejo keeps the notes"));
        assert!(sent.is_empty(), "{sent:?}");
    }

    /// Bug this prevents: `edit v1 --tag v2 --target REF` told that `--target` does nothing, when
    /// it is where `v2` is made; and nothing said for a draft whose tag is there already.
    #[tokio::test]
    async fn an_edit_says_when_its_target_moves_no_tag() {
        // One is there, and the others are not.
        let tag = "/api/v1/repos/perf3ct/fjo/tags/there";
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            tag,
            Canned::json(200, r#"{"name":"there"}"#),
        ));
        let (buf, globals) = (Buffer::default(), GlobalOpts::default());
        let cx = cx(Arc::clone(&fake), &buf, &globals, Term::piped());
        let said = async |has: &str, draft: bool, to: Option<&str>, target: Option<&str>| {
            let release = serde_json::json!({"id": 3, "tag_name": has, "draft": draft});
            let release: Release = serde_json::from_value(release).unwrap();
            let args = EditArgs {
                target: TagArgs { tag: has.to_owned() },
                title: None,
                notes: None,
                notes_file: None,
                editor: false,
                commitish: target.map(str::to_owned),
                draft: None,
                prerelease: None,
                new_tag: to.map(str::to_owned),
            };
            unused_target(&cx, &args, &release).await.unwrap()
        };
        let note = "note: the git tag there exists already, and --target does not move it";
        for draft in [true, false] {
            assert_eq!(said("there", draft, None, Some("main")).await.as_deref(), Some(note));
            assert_eq!(
                said("gone", draft, Some("there"), Some("main")).await.as_deref(),
                Some(note)
            );
            assert_eq!(said("there", draft, Some("new"), Some("main")).await, None);
            assert_eq!(said("gone", draft, None, Some("main")).await, None);
        }
        let asked = fake.call_count();
        assert_eq!(said("there", false, None, None).await, None);
        assert_eq!(fake.call_count(), asked, "nothing is asked without --target");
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
        let e = assets::upload(&mut cx, &args).await.unwrap_err();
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
            target: maybe("v1.0.0"),
            pattern: Vec::from(["checksums*".to_owned()]),
            archive: None,
            save: Save {
                dir: Some(dir.path().to_path_buf()),
                output: None,
                clobber: false,
                skip_existing: false,
            },
        };
        assets::download(&mut cx, &globals, &args).await.unwrap();

        let get = fake
            .calls()
            .into_iter()
            .find(|c| c.path.ends_with("checksums.txt"))
            .expect("the asset request");
        // From the web root, rather than asking the API for bytes it does not serve.
        assert_eq!(get.path, "/perf3ct/fjo/releases/download/v1.0.0/checksums.txt", "{}", get.url);
        assert_eq!(std::fs::read(dir.path().join("checksums.txt")).unwrap(), b"deadbeef");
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
        let e = assets::upload(&mut cx, &args).await.unwrap_err();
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
            target: maybe("v1.0.0"),
            pattern: Vec::from(["*.deb".to_owned()]),
            archive: None,
            save: Save { dir: None, output: None, clobber: false, skip_existing: false },
        };
        let e = assets::download(&mut cx, &globals, &args).await.unwrap_err();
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
            target: maybe("v1.0.0"),
            pattern: Vec::new(),
            archive: None,
            save: Save {
                dir: Some(dir.path().to_path_buf()),
                output: None,
                clobber: true,
                skip_existing: false,
            },
        };
        assets::download(&mut cx, &globals, &args).await.unwrap();
        for name in ["fjo-x86_64.tar.gz", "checksums.txt"] {
            let got = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert_eq!(got, "NEW", "{name}");
        }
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
            editor: false,
            commitish: None,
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
