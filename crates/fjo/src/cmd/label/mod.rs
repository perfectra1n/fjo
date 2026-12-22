//! `fjo label` — labels, at repository *and* organization scope.
//!
//! # Why `--org` is on every subcommand
//!
//! Forgejo (like Gitea, unlike GitHub) has organization-level labels: `/orgs/{org}/labels`
//! alongside `/repos/{owner}/{repo}/labels`. They are separate objects with separate ids on
//! separate routes, and an issue can carry either. A `label` group that only knew about
//! repository labels would silently be half a group — `fjo label list` on a repo in an
//! organization would omit the labels most of its issues actually use.
//!
//! There is a known upstream wart worth being explicit about: creating an organization label
//! does **not** associate it with any repository, and it does not appear in a repository's
//! label list. That is Forgejo's behaviour, not a bug here, and it is why `list` renders a
//! `SCOPE` column when both scopes are shown — otherwise "I created it and it vanished" is the
//! only conclusion available.
//!
//! # `clone`, `import` and `create --update-existing`
//!
//! Each makes the scope hold some labels: copied from another repository, read from a label
//! file ([`file`](mod@file)), or the one on the command line. None of them is a single API call. Each
//! checks the names the scope already has first and leaves them alone unless told to update
//! them, so re-running any of them is safe; `clone` and `import` share one engine, [`sync`].

pub mod file;
pub mod sync;

use clap::{Args as ClapArgs, Subcommand, ValueEnum};
use forgejo_core::error::Result;
use forgejo_core::error::render::Command;
use forgejo_core::types::{HexColor, RepoSlug};
use forgejo_model::Label;

use crate::args::{DefaultOwner, RepoArg, SortOrder, YesArg};
use crate::cmd::issue::shared::{self, Cx, LabelPatch};
use crate::cmd::support;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::resolve::{self, LabelScope, Matching, Miss};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{FileArg, Shape, value_file};
use crate::global::GlobalOpts;

use file::{LabelColor, LabelFile, LabelSpec};
use sync::{Fields, OnExisting, SyncReport, Twins};

/// The label file `label import` was given.
struct ReadFile {
    labels: LabelFile,
    /// As it was read.
    text: String,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage repository and organization labels.

Use --org to manage organization labels. They are available to the organization's
repositories but are only listed here with --org.

A label file has one label per line, `#rrggbb name ; description ; exclusive,archived`,
the last two optional. The second field is always the description; leave it empty to set only
the flags: `#rrggbb name ; ; archived`. Forgejo's label templates and tea's files (the first two
fields) import as they are.

  fjo label list
  fjo label list -S bug --sort name --order desc
  fjo label list --web
  fjo label create bug -c e11d21 -d 'Something is broken'
  fjo label create bug -c b60205 --update-existing
  fjo label edit bug --name defect
  fjo label delete wontfix duplicate --yes
  fjo label clone forgejo/forgejo
  fjo label export > labels.txt
  fjo label import labels.txt -R acme/other --update-existing
  fjo label list --org acme";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List labels
    List(ListArgs),
    /// Create a label
    Create(CreateArgs),
    /// Change a label's name, colour or description
    Edit(EditArgs),
    /// Delete labels
    Delete(DeleteArgs),
    /// Copy labels from another repository
    Clone(CloneArgs),
    /// Write the labels as a label file
    Export(ExportArgs),
    /// Create labels from a label file
    Import(ImportArgs),
}

/// `--org acme` moves every subcommand to the organization's labels.
#[derive(Debug, Default, ClapArgs, Clone)]
pub struct ScopeArgs {
    /// Work on this organization's labels instead of the repository's
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: Option<String>,
}

/// What `label list --sort` orders by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LabelSort {
    /// When the label was made (its id)
    Created,
    /// Its name, ignoring case
    Name,
}

#[derive(Debug, Default, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Also show the organization's labels alongside the repository's
    #[arg(long, conflicts_with = "org")]
    pub include_org: bool,

    /// Only labels whose name or description contains this text, ignoring case
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Sort the labels; the server's order when omitted
    #[arg(long, value_enum, value_name = "FIELD")]
    pub sort: Option<LabelSort>,

    /// Ascending or descending, with --sort
    #[arg(long, value_enum, value_name = "ORDER", requires = "sort")]
    pub order: Option<SortOrder>,

    /// Open the labels page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Label name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Colour as RRGGBB, with or without a leading '#'
    ///
    /// Short-only: the global `--color` (when to colourise output) already claims the long
    /// name, and clap answers a duplicate long name with a panic rather than an error.
    #[arg(value_parser = crate::args::refusing::<HexColor>, short = 'c', value_name = "HEX")]
    pub color: Option<HexColor>,

    /// What the label means
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Make the label mutually exclusive within its `scope/` prefix (Forgejo-only)
    #[arg(long)]
    pub exclusive: bool,

    /// Update the label of this name if there is one (only what is given here), instead of
    /// refusing
    #[arg(long)]
    pub update_existing: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    /// The label to change, by name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// New name
    #[arg(long = "name", value_name = "NAME")]
    pub new_name: Option<String>,

    /// New colour, as RRGGBB. Short-only; see `CreateArgs::color`
    #[arg(value_parser = crate::args::refusing::<HexColor>, short = 'c', value_name = "HEX")]
    pub color: Option<HexColor>,

    /// New description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Make the label mutually exclusive, or stop it being so
    #[arg(long, value_name = "BOOL")]
    pub exclusive: Option<bool>,

    /// Archive the label, or un-archive it
    #[arg(long, value_name = "BOOL")]
    pub archived: Option<bool>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The labels to delete, by name. All are checked before any is deleted
    #[arg(value_name = "NAME", required = true, num_args = 1..)]
    pub names: Vec<String>,

    #[command(flatten)]
    pub scope: ScopeArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct CloneArgs {
    /// Repository to copy labels from. A bare NAME is a repository of the owner whose labels are
    /// filled: the repository's, or --org's
    #[arg(value_name = "OWNER/NAME")]
    pub source: RepoArg,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Update a label of the same name instead of leaving it alone
    #[arg(long, alias = "overwrite")]
    pub update_existing: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ExportArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct ImportArgs {
    /// The label file; '-' reads stdin
    #[arg(value_name = "FILE")]
    pub file: FileArg,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Update labels that already exist instead of leaving them alone
    #[arg(long)]
    pub update_existing: bool,
}

impl Cmd {
    fn scope(&self) -> &ScopeArgs {
        match self {
            Self::List(a) => &a.scope,
            Self::Create(a) => &a.scope,
            Self::Edit(a) => &a.scope,
            Self::Delete(a) => &a.scope,
            Self::Clone(a) => &a.scope,
            Self::Export(a) => &a.scope,
            Self::Import(a) => &a.scope,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) =
        Emit::prepare(globals, FieldTable::Model(forgejo_client::fields::FIELDS_LABEL))?
    else {
        return Ok(());
    };
    // The whole file is read and checked before the runtime exists: a bad row changes nothing.
    let wanted = match &args.command {
        Cmd::Import(a) => {
            let text = value_file::read_value("FILE", &a.file, Shape::Verbatim)?;
            Some(ReadFile { labels: text.parse()?, text })
        }
        _ => None,
    };

    support::with_runtime(globals, async |rt| {
        // `--org` genuinely needs no repository, and resolving one anyway would make
        // `fjo label list --org acme` fail outside a checkout for no reason.
        let scope_args = args.command.scope();
        let cx = &mut match &scope_args.org {
            Some(_) => Cx::global(rt, emit),
            None => Cx::in_repo(rt, globals, emit)?,
        };
        let scope = scope_of(cx, scope_args)?;

        match &args.command {
            Cmd::List(a) => list(cx, globals, &scope, a).await,
            Cmd::Create(a) => create(cx, &scope, a).await,
            Cmd::Edit(a) => edit(cx, &scope, a).await,
            Cmd::Delete(a) => delete(cx, &scope, a).await,
            Cmd::Clone(a) => {
                let source = source_of(cx, rt.host_of(&a.source)?, &scope, a).await?;
                clone_from(cx, &scope, &source, a).await
            }
            Cmd::Export(_) => export(cx, &scope).await,
            Cmd::Import(a) => match &wanted {
                Some(file) => import(cx, &scope, file, a).await,
                None => Ok(()),
            },
        }
    })
}

fn scope_of(cx: &Cx, args: &ScopeArgs) -> Result<LabelScope> {
    Ok(match &args.org {
        Some(org) => LabelScope::Org(org.clone()),
        None => LabelScope::Repo(cx.repo()?.clone()),
    })
}

/// `--update-existing`, as the sync engine takes it, updating `fields`.
fn on_existing(update: bool, fields: Fields) -> OnExisting {
    if update { OnExisting::Update(fields) } else { OnExisting::Skip }
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, scope: &LabelScope, a: &ListArgs) -> Result<()> {
    if a.web {
        return cx.interact.open(&labels_page(cx, scope, a)?);
    }
    let mut rows: Vec<(String, Label)> = if a.include_org {
        // Two independent scope walks, so they run at the same time rather than one after the
        // other.
        //
        // `join!`, never `try_join!`, and that is the whole point: the owner of a personal
        // repository is a user, and `/orgs/{user}/labels` 404s for one. That is not a failure of
        // `--include-org` — the user asked for organization labels "as well", not "instead" — so
        // the org arm is *allowed* to 404, which is traced and dropped. `try_join!` would
        // abandon the repository's labels the moment that tolerated 404 arrived and turn a
        // working command into a hard error. Any other failure (a token without the scope, a
        // 5xx) is the command's: a list silently missing the org's labels would read as an
        // organization that has none.
        let owner = cx.repo()?.owner.clone();
        let org_scope = LabelScope::Org(owner.clone());
        let (repo, org) =
            futures::join!(resolve::labels(&cx.api, scope), resolve::labels(&cx.api, &org_scope));
        // Reassembled repository-first, organization-second, which is the order the serial
        // version produced and the order the SCOPE column is read in.
        let mut rows: Vec<(String, Label)> =
            repo?.into_iter().map(|l| (scope_word(scope), l)).collect();
        match org {
            Ok(org) => rows.extend(org.into_iter().map(|l| ("org".to_owned(), l))),
            Err(e) if e.is_not_found() => {
                cx.trace(&format!("--include-org: {owner} has no organization labels ({e})"));
            }
            Err(e) => return Err(e),
        }
        rows
    } else {
        resolve::labels(&cx.api, scope).await?.into_iter().map(|l| (scope_word(scope), l)).collect()
    };
    // The label routes take no search, and their `sort` knows no creation order, so both happen
    // here, on every label, before the window is cut.
    if let Some(text) = &a.search {
        rows.retain(|(_, l)| matches(l, text));
    }
    if let Some(sort) = a.sort {
        sort_labels(&mut rows, sort, a.order.unwrap_or(SortOrder::Asc));
    }

    // Counted before the cap is applied: `resolve::labels` walks the whole collection, so the total
    // the banner needs is already here and costs no second request.
    let total = rows.len() as u64;
    let window = support::Window::new(globals);
    window.apply_vec(&mut rows);

    let labels: Vec<&Label> = rows.iter().map(|(_, l)| l).collect();
    if rows.is_empty() && !cx.emit.machine() {
        let otherwise = match &a.search {
            Some(text) => format!("no labels in {scope} match {text:?}"),
            None => format!("no labels in {scope}"),
        };
        support::note(&cx.term, &window.empty_note(Some(total), otherwise));
    }
    let term = *cx.emit.term();
    cx.emit.one(&labels, |table| {
        if rows.is_empty() {
            return;
        }
        let scoped = a.include_org;
        if scoped {
            table.headers(["SCOPE", "NAME", "COLOR", "DESCRIPTION"]);
        } else {
            table.headers(["NAME", "COLOR", "DESCRIPTION"]);
        }
        for (where_, label) in &rows {
            let mut cells = Vec::new();
            if scoped {
                cells.push(where_.clone());
            }
            cells.push(support::render::label_chip(&term, label));
            cells.push(shown(&label.color));
            cells.push(label.description.clone());
            table.row(cells);
        }
        table.banner(support::banner(
            rows.len(),
            Some(total),
            &format!("label{} in {scope}", support::plural_s(total)),
        ));
    })
}

/// The page `list --web` opens. It sorts by name either way (`RetrieveLabels`' `sort`), and shows
/// an organization's labels beside its repository's.
fn labels_page(cx: &Cx, scope: &LabelScope, a: &ListArgs) -> Result<support::WebUrl> {
    let page = match scope {
        LabelScope::Repo(slug) => cx.web.clone().repo(slug)?.segment("labels")?,
        LabelScope::Org(org) => {
            cx.web.clone().segment("org")?.segment(org)?.path("settings/labels")
        }
    };
    let by_creation = a.sort == Some(LabelSort::Created);
    support::left_behind(
        "labels page",
        &[("--search", a.search.is_some()), ("--sort created", by_creation)],
    );
    let sort = match (a.sort, a.order) {
        (Some(LabelSort::Name), Some(SortOrder::Desc)) => "reversealphabetically",
        (Some(LabelSort::Name), _) => "alphabetically",
        (Some(LabelSort::Created) | None, _) => return Ok(page),
    };
    Ok(page.query(&[("sort", sort)]))
}

/// `-S/--search`: the text in the name or the description, ignoring case.
fn matches(label: &Label, text: &str) -> bool {
    let text = text.to_lowercase();
    label.name.to_lowercase().contains(&text) || label.description.to_lowercase().contains(&text)
}

/// `--sort` and `--order`. Stable, so labels that compare equal keep the server's order.
fn sort_labels(rows: &mut [(String, Label)], sort: LabelSort, order: SortOrder) {
    let ordering = |a: &Label, b: &Label| match sort {
        LabelSort::Created => a.id.cmp(&b.id),
        LabelSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    };
    // The comparator is reversed rather than the result, so labels that compare equal keep the
    // server's order either way.
    match order {
        SortOrder::Asc => rows.sort_by(|(_, a), (_, b)| ordering(a, b)),
        SortOrder::Desc => rows.sort_by(|(_, a), (_, b)| ordering(b, a)),
    }
}

fn scope_word(scope: &LabelScope) -> String {
    match scope {
        LabelScope::Repo(_) => "repo".to_owned(),
        LabelScope::Org(_) => "org".to_owned(),
    }
}

// -------------------------------------------------------------------------------- create

/// Forgejo's own default when the web UI creates a label with no colour chosen.
///
/// The API rejects an empty colour outright, so a porcelain `create` has to pick something; the
/// alternative is making `-c` mandatory, which no other label tool does.
const DEFAULT_COLOR: &str = "#ededed";

async fn create(cx: &mut Cx, scope: &LabelScope, a: &CreateArgs) -> Result<()> {
    // Forgejo would make a second label of the same name, which `-l bug` can then never tell
    // apart from the first, so the name is checked before the write.
    let existing = resolve::labels(&cx.api, scope).await?;
    // The rule every lookup by name follows: ignoring case, an exact match winning, ambiguous
    // only when nothing matches exactly and several match ignoring case.
    let taken = match resolve::pick(&existing, &a.name, |l| l.name.as_str(), Matching::IgnoreCase) {
        Err(Miss::None { .. }) => None,
        found => Some(found.map_err(|miss| miss_in(scope, &a.name, miss))?),
    };
    if let Some(taken) = taken {
        if !a.update_existing {
            return Err(support::usage(format!(
                "{scope} already has a label called {:?}; pass --update-existing to update it, \
                 or `{}` to change it",
                taken.name,
                scope_command(scope, "label edit").operand(&taken.name)
            )));
        }
        // Only what was given: `create bug -c b60205 --update-existing` recolours `bug` and
        // keeps its description.
        let patch = LabelPatch {
            color: a.color.as_ref().map(HexColor::to_string),
            description: a.description.clone(),
            exclusive: a.exclusive.then_some(true),
            ..LabelPatch::default()
        };
        if patch.is_empty() {
            return Err(support::usage(format!(
                "nothing to change on {:?}; with --update-existing, pass -c, -d/--description or \
                 --exclusive",
                taken.name
            )));
        }
        let label = shared::patch_label(cx, scope, taken, &patch).await?;
        return emit(cx, &label, "Updated", scope);
    }
    let spec = LabelSpec {
        name: a.name.clone(),
        color: LabelColor::Hex(match &a.color {
            Some(color) => color.clone(),
            None => default_color()?,
        }),
        description: a.description.clone(),
        exclusive: Some(a.exclusive),
        archived: None,
    };
    let label = sync::create(cx, scope, &spec).await?;
    emit(cx, &label, "Created", scope)
}

/// [`DEFAULT_COLOR`], typed.
fn default_color() -> Result<HexColor> {
    DEFAULT_COLOR.parse().map_err(|e| {
        support::usage(format!("the default colour {DEFAULT_COLOR} did not parse: {e}"))
    })
}

// ---------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, scope: &LabelScope, a: &EditArgs) -> Result<()> {
    let patch = LabelPatch {
        name: a.new_name.clone(),
        color: a.color.as_ref().map(HexColor::to_string),
        description: a.description.clone(),
        exclusive: a.exclusive,
        is_archived: a.archived,
    };
    if patch.is_empty() {
        return Err(support::usage(
            "nothing to change; pass --name, -c/--color, -d/--description, --exclusive or \
             --archived",
        ));
    }

    // The edit endpoint is by id, and the user typed a name, so the id is looked up. This is
    // also the check that the label exists: a PATCH against a guessed id would hit a *different*
    // label.
    let all = resolve::labels(&cx.api, scope).await?;
    let existing = named(scope, &all, &a.name)?;
    // A rename onto another label's name makes two labels no lookup can tell apart.
    if let Some(new) = &a.new_name
        && let Some(other) =
            all.iter().find(|l| l.id != existing.id && resolve::same_name_ci(&l.name, new))
    {
        return Err(support::usage(format!(
            "{scope} already has a label called {:?}; pick another name, or delete that one \
             first",
            other.name
        )));
    }
    let label = shared::patch_label(cx, scope, existing, &patch).await?;
    emit(cx, &label, "Updated", scope)
}

// -------------------------------------------------------------------------------- delete

async fn delete(cx: &mut Cx, scope: &LabelScope, a: &DeleteArgs) -> Result<()> {
    // Read once, so every name is checked against the same listing.
    let all = resolve::labels(&cx.api, scope).await?;
    let plan = Plan::resolve(
        &a.names,
        async |name: &String| named(scope, &all, name).cloned(),
        |label| label.id,
    )
    .await?;
    plan.confirm(a.yes, |existing| {
        format!(
            "Delete label {:?} from {scope} (it is removed from every issue using it)",
            existing.name
        )
    })?;
    plan.run(async |existing| {
        match scope {
            LabelScope::Repo(slug) => {
                cx.api.issue().delete_label(&slug.owner, &slug.name, existing.id.get()).await?
            }
            LabelScope::Org(org) => cx.api.org().delete_label(org, existing.id.get()).await?,
        }
        cx.emit.one_text(&existing, |_| format!("Deleted label {:?} from {scope}\n", existing.name))
    })
    .await
}

// --------------------------------------------------------------------- clone and import

/// The repository `clone` copies from: a bare name is one of the owner whose labels are being
/// filled, the repository's or `--org`'s, as `OWNER/NAME` in the help says.
async fn source_of(
    cx: &Cx,
    host: crate::runtime::RepoHost<'_>,
    scope: &LabelScope,
    a: &CloneArgs,
) -> Result<RepoSlug> {
    a.source.complete(host, &cx.api, DefaultOwner::Owner(scope.owner())).await
}

async fn clone_from(
    cx: &mut Cx,
    scope: &LabelScope,
    source: &RepoSlug,
    a: &CloneArgs,
) -> Result<()> {
    let from = resolve::labels(&cx.api, &LabelScope::Repo(source.clone())).await?;
    if from.is_empty() {
        support::note(&cx.term, &format!("{source} has no labels to copy"));
        // Nothing copied: `[]` under machine output, and nothing for a human.
        let none: [&Label; 0] = [];
        return cx.emit.one_text(&none, |_| String::new());
    }
    // Colours are copied as the source holds them: Forgejo accepted them there, and refusing one
    // would fail the whole copy over data that is not this command's to police.
    let wanted: Vec<LabelSpec> = from.iter().map(LabelSpec::from).collect();
    let on_existing = on_existing(a.update_existing, Fields::Copied);
    let retry = || {
        let retry = scope_command(scope, "label clone").operand(&source.to_string());
        if a.update_existing { retry.flag("--update-existing") } else { retry }
    };
    let report = sync::sync(cx, scope, &wanted, on_existing, Twins::One, "copy", retry).await?;
    finish(cx, report, |n| format!("Copied {n} label{} from {source} to {scope}", plural(n)))
}

async fn import(cx: &mut Cx, scope: &LabelScope, read: &ReadFile, a: &ImportArgs) -> Result<()> {
    let on_existing = on_existing(a.update_existing, Fields::Set);
    let retry = || {
        let file = match &a.file {
            // Stdin has been read, so what came from it is kept for the command to read again.
            FileArg::Stdin => keep(&read.text).unwrap_or_else(|| "-".to_owned()),
            FileArg::Path(path) => path.display().to_string(),
        };
        let retry = scope_command(scope, "label import").operand(&file);
        if a.update_existing { retry.flag("--update-existing") } else { retry }
    };
    let specs = read.labels.specs();
    let report = sync::sync(cx, scope, specs, on_existing, Twins::Both, "import", retry).await?;
    finish(cx, report, |n| format!("Imported {n} label{} into {scope}", plural(n)))
}

/// `text` in a new private file: its path, or `None` when it cannot be written.
fn keep(text: &str) -> Option<String> {
    let target = support::fs::Target::Fresh { prefix: "fjo-labels", ext: "txt" };
    let path = support::fs::write_private(target, text.as_bytes()).ok()?;
    Some(path.display().to_string())
}

/// What a sync did: the labels it wrote (or found as wanted already) under machine output; for a
/// human, `headline` with how many, and what it left alone.
///
/// A dry run ends with the writes it withheld, which are its answer. What was left alone is
/// still said, on stderr, because a dry run is how someone finds that out before the real run.
fn finish(cx: &mut Cx, report: SyncReport, headline: impl Fn(usize) -> String) -> Result<()> {
    let left = left_alone(&report.skipped);
    if let Some(withheld) = report.withheld {
        if !left.is_empty() {
            support::warn(left.trim_end());
        }
        return Err(withheld);
    }
    let touched: Vec<&Label> = report.created.iter().chain(&report.updated).collect();
    cx.emit.one_text(&touched, |_| format!("{}\n{left}", headline(touched.len())))
}

/// `fjo <words>` acting on `scope` again, wherever it is pasted: with `-R` for a repository's
/// labels, and `--org` for an organization's.
fn scope_command(scope: &LabelScope, words: &str) -> Command {
    let cmd = support::command(words);
    match scope {
        LabelScope::Repo(slug) => cmd.with_repo(slug),
        LabelScope::Org(org) => cmd.flag_value("--org", org),
    }
}

/// The one label of `all` (`scope`'s) called exactly `name`, for a command that renames or deletes
/// it: Forgejo keeps `bug` and `Bug` apart, so a `delete` typed twice would otherwise take the
/// other. Several of one name get the shared by-id advice: `fjo label edit` and `delete` take a
/// name, so they cannot be how two labels of the very same name are told apart.
fn named<'a>(scope: &LabelScope, all: &'a [Label], name: &str) -> Result<&'a Label> {
    resolve::pick(all, name, |l| l.name.as_str(), Matching::Exact)
        .map_err(|miss| miss_in(scope, name, miss))
}

fn miss_in(scope: &LabelScope, name: &str, miss: Miss<'_, Label>) -> forgejo_core::Error {
    miss.into_error(resolve::LABEL, name, scope, &scope.collection(), |l| l.id.to_string())
}

/// The line naming the labels a sync left alone, and why. Empty when there are none.
fn left_alone(skipped: &[String]) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    // Three parts, not one pronoun: "they already exist" wants the subject form and
    // "update them" the object form, so one substitution cannot serve both.
    let (subject, verb, object) =
        if skipped.len() == 1 { ("it", "exists", "it") } else { ("they", "exist", "them") };
    format!(
        "Left {} alone because {subject} already {verb} (pass --update-existing to update \
         {object})\n",
        skipped.join(", ")
    )
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

// -------------------------------------------------------------------------------- export

async fn export(cx: &mut Cx, scope: &LabelScope) -> Result<()> {
    let labels = resolve::labels(&cx.api, scope).await?;
    if cx.emit.machine() {
        return cx.emit.json(&labels);
    }
    if labels.is_empty() {
        support::note(&cx.term, &format!("{scope} has no labels"));
    }
    // Every field named, since a bare `--json` lists the fields rather than the labels.
    let fields: Vec<&str> = forgejo_client::fields::FIELDS_LABEL.iter().map(|f| f.name).collect();
    let whole = scope_command(scope, "label export").flag_value("--json", &fields.join(","));
    let text = LabelFile::render(&labels, &whole.to_string())?;
    if let Some(note) = file::shared_names(&labels) {
        support::warn(&note);
    }
    cx.emit.text(&text)
}

// ------------------------------------------------------------------------------- helpers

/// A colour the server sent, as `fjo` prints and re-sends it: `e11d21` becomes `#e11d21`.
///
/// Forgejo accepts both on the way in and answers with the bare form, so normalising on the way
/// out keeps `fjo label list` stable whichever way the label was created, and keeps the value
/// paste-able back into `-c`. A value that is not a colour at all is shown as the server sent
/// it rather than dropped.
fn shown(color: &str) -> String {
    color.parse::<HexColor>().map_or_else(|_| color.trim().to_owned(), |c| c.to_string())
}

fn emit(cx: &mut Cx, label: &Label, verb: &str, scope: &LabelScope) -> Result<()> {
    cx.emit.one_text(label, |_| {
        format!("{verb} label {:?} ({}) in {scope}\n", label.name, shown(&label.color))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn slug() -> RepoSlug {
        RepoSlug::new("perf3ct", "fjo")
    }

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts, term: Term) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = forgejo_client::Api::new(client);
        Cx::for_test(api, Some(slug()), term, globals, forgejo_client::fields::FIELDS_LABEL, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const LABELS: &str = r#"[
        {"id": 4, "name": "bug", "color": "e11d21", "description": "Something is broken"},
        {"id": 5, "name": "ci", "color": "1d76db", "description": ""}
    ]"#;

    fn label_routes() -> FakeTransport {
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_sequence(
                method!("GET"),
                "/api/v1/repos/perf3ct/fjo/labels",
                Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
            )
    }

    #[tokio::test]
    async fn list_renders_a_table_and_normalises_colours() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args =
            ListArgs { scope: ScopeArgs { org: None }, include_org: false, ..ListArgs::default() };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents — the reported one. Against a real Forgejo with 61 labels the banner
    /// said `Showing 30 labels`, which is the one thing a truncation banner must not do: claim a
    /// count without admitting the 31 it withheld. `resolve::labels` walks the whole collection, so
    /// the total is already in hand before `-L` is applied and costs no second request.
    #[tokio::test]
    async fn a_truncated_list_says_how_many_it_withheld() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { limit: Some(1), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args =
            ListArgs { scope: ScopeArgs { org: None }, include_org: false, ..ListArgs::default() };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();

        let out = text(&buf);
        assert!(
            out.starts_with("Showing 1 of 2 labels in perf3ct/fjo\n"),
            "the banner must name the total it did not print: {out}"
        );
    }

    /// ...and the complete list still does not invent an "of N", nor pluralise a single label.
    #[tokio::test]
    async fn a_complete_list_states_only_what_it_printed() {
        for (cap, expected) in [
            (2usize, "Showing 2 labels in perf3ct/fjo\n"),
            (30, "Showing 2 labels in perf3ct/fjo\n"),
        ] {
            let fake = Arc::new(label_routes());
            let buf = Buffer::default();
            let globals = GlobalOpts { limit: Some(cap), ..GlobalOpts::default() };
            let mut cx = cx(fake, &buf, &globals, Term::tty(80));
            let args = ListArgs {
                scope: ScopeArgs { org: None },
                include_org: false,
                ..ListArgs::default()
            };
            list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
            assert!(text(&buf).starts_with(expected), "-L {cap}: {}", text(&buf));
        }
    }

    /// Bug this prevents: `--include-org` reported as a failure when the repository's owner is a
    /// user. `/orgs/{user}/labels` 404s for one, and `--include-org` means "as well", not
    /// "instead" — so the two walks run concurrently under `join!` and the organization arm is
    /// allowed to fail. `try_join!` would abandon the repository's labels the moment the
    /// tolerated 404 arrived, turning a working command into a hard error.
    #[tokio::test]
    async fn include_org_survives_an_owner_that_is_not_an_organization() {
        let fake = Arc::new(label_routes().on(
            method!("GET"),
            "/api/v1/orgs/perf3ct/labels",
            Canned::json(404, r#"{"message":"user redirect does not exist"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(80));
        let args =
            ListArgs { scope: ScopeArgs { org: None }, include_org: true, ..ListArgs::default() };

        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();

        let out = text(&buf);
        assert!(out.starts_with("Showing 2 labels in perf3ct/fjo\n"), "{out}");
        assert!(out.contains("SCOPE"), "both scopes were asked for, so the column is shown: {out}");
        assert!(out.contains("repo"), "the repository's labels must survive the org 404: {out}");
        // Matched on path, not position: the two walks race, and an index would be flaky.
        assert!(
            fake.calls().iter().any(|c| c.path == "/api/v1/orgs/perf3ct/labels"),
            "the org scope was never walked: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: a 403 or 5xx on the organization's labels dropped like the expected
    /// 404, so the list exited 0 without them and read as an organization with no labels.
    #[tokio::test]
    async fn include_org_fails_on_anything_but_a_404() {
        let fake = Arc::new(label_routes().on(
            method!("GET"),
            "/api/v1/orgs/perf3ct/labels",
            Canned::json(403, r#"{"message":"token does not have the read:organization scope"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args =
            ListArgs { scope: ScopeArgs { org: None }, include_org: true, ..ListArgs::default() };
        let e = list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 4, "the token lacks the scope: {:?}", e.kind());
        assert_eq!(text(&buf), "", "no partial list");
    }

    /// Bug this prevents: `label create bug --org acme` advising `fjo label edit "bug"`, which
    /// edits the repository's `bug`, not the organization's; and a repository's advice without
    /// the repository, which acts on whichever one the shell it is pasted in is in.
    #[test]
    fn a_suggested_label_command_keeps_its_scope() {
        let hint =
            |scope: &LabelScope| scope_command(scope, "label edit").operand("bug").to_string();
        assert_eq!(hint(&LabelScope::Repo(slug())), "fjo label edit bug -R perf3ct/fjo");
        assert_eq!(hint(&LabelScope::Org("acme".to_owned())), "fjo label edit bug --org acme");
    }

    /// Two labels exactly `bug`: the labels a name answers to when `label edit` and `label
    /// delete` look it up.
    fn twin_bugs() -> Arc<FakeTransport> {
        Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Vec::from([
                        Canned::json(
                            200,
                            r#"[{"id":4,"name":"bug","color":"ee0701"},{"id":9,"name":"bug","color":"ee0701"}]"#,
                        ),
                        Canned::json(200, "[]"),
                    ]),
                ),
        )
    }

    /// Bug this prevents: `label edit bug` and `label delete bug`, with two labels exactly
    /// `bug`, advising a rename or delete that `fjo label` could not do either (it takes a name);
    /// the advice is the `fjo api` commands that act by id.
    #[tokio::test]
    async fn edit_and_delete_of_a_shared_name_point_at_the_by_id_commands() {
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(twin_bugs(), &buf, &globals, Term::piped());
        let scope = LabelScope::Repo(slug());
        let args = EditArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs { org: None },
            new_name: Some("bug-old".to_owned()),
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        };
        let e = edit(&mut cx, &scope, &args).await.unwrap_err().to_string();
        assert!(e.contains("(ids 4, 9)"), "{e}");
        assert!(
            e.contains("fjo api -X PATCH repos/perf3ct/fjo/labels/4 -f name='NEW NAME'"),
            "{e}"
        );

        let mut cx = cx_again(&buf, &globals);
        let args = DeleteArgs {
            names: vec!["bug".to_owned()],
            scope: ScopeArgs { org: None },
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &scope, &args).await.unwrap_err().to_string();
        assert!(e.contains("fjo api -X DELETE repos/perf3ct/fjo/labels/4"), "{e}");
    }

    /// Bug this prevents: a label no file row can hold advising `fjo label export --json`,
    /// which lists the fields rather than the labels. The advice names every field, so the
    /// pasted command exports the labels whole; and its words are each a field `--json` takes.
    #[tokio::test]
    async fn a_label_no_row_can_hold_points_at_a_whole_json_export() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id":4,"name":"a;b","color":"ee0701"}]"#),
                        Canned::json(200, "[]"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let e = export(&mut cx, &LabelScope::Repo(slug())).await.unwrap_err().to_string();
        assert!(e.contains("`fjo label export -R perf3ct/fjo --json "), "{e}");
        let fields = e.split("--json ").nth(1).unwrap().split('`').next().unwrap();
        for wanted in ["name", "color", "description", "exclusive", "is_archived"] {
            assert!(fields.split(',').any(|f| f == wanted), "{wanted}: {fields}");
        }
    }

    fn cx_again(buf: &Buffer, globals: &GlobalOpts) -> Cx {
        cx(twin_bugs(), buf, globals, Term::piped())
    }

    #[tokio::test]
    async fn list_json_is_the_api_field_names() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("name,color".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args =
            ListArgs { scope: ScopeArgs { org: None }, include_org: false, ..ListArgs::default() };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        insta::assert_snapshot!("list_json", text(&buf));
    }

    /// Bug this prevents: an org-scoped subcommand addressing the repository route. The two
    /// have different ids, so `fjo label edit --org acme bug -c fff` against
    /// `/repos/...` either 404s or edits an unrelated repository label with the same id.
    #[tokio::test]
    async fn org_scope_uses_the_org_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/orgs/acme/labels",
                    Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/orgs/acme/labels/4",
                    Canned::json(200, r#"{"id":4,"name":"defect","color":"e11d21"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs { org: Some("acme".to_owned()) },
            new_name: Some("defect".to_owned()),
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        };
        edit(&mut cx, &LabelScope::Org("acme".to_owned()), &args).await.unwrap();

        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/orgs/acme/labels/4");
        assert_eq!(patch.len(), 1);
        // Only the name, and that it is still not archived: a full `EditLabelOption` would also send `color:""`, which Forgejo
        // rejects, and `exclusive:false`, which would un-exclusive the label.
        assert_eq!(patch[0].body_str(), r#"{"name":"defect","is_archived":false}"#);
        assert!(
            fake.calls().iter().all(|c| !c.path.contains("/repos/")),
            "an --org command must not touch the repository route: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: an archived label taken out of the archive by an edit of its colour, or by
    /// `clone --overwrite`: Forgejo reads a patch that does not say as one that says no.
    #[test]
    fn an_archived_label_stays_archived_through_an_edit() {
        use crate::cmd::support::testing;
        let old = r#"[{"id":4,"name":"old","color":"aaaaaa","is_archived":true}]"#;
        let live = r#"[{"id":7,"name":"old","color":"ff0000","is_archived":false}]"#;
        for (argv, archived) in [
            (&["label", "edit", "old", "-c", "f00"][..], true),
            (&["label", "edit", "old", "--archived", "false"], false),
            (&["label", "clone", "them/src", "--overwrite"], true),
        ] {
            let path = "/api/v1/repos/o/r/labels";
            let mut fake = testing::on(testing::transport(), "GET", path, testing::one_page(old));
            fake =
                testing::on(fake, "GET", "/api/v1/repos/them/src/labels", testing::one_page(live));
            let one = format!("{path}/4");
            fake = testing::on(fake, "PATCH", &one, Canned::json(200, r#"{"id":4,"name":"old"}"#));
            let fake = Arc::new(fake);
            testing::run_argv(argv, fake.clone(), testing::checkout).expect("the edit");
            let sent = testing::calls(&fake, "PATCH", &one)[0].body_str();
            assert!(sent.contains(&format!("\"is_archived\":{archived}")), "{argv:?}: {sent}");
        }
    }

    /// Bug this prevents: `fjo label clone templates` inside `acme/web` copying from the
    /// signed-in user's `templates`, where the help's `OWNER/NAME` and every other bare name in
    /// the group mean the target's owner. A bare name is a repository of the owner whose labels
    /// are being filled: the repository's, or `--org`'s. It costs no request.
    #[tokio::test]
    async fn a_bare_source_is_a_repository_of_the_targets_owner() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let host = forgejo_core::config::Instance::alone("git.example.org").unwrap();
        let args = |source: &str| CloneArgs {
            source: source.parse().unwrap(),
            scope: ScopeArgs { org: None },
            update_existing: false,
        };
        let acme_web = LabelScope::Repo(RepoSlug::new("acme", "web"));
        let got =
            source_of(&cx, crate::runtime::RepoHost::certain(&host), &acme_web, &args("templates"))
                .await
                .unwrap();
        assert_eq!(got, RepoSlug::new("acme", "templates"));
        let org = LabelScope::Org("guild".into());
        let got =
            source_of(&cx, crate::runtime::RepoHost::certain(&host), &org, &args("templates"))
                .await
                .unwrap();
        assert_eq!(got, RepoSlug::new("guild", "templates"));
        let got = source_of(
            &cx,
            crate::runtime::RepoHost::certain(&host),
            &acme_web,
            &args("forgejo/forgejo"),
        )
        .await
        .unwrap();
        assert_eq!(got, RepoSlug::new("forgejo", "forgejo"));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// Bug this prevents: `clone` overwriting labels that already exist in the target. A
    /// colour and description that somebody chose deliberately would be replaced by whichever
    /// repository they happened to copy from.
    #[tokio::test]
    async fn clone_skips_existing_labels_unless_told_otherwise() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/forgejo/forgejo/labels",
                    Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id":9,"name":"bug","color":"000000"}]"#),
                        Canned::json(200, "[]"),
                    ]),
                )
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Canned::json(201, r#"{"id":10,"name":"ci","color":"1d76db"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CloneArgs {
            source: "forgejo/forgejo".parse().unwrap(),
            scope: ScopeArgs { org: None },
            update_existing: false,
        };
        let source = RepoSlug::new("forgejo", "forgejo");
        clone_from(&mut cx, &LabelScope::Repo(slug()), &source, &args).await.unwrap();

        let posts = fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/fjo/labels");
        assert_eq!(posts.len(), 1, "only the label that did not already exist");
        assert!(posts[0].body_str().contains(r#""name":"ci""#), "{}", posts[0].body_str());
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PATCH"),
            "nothing is overwritten without --update-existing"
        );
        insta::assert_snapshot!("clone_human", text(&buf));
    }

    fn label(id: i64, name: &str, description: &str) -> Label {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "color": "e11d21", "description": description
        }))
        .unwrap()
    }

    fn rows(labels: &[Label]) -> Vec<(String, Label)> {
        labels.iter().map(|l| ("repo".to_owned(), l.clone())).collect()
    }

    fn names(rows: &[(String, Label)]) -> Vec<&str> {
        rows.iter().map(|(_, l)| l.name.as_str()).collect()
    }

    #[test]
    fn search_matches_name_or_description_ignoring_case() {
        let all = [label(1, "Bug", ""), label(2, "docs", "a BUGFIX note"), label(3, "ci", "")];
        let hits: Vec<&str> =
            all.iter().filter(|l| matches(l, "bug")).map(|l| l.name.as_str()).collect();
        assert_eq!(hits, ["Bug", "docs"]);
    }

    #[test]
    fn sort_name_desc_then_created() {
        let mut r = rows(&[label(2, "beta", ""), label(1, "Alpha", ""), label(3, "gamma", "")]);
        sort_labels(&mut r, LabelSort::Name, SortOrder::Desc);
        assert_eq!(names(&r), ["gamma", "beta", "Alpha"]);
        sort_labels(&mut r, LabelSort::Created, SortOrder::Asc);
        assert_eq!(names(&r), ["Alpha", "beta", "gamma"]);
    }

    /// `-S` and `--sort` happen before `-L`: the window cuts the sorted, filtered list.
    #[tokio::test]
    async fn sort_name_desc_then_limit() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals =
            GlobalOpts { json: Some("name".to_owned()), limit: Some(1), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ListArgs {
            sort: Some(LabelSort::Name),
            order: Some(SortOrder::Desc),
            ..ListArgs::default()
        };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        assert_eq!(text(&buf), "[{\"name\":\"ci\"}]\n");
    }

    /// Bug this prevents: deleting the labels before a typo and then stopping.
    #[tokio::test]
    async fn delete_checks_every_name_before_deleting_any() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DeleteArgs {
            names: Vec::from(["bug".to_owned(), "nope".to_owned()]),
            scope: ScopeArgs::default(),
            yes: YesArg { yes: true },
        };
        let e = delete(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err();
        // The one failure's own code: an unknown name is a usage error.
        assert_eq!(e.exit_code(), 2);
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"), "nothing was deleted");
    }

    #[tokio::test]
    async fn web_with_org_opens_the_org_label_settings() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = ListArgs { web: true, ..ListArgs::default() };
        // Piped, so the address is printed rather than opened.
        list(&mut cx, &globals, &LabelScope::Org("acme".to_owned()), &args).await.unwrap();
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        assert_eq!(fake.call_count(), 0, "--web reads nothing");
    }

    /// Bug this prevents: `label create` making a second label of a name the scope has, which
    /// Forgejo allows and `-l bug` can then never tell apart.
    #[tokio::test]
    async fn create_refuses_a_taken_name_unless_updating() {
        let fake = Arc::new(label_routes().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/labels/4",
            Canned::json(200, r#"{"id":4,"name":"bug","color":"b60205"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let mut args = CreateArgs {
            name: "BUG".to_owned(),
            scope: ScopeArgs::default(),
            color: Some("b60205".parse().unwrap()),
            description: None,
            exclusive: false,
            update_existing: false,
        };
        let e = create(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err();
        assert!(e.to_string().contains("--update-existing"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"));

        args.update_existing = true;
        let fake = Arc::new(label_routes().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/labels/4",
            Canned::json(200, r#"{"id":4,"name":"bug","color":"b60205"}"#),
        ));
        let mut cx = super::tests::cx(fake, &buf, &globals, Term::piped());
        create(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap();
        assert_eq!(text(&buf), "Updated label \"bug\" (#b60205) in perf3ct/fjo\n");
    }

    /// Bug this prevents: one source label with a colour that is not hex (an old instance's
    /// data) failing the whole copy. It is copied as the source holds it.
    #[tokio::test]
    async fn clone_copies_a_colour_that_is_not_hex_as_it_is() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/forgejo/forgejo/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id":1,"name":"odd","color":"red"}]"#),
                        Canned::json(200, "[]"),
                    ]),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/fjo/labels", Canned::json(200, "[]"))
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Canned::json(201, r#"{"id":10,"name":"odd","color":"red"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CloneArgs {
            source: "forgejo/forgejo".parse().unwrap(),
            scope: ScopeArgs { org: None },
            update_existing: false,
        };
        let source = RepoSlug::new("forgejo", "forgejo");
        clone_from(&mut cx, &LabelScope::Repo(slug()), &source, &args).await.unwrap();
        let posts = fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/fjo/labels");
        assert!(posts[0].body_str().contains(r#""color":"red""#), "{}", posts[0].body_str());
    }

    /// `--update-existing` with nothing to update is the usage error every edit gives, after
    /// the read that found the label and before any write.
    #[tokio::test]
    async fn update_existing_with_nothing_to_change_is_a_usage_error() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CreateArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs::default(),
            color: None,
            description: None,
            exclusive: false,
            update_existing: true,
        };
        let e = create(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("nothing to change"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"));
    }

    /// Bug this prevents: `--order desc` reversing the server's order of labels that compare
    /// equal, so the same list sorted twice could disagree with itself.
    #[test]
    fn a_descending_sort_keeps_ties_in_server_order() {
        let mut r = rows(&[label(1, "a", "x"), label(2, "B", "y"), label(3, "b", "z")]);
        sort_labels(&mut r, LabelSort::Name, SortOrder::Desc);
        let descriptions: Vec<&str> = r.iter().map(|(_, l)| l.description.as_str()).collect();
        assert_eq!(descriptions, ["y", "z", "x"]);
    }

    fn edit_args(name: &str, new_name: &str) -> EditArgs {
        EditArgs {
            name: name.to_owned(),
            scope: ScopeArgs::default(),
            new_name: Some(new_name.to_owned()),
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        }
    }

    /// Bug this prevents: `label edit ci --name BUG` making two labels no lookup can tell
    /// apart.
    #[tokio::test]
    async fn a_rename_onto_another_labels_name_is_refused() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let e =
            edit(&mut cx, &LabelScope::Repo(slug()), &edit_args("ci", "BUG")).await.unwrap_err();
        assert!(e.to_string().contains("already has a label called \"bug\""), "{e}");
        assert!(fake.calls().iter().all(|c| c.method.as_str() == "GET"));
    }

    /// The create check folds case as lookups do, beyond ASCII: `ärger` is taken by `Ärger`.
    #[tokio::test]
    async fn create_folds_case_beyond_ascii() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id":4,"name":"Ärger","color":"e11d21"}]"#),
                        Canned::json(200, "[]"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CreateArgs {
            name: "ärger".to_owned(),
            scope: ScopeArgs::default(),
            color: None,
            description: None,
            exclusive: false,
            update_existing: false,
        };
        let e = create(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err();
        assert!(e.to_string().contains("already has a label called \"Ärger\""), "{e}");
    }

    #[test]
    fn overwrite_still_works_as_an_alias() {
        use clap::Parser;
        #[derive(Parser)]
        struct Root {
            #[command(subcommand)]
            command: Cmd,
        }
        let root = Root::try_parse_from(["label", "clone", "a/b", "--overwrite"]).unwrap();
        assert!(matches!(root.command, Cmd::Clone(a) if a.update_existing));
    }

    /// Bug this prevents: an import that writes the first rows of a file and then stops on a
    /// typo. The file is parsed whole before the runtime exists.
    #[test]
    fn nothing_is_written_when_the_file_has_a_bad_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("labels.txt");
        std::fs::write(&path, "#e11d21 bug\n#zzzzzz broken\n").unwrap();
        let fake = Arc::new(FakeTransport::new());
        let argv = ["label", "import", path.to_str().unwrap()];
        let (result, _) = crate::cmd::support::testing::run_captured(
            &argv,
            fake.clone(),
            crate::cmd::support::testing::checkout,
        );
        let e = result.unwrap_err();
        assert!(e.to_string().starts_with("line 2: "), "{e}");
        assert_eq!(fake.call_count(), 0);
    }

    #[test]
    fn server_colours_are_shown_with_a_hash_and_in_lowercase() {
        assert_eq!(shown("E11D21"), "#e11d21");
        assert_eq!(shown("#e11d21"), "#e11d21");
        assert_eq!(shown("fff"), "#ffffff");
        assert_eq!(shown(""), "");
    }

    /// A named colour is the mistake people actually make: it is refused while parsing the
    /// command line, exit 2, with a message naming the format rather than the server's
    /// "color is not valid".
    #[test]
    fn a_colour_flag_that_is_not_hex_is_a_usage_error_naming_the_format() {
        use clap::Parser;
        for argv in [
            ["fjo", "label", "create", "bug", "-c", "red"],
            ["fjo", "label", "edit", "bug", "-c", "red"],
        ] {
            let Err(e) = crate::cli::Cli::try_parse_from(argv) else {
                panic!("red is not hex");
            };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("RRGGBB"), "{e}");
        }
        assert!(
            crate::cli::Cli::try_parse_from(["fjo", "label", "create", "bug", "-c", "#FFF"])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs { org: None },
            new_name: None,
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        };
        assert_eq!(
            edit(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err().exit_code(),
            2
        );
        assert_eq!(fake.call_count(), 0);
    }

    #[tokio::test]
    async fn a_missing_label_names_the_ones_that_exist() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake, &buf, &globals, Term::piped());
        let e = resolve::label(&cx.api, &LabelScope::Repo(slug()), "nope").await.unwrap_err();
        assert!(e.to_string().contains("bug, ci"), "{e}");
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const LABELS: &str = r##"[
      {"id":4,"name":"bug","color":"e11d21","description":"Something is broken","exclusive":false},
      {"id":5,"name":"docs","color":"#0075ca","description":"","exclusive":false}
    ]"##;
    const ORG_LABELS: &str = r#"[{"id":9,"name":"triage","color":"fbca04","description":"Needs a look","exclusive":false}]"#;
    const BUG: &str = r#"{"id":4,"name":"bug","color":"e11d21","description":"Something is broken","exclusive":false}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/labels", t::one_page(LABELS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/labels", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", t::one_page(ORG_LABELS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/labels", t::one_page(ORG_LABELS));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/labels", Canned::json(201, BUG));
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/labels", Canned::json(201, BUG));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/labels/4", Canned::json(200, BUG));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/labels/5", Canned::json(200, BUG));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/labels/4", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/labels/5", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/other/src/labels",
            t::one_page(
                r#"[{"id":1,"name":"bug","color":"ff0000","description":"x","exclusive":false},
                    {"id":2,"name":"feature","color":"00ff00","description":"y","exclusive":false},
                    {"id":3,"name":"docs","color":"0000ff","description":"z","exclusive":false}]"#,
            ),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/other/none/labels", t::one_page("[]"));

        let dir = tempfile::tempdir().expect("a temporary directory");
        let file = dir.path().join("labels.txt");
        std::fs::write(&file, "#e11d21 bug ;Something is broken\n#00ff00 feature\n")
            .expect("a label file");
        let file = file.display().to_string();
        let runs: [&[&str]; 39] = [
            &["label", "list"],
            &["label", "list", "--json", "name,color"],
            &["label", "list", "--jq", ".[].name"],
            &["label", "list", "--json"],
            &["label", "list", "-R", "o/empty"],
            &["label", "list", "-R", "o/empty", "--json", "name"],
            &["label", "list", "--include-org"],
            &["label", "list", "--include-org", "--json", "name"],
            &["label", "list", "--org", "acme"],
            &["label", "list", "--org", "acme", "--jq", ".[].name"],
            &["label", "create", "triage", "-c", "e11d21"],
            &["label", "create", "triage", "--json", "id,name"],
            &["label", "create", "triage", "--jq", ".color"],
            &["label", "create", "bug", "--org", "acme"],
            &["label", "edit", "bug", "-d", "Something is broken"],
            &["label", "edit", "bug", "-d", "Something is broken", "--json", "description"],
            &["label", "edit", "bug", "-d", "Something is broken", "--jq", ".id"],
            &["label", "delete", "bug", "--yes"],
            &["label", "delete", "bug", "--yes", "--json", "name"],
            &["label", "delete", "bug", "--yes", "--jq", ".id"],
            &["label", "delete", "bug", "--json"],
            &["label", "clone", "other/src"],
            &["label", "clone", "other/src", "--json", "name"],
            &["label", "clone", "other/src", "--jq", ".[].name"],
            &["label", "clone", "other/src", "--json"],
            &["label", "clone", "other/none"],
            &["label", "clone", "other/none", "--json", "name"],
            &["label", "clone", "other/src", "--overwrite"],
            &["label", "clone", "other/src", "--overwrite", "--json", "name"],
            &["label", "list", "-L", "1"],
            &["label", "list", "-S", "BROKEN"],
            &["label", "list", "--sort", "name", "--order", "desc", "--json", "name"],
            &["label", "list", "-S", "nothing-matches"],
            &["label", "export"],
            &["label", "export", "--json", "name,color"],
            &["label", "import", &file],
            &["label", "import", &file, "--update-existing", "--json", "name"],
            &["label", "delete", "bug", "docs", "--yes"],
            &["label", "delete", "bug", "docs", "--yes", "--json", "name"],
        ];
        let report = t::output_report(&runs, &Arc::new(fake), t::checkout);
        insta::assert_snapshot!(report.replace(&file, "[labels.txt]"));
    }
}
