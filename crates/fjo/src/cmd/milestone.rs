//! `fjo milestone` — milestones.
//!
//! What this adds over `fjo raw issue edit-milestone`: **every subcommand takes a title, not an
//! id.** Forgejo's milestone routes are all `/milestones/{id}`, and nobody knows that a
//! milestone called `1.0` is id 7. `list --state all` is searched, so closing a milestone does
//! not make it unreachable, and an *ambiguous* title is refused rather than guessed —
//! Forgejo happily allows two milestones called `1.0`, which real testing turned up. See
//! `crate::cmd::support::resolve::milestone`.
//!
//! `issues` is the other reason this group exists: it is `issue list -m <title>` with the
//! milestone's own progress counters in the banner, which is the question people actually ask
//! ("what is left in 1.0?").

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{IssueIndex, MilestoneId};
use forgejo_model::{
    CreateMilestoneOption, CreateMilestoneOptionState, Issue, Milestone, StateType,
};
use futures::TryStreamExt;

use crate::args::{Deadline, IssueKind, OpenClosed, StateFilter, YesArg};
use crate::cmd::issue::shared::{self, Cx, IssuePatch, MilestonePatch};
use crate::cmd::issue::{list as issue_list, meta};
use crate::cmd::support;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::interact::{self, Holds};
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::Matching;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::value_file::{self, FileArg, Shape};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage milestones and list their issues.

Select milestones by title, not ID. Both open and closed milestones are searched.

  fjo milestone list -s all
  fjo milestone create 1.0 -d 2026-12-31 --description 'first stable release'
  fjo milestone create 0.9 -s closed -F notes.md --update-existing
  fjo milestone view 1.0
  fjo milestone issues 1.0 --kind all
  fjo milestone issue add 1.0 12 13 14
  fjo milestone close 1.0";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List milestones
    List(ListArgs),
    /// Create a milestone
    Create(CreateArgs),
    /// Change a milestone's title, description or deadline
    Edit(EditArgs),
    /// Close a milestone
    Close(TitleArgs),
    /// Reopen a closed milestone
    Reopen(TitleArgs),
    /// Delete a milestone
    Delete(DeleteArgs),
    /// List the issues or pull requests in a milestone
    Issues(IssuesArgs),
    /// Show one milestone: its state, due date and progress
    View(ViewArgs),
    /// Put issues or pull requests in a milestone, or take them out
    #[command(subcommand)]
    Issue(IssueCmd),
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Open the milestone in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, Subcommand)]
pub enum IssueCmd {
    /// Put issues or pull requests in a milestone, out of the one they are in
    Add(MembersArgs),
    /// Take issues or pull requests out of a milestone
    Remove(MembersArgs),
}

#[derive(Debug, ClapArgs)]
pub struct MembersArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Issue or pull request numbers: 42 or '#42'. All are checked before any is changed
    #[arg(
        value_name = "NUMBER",
        required = true,
        num_args = 1..,
        value_parser = crate::args::refusing::<IssueIndex>
    )]
    pub numbers: Vec<IssueIndex>,
}

/// A milestone, by title.
#[derive(Debug, ClapArgs)]
pub struct TitleArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which milestones to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,

    /// Due date: YYYY-MM-DD, or a full RFC 3339 timestamp
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<Deadline>,

    #[command(flatten)]
    pub description: DescriptionArgs,

    /// Whether it is open, which is the default, or already closed
    #[arg(short = 's', long, value_enum, value_name = "STATE")]
    pub state: Option<OpenClosed>,

    /// When a milestone with exactly this title exists, change it to what the other flags say
    /// instead of refusing
    #[arg(long)]
    pub update_existing: bool,
}

/// The description of a milestone, given in any of three ways.
#[derive(Debug, Default, ClapArgs)]
pub struct DescriptionArgs {
    /// What the milestone is for
    #[arg(long, value_name = "TEXT", conflicts_with = "description_file")]
    pub description: Option<String>,

    /// Read the description from a file; '-' reads stdin
    #[arg(short = 'F', long, value_name = "FILE")]
    pub description_file: Option<FileArg>,

    /// Write the description in the editor, starting from the one given or the one it has
    #[arg(short = 'e', long)]
    pub editor: bool,
}

impl DescriptionArgs {
    fn given(&self) -> bool {
        self.description.is_some() || self.description_file.is_some() || self.editor
    }

    /// The description to send for the milestone that is `there`, or for a new one.
    fn text(&self, cx: &Cx, there: Option<&Milestone>) -> Result<Option<String>> {
        let given = match &self.description_file {
            Some(file) => {
                Some(value_file::read_value("--description-file", file, Shape::Verbatim)?)
            }
            None => self.description.clone(),
        };
        if !self.editor {
            return Ok(given);
        }
        let there = there.map(|m| m.description.as_str());
        let seed = given.as_deref().or(there).unwrap_or_default();
        cx.interact.edit(seed, support::Ext::Markdown, Holds::Description).map(Some)
    }
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// New title
    #[arg(long = "title", value_name = "TITLE")]
    pub new_title: Option<String>,

    /// New due date: YYYY-MM-DD, or a full RFC 3339 timestamp
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<Deadline>,

    #[command(flatten)]
    pub description: DescriptionArgs,

    /// Set the state directly, instead of using close/reopen
    #[arg(short = 's', long, value_enum)]
    pub state: Option<StateFilter>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct IssuesArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Which issues to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,

    /// Issues, pull requests, or both: a milestone holds either
    #[arg(long, value_enum, default_value_t = IssueKind::Issues)]
    pub kind: IssueKind,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `issues` answers with issues; everything else with milestones. The table has to be right
    // before the first request, because bare `--json` is answered without one.
    let table = match &args.command {
        Cmd::Issues(_) | Cmd::Issue(_) => forgejo_client::fields::FIELDS_ISSUE,
        Cmd::List(_)
        | Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_)
        | Cmd::View(_) => forgejo_client::fields::FIELDS_MILESTONE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };

    support::with_runtime(globals, async |rt| {
        let cx = &mut Cx::in_repo(rt, globals, emit)?;
        match &args.command {
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::Create(a) => create(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Close(a) => set_state(cx, a, OpenClosed::Closed).await,
            Cmd::Reopen(a) => set_state(cx, a, OpenClosed::Open).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Issues(a) => issues(cx, globals, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Issue(IssueCmd::Add(a)) => members(cx, a, Change::Add).await,
            Cmd::Issue(IssueCmd::Remove(a)) => members(cx, a, Change::Remove).await,
        }
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    let query = forgejo_client::query::IssueGetMilestonesListQuery::default()
        .with_state(a.state.as_query());
    // Scoped so the borrow of `cx.api` ends before the table is written.
    let support::Fetched { items: milestones, total, window } = {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.issue();
        support::fetch(
            globals,
            support::Window::new(globals),
            ops.get_milestones_list(owner, name, &query),
            |p| ops.get_milestones_list_page(owner, name, &query, p),
        )
        .await?
    };

    if cx.emit.machine() {
        return cx.emit.json(&milestones);
    }
    let repo = cx.repo()?.clone();
    if milestones.is_empty() {
        let otherwise = format!("no {} milestones in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(milestones.len() as u64);
    let noun = format!("{} milestone{} in {repo}", a.state.as_query(), support::plural_s(n));
    cx.emit.one(&milestones, |table| {
        if milestones.is_empty() {
            return;
        }
        table.headers(["TITLE", "STATE", "OPEN", "CLOSED", "DUE", "UPDATED"]);
        for m in &milestones {
            table.row([
                m.title.clone(),
                m.state.to_string(),
                m.open_issues.to_string(),
                m.closed_issues.to_string(),
                support::render::due(m.due_on.as_ref(), Blank::EmDash),
                support::render::ago(m.updated_at.as_ref(), Blank::EmDash),
            ]);
        }
        table.banner(support::banner(milestones.len(), total, &noun));
    })
}

// -------------------------------------------------------------------------------- create

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    let title = usable(&a.title)?;
    // Forgejo takes a second milestone of one title, and every later look by that title is then
    // refused. Settled before the description is read or the editor opens.
    let slug = cx.repo()?.clone();
    let all = support::resolve::milestones(&cx.api, &slug).await?;
    let there = match all.iter().any(|m| m.title == title) {
        true => Some(support::resolve::milestone_among(&all, &slug, title, Matching::Exact)?),
        false => None,
    };
    let due_on = due_on_server(cx, a.deadline, &all).await?;
    let Some(there) = there else {
        warn_near(&all, &slug, title, None);
        let body = CreateMilestoneOption {
            title: Some(title.to_owned()),
            description: a.description.text(cx, None)?,
            due_on: due_on.map(Deadline::instant),
            state: a.state.map(|s| CreateMilestoneOptionState::from(s.as_str())),
        };
        let milestone = cx.api.issue().create_milestone(&slug.owner, &slug.name, &body).await?;
        interact::delivered();
        return emit(cx, &milestone, "Created");
    };
    if !a.update_existing {
        let edit = cx.command("milestone edit").operand(title);
        return Err(support::usage(format!(
            "{slug} already has a milestone titled {title:?} (id {}); --update-existing changes \
             it, and so does `{edit}`",
            there.id
        )));
    }
    // Only what differs from the milestone as it is.
    let patch = MilestonePatch {
        description: a.description.text(cx, Some(there))?.filter(|d| *d != there.description),
        state: a.state.filter(|s| there.state != StateType::from(s.as_str())),
        due_on: due_on
            .filter(|due| !there.due_on.is_some_and(|there| due.is(there)))
            .map(Deadline::instant),
        ..MilestonePatch::default()
    };
    if patch.is_empty() {
        interact::delivered();
        return emit_as(cx, there, &format!("Milestone {title:?} is already as asked"));
    }
    let milestone = shared::patch_milestone(cx, there.id, &patch).await?;
    interact::delivered();
    emit(cx, &milestone, "Updated")
}

/// Say that `title`, which `slug` is about to have, differs only in case from that of another than
/// the milestone `renamed`: Forgejo keeps the two apart, and so do `edit` and `delete`.
fn warn_near(all: &[Milestone], slug: &RepoSlug, title: &str, renamed: Option<MilestoneId>) {
    let others = all.iter().filter(|m| Some(m.id) != renamed);
    let others: Vec<&str> = others.map(|m| m.title.as_str()).collect();
    if let Some(near) = support::resolve::near(title, &others) {
        support::warn(&format!(
            "{slug} also has the milestone {near}, whose title differs from {title:?} only in case"
        ));
    }
}

/// `due` for the server that `all` its milestones, or else the repository, come from.
async fn due_on_server(
    cx: &Cx,
    due: Option<Deadline>,
    all: &[Milestone],
) -> Result<Option<Deadline>> {
    let Some(due) = due else { return Ok(None) };
    let known = all.iter().find_map(|m| m.created_at);
    let offset = meta::offset_of(&cx.api, cx.repo()?, known).await;
    Ok(Some(due.on_server(offset)))
}

/// `title` as Forgejo stores it. It takes a blank one for a new milestone, and leaves one out of
/// an edit without an error.
fn usable(title: &str) -> Result<&str> {
    match title.trim() {
        "" => Err(support::usage("a milestone needs a title that is not blank")),
        title => Ok(title),
    }
}

// ---------------------------------------------------------------------- edit, close, reopen

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let state = a
        .state
        .map(OpenClosed::try_from)
        .transpose()
        .map_err(|_| support::usage("-s/--state on an edit takes open or closed, not all"))?;
    let title = a.new_title.as_deref().map(usable).transpose()?;
    let mut patch = MilestonePatch {
        title: title.map(str::to_owned),
        state,
        due_on: a.deadline.map(Deadline::instant),
        ..MilestonePatch::default()
    };
    if patch.is_empty() && !a.description.given() {
        return Err(support::usage(
            "nothing to change; pass --title, -d/--deadline, --description, \
             -F/--description-file, -e/--editor or -s/--state",
        ));
    }

    let slug = cx.repo()?.clone();
    let all = support::resolve::milestones(&cx.api, &slug).await?;
    let there = support::resolve::milestone_among(&all, &slug, &a.target.title, Matching::Exact)?;
    patch.due_on = due_on_server(cx, a.deadline, &all).await?.map(Deadline::instant);
    if let Some(title) = title
        && let Some(other) = all.iter().find(|m| m.title == title && m.id != there.id)
    {
        return Err(support::usage(format!(
            "{slug} already has a milestone titled {title:?} (id {}), and two of one title could \
             not be told apart",
            other.id
        )));
    }
    patch.description = a.description.text(cx, Some(there))?;
    if let Some(title) = title {
        warn_near(&all, &slug, title, Some(there.id));
    }
    let milestone = shared::patch_milestone(cx, there.id, &patch).await?;
    interact::delivered();
    emit(cx, &milestone, "Updated")
}

async fn set_state(cx: &mut Cx, a: &TitleArgs, state: OpenClosed) -> Result<()> {
    let plan = titled(cx, &a.title, Matching::IgnoreCase).await?;
    // A sparse patch: `EditMilestoneOption` would also send `description:""`, erasing it, and
    // `title:""`, which Forgejo rejects outright.
    let patch = MilestonePatch { state: Some(state), ..MilestonePatch::default() };
    let verb = match state {
        OpenClosed::Closed => "Closed",
        OpenClosed::Open => "Reopened",
    };
    plan.run(async |existing| {
        let milestone = shared::patch_milestone(cx, existing.id, &patch).await?;
        emit(cx, &milestone, verb)
    })
    .await
}

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = titled(cx, &a.target.title, Matching::Exact).await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |existing| {
        format!(
            "Delete milestone {:?} from {repo} ({} open, {} closed issue(s) lose it)",
            existing.title, existing.open_issues, existing.closed_issues
        )
    })?;
    plan.run(async |existing| {
        delete_one(&cx.api, cx.repo()?, &existing).await?;
        cx.emit.one_text(&existing, |_| format!("Deleted milestone {:?}\n", existing.title))
    })
    .await
}

/// Delete `milestone`, and look whether it is gone when the answer is lost: the request is not sent
/// again then, since that could delete another ([`RetryPolicy::for_route`]).
///
/// [`RetryPolicy::for_route`]: forgejo_core::http::retry::RetryPolicy::for_route
async fn delete_one(api: &Api, slug: &RepoSlug, milestone: &Milestone) -> Result<()> {
    let id = milestone.id;
    let command = |words: &str| support::command(words).with_repo(slug);
    match api.issue().delete_milestone(&slug.owner, &slug.name, id.get()).await {
        Err(e) if e.may_have_arrived() => match support::resolve::milestones(api, slug).await {
            Ok(all) if all.iter().all(|m| m.id != id) => Ok(()),
            Ok(_) => Err(e.with_arrival(format!(
                "the milestone is still there; `{}` deletes it",
                command("milestone delete").operand(&milestone.title).flag("--yes")
            ))),
            Err(_) => Err(e.with_arrival(format!(
                "the milestone may have been deleted all the same; `{}` lists those there are",
                command("milestone list").flag_value("--state", "all")
            ))),
        },
        answered => answered,
    }
}

/// Every milestone named, looked up by title before any is changed.
async fn titled(cx: &Cx, title: &str, rule: Matching) -> Result<Plan<Milestone>> {
    let slug = cx.repo()?;
    Plan::resolve(
        &[title],
        async |title: &&str| {
            let all = support::resolve::milestones(&cx.api, slug).await?;
            support::resolve::milestone_among(&all, slug, title, rule).cloned()
        },
        |milestone| milestone.id,
    )
    .await
}

// -------------------------------------------------------------------------------- issues

async fn issues(cx: &mut Cx, globals: &GlobalOpts, a: &IssuesArgs) -> Result<()> {
    // Resolved first, so a mistyped title is "no milestone titled …, it has: …" rather than an
    // empty list that looks like a finished milestone.
    let slug = cx.repo()?.clone();
    let all = support::resolve::milestones(&cx.api, &slug).await?;
    let milestone =
        support::resolve::milestone_among(&all, &slug, &a.target.title, Matching::IgnoreCase)?
            .clone();

    // Forgejo splits the value at its commas, looks each part up as a title and then as an id, and
    // drops what it does not find; with nothing left it lists the whole repository. A title with a
    // comma is asked for by its id, unless that is the title of another: then nothing names it to
    // the server, and all of the repository's are read.
    let id = milestone.id;
    let which = match milestone.title.contains(',') {
        false => Some(milestone.title.clone()),
        true => Some(id.to_string()).filter(|id| all.iter().all(|m| m.title != *id)),
    };
    let mut query =
        forgejo_client::query::IssueListIssuesQuery::default().with_state(a.state.as_query());
    if let Some(which) = &which {
        query = query.with_milestones(which);
    }
    // The route lists pull requests too.
    query.r#type = a.kind.as_query().map(str::to_owned);
    let window = support::Window::new(globals);
    let found = cx.api.issue().list_issues(cx.owner()?, cx.name()?, &query).try_filter(|issue| {
        std::future::ready(issue.milestone.as_ref().is_some_and(|m| m.id == id))
    });
    let found: Vec<Issue> = window.drain(found).await?;

    if found.is_empty() && !cx.emit.machine() {
        let (_, many) = a.kind.noun();
        let otherwise =
            format!("no {} {many} in milestone {:?}", a.state.as_query(), milestone.title);
        support::note(&cx.term, &window.empty_note(None, otherwise));
    }
    let term = *cx.emit.term();
    cx.emit.one(&found, |table| {
        if found.is_empty() {
            return;
        }
        issue_list::rows(table, &found, &term, a.kind);
        // The milestone's own counters, which is the number people are after: "2 of 5 done".
        table.banner(format!(
            "Milestone {:?}: {} open, {} closed, due {}",
            milestone.title,
            milestone.open_issues,
            milestone.closed_issues,
            support::render::due(milestone.due_on.as_ref(), Blank::EmDash)
        ));
    })
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    let m = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;
    let page = cx.web.clone().repo(cx.repo()?)?.segment("milestone")?.segment(&m.id.to_string())?;
    if a.web {
        return cx.interact.open(&page);
    }
    let blank = || Blank::EmDash.as_str().to_owned();
    // Of everything in it, how much is done.
    let all = m.open_issues + m.closed_issues;
    let progress = (m.closed_issues * 100).checked_div(all);
    let description = support::render::markdown(&cx.term, &m.description);
    let rows = [
        ("Title", m.title.clone()),
        ("State", m.state.to_string()),
        ("Due", support::render::due(m.due_on.as_ref(), Blank::EmDash)),
        ("Open", m.open_issues.to_string()),
        ("Closed", m.closed_issues.to_string()),
        ("Progress", progress.map_or_else(blank, |percent| format!("{percent}%"))),
        ("Description", if m.description.trim().is_empty() { blank() } else { description }),
        ("URL", page.to_string()),
    ];
    let rows = rows.map(|(label, value)| (label.to_owned(), value.trim_end().to_owned()));
    cx.emit.detail(support::to_value(&m)?, rows.into())
}

// ---------------------------------------------------------------------- issue add, remove

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Remove,
}

/// Put every number in the milestone, or take it out. A pull request is one of the issues here.
async fn members(cx: &mut Cx, a: &MembersArgs, change: Change) -> Result<()> {
    let slug = cx.repo()?.clone();
    let milestone = support::resolve::milestone(&cx.api, &slug, &a.target.title).await?;
    let get = async |n: &IssueIndex| shared::get_issue(cx, *n).await;
    let plan = Plan::resolve(&a.numbers, get, |issue| issue.number).await?;
    let within = |issue: &Issue| issue.milestone.as_ref().is_some_and(|m| m.id == milestone.id);
    let wanted = change == Change::Add;
    let view =
        |n: IssueIndex| support::command("issue view").with_repo(&slug).operand(&n.to_string());
    plan.run(async |issue| {
        let (now, changed) = if within(&issue) == wanted {
            (issue, false)
        } else {
            // 0 is Forgejo's "no milestone".
            let id = if wanted { milestone.id.get() } else { 0 };
            let patch = IssuePatch { milestone: Some(id), ..IssuePatch::default() };
            let now = shared::patch_issue(cx, issue.number, &patch).await?;
            let id = |issue: &Issue| issue.milestone.as_ref().map(|m| m.id);
            if within(&now) != wanted && id(&now) != id(&issue) {
                let title = now.milestone.as_ref().map(|m| m.title.as_str());
                return Err(meta::moved(now.number, title).look_with(view(now.number)));
            }
            if within(&now) != wanted {
                return Err(meta::not_made("milestone", &slug).look_with(view(now.number)));
            }
            (now, true)
        };
        cx.emit.one_text(&now, |_| {
            let (n, name, title) = (now.number, &now.title, &milestone.title);
            match (change, changed) {
                (Change::Add, true) => format!("Added #{n} ({name}) to milestone {title:?}\n"),
                (Change::Add, false) => {
                    format!("#{n} ({name}) is already in milestone {title:?}\n")
                }
                (Change::Remove, true) => {
                    format!("Removed #{n} ({name}) from milestone {title:?}\n")
                }
                (Change::Remove, false) => format!("#{n} ({name}) is not in milestone {title:?}\n"),
            }
        })
    })
    .await
}

// ------------------------------------------------------------------------------- helpers

fn emit(cx: &mut Cx, milestone: &Milestone, verb: &str) -> Result<()> {
    emit_as(cx, milestone, &format!("{verb} milestone {:?}", milestone.title))
}

/// `milestone`, said to be `said`, with its state and due date.
fn emit_as(cx: &mut Cx, milestone: &Milestone, said: &str) -> Result<()> {
    cx.emit.one_text(milestone, |_| {
        format!(
            "{said} ({}, due {})\n",
            milestone.state,
            support::render::due(milestone.due_on.as_ref(), Blank::EmDash)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoSlug;
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn cx(
        fake: Arc<FakeTransport>,
        buf: &Buffer,
        globals: &GlobalOpts,
        term: Term,
        table: &'static [forgejo_client::meta_types::FieldSpec],
    ) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = forgejo_client::Api::new(client);
        Cx::for_test(api, Some(RepoSlug::new("perf3ct", "fjo")), term, globals, table, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;

    fn with_milestones() -> FakeTransport {
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_sequence(
                method!("GET"),
                "/api/v1/repos/perf3ct/fjo/milestones",
                Vec::from([Canned::json(200, MILESTONES), Canned::json(200, "[]")]),
            )
    }

    /// The whole reason this group exists: **a title on the command line becomes an id in the
    /// path.** Bug this prevents: sending the title as `{id}` (a 404, or worse a match against a
    /// numeric title), or requiring users to know that `1.0` is milestone 7.
    #[tokio::test]
    async fn a_title_is_resolved_to_the_id_the_route_wants() {
        let fake = Arc::new(with_milestones().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/milestones/7",
            Canned::json(200, r#"{"id":7,"title":"1.0","state":"closed"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap();

        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/fjo/milestones/7");
        assert_eq!(patch.len(), 1, "the id came from the lookup, not from the title");
        // Only the state: `EditMilestoneOption` would also send `description:""`, erasing it.
        assert_eq!(patch[0].body_str(), r#"{"state":"closed"}"#);
        // And the lookup asked for every state, so closing a closed milestone still finds it.
        let lookup = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/fjo/milestones")
            .expect("the lookup");
        assert!(lookup.query.contains("state=all"), "{}", lookup.query);
        assert_eq!(text(&buf), "Closed milestone \"1.0\" (closed, due —)\n");
    }

    /// Bug this prevents: resolving an ambiguous title to whichever milestone the server
    /// listed first. Forgejo does not enforce unique titles — creating `1.0` twice succeeds —
    /// so "pick the first" would close, edit or delete the wrong milestone and report success.
    #[tokio::test]
    async fn two_milestones_with_one_title_are_refused_rather_than_guessed() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/milestones",
                    Vec::from([
                        Canned::json(
                            200,
                            r#"[{"id":7,"title":"1.0","state":"open"},
                                {"id":8,"title":"1.0","state":"open"}]"#,
                        ),
                        Canned::json(200, "[]"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        let e = set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ids 7, 8"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PATCH"),
            "nothing is changed while the title is ambiguous"
        );
    }

    #[tokio::test]
    async fn an_unknown_title_lists_the_titles_that_exist() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), forgejo_client::fields::FIELDS_MILESTONE);
        let e = set_state(&mut cx, &TitleArgs { title: "3.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        // Exit 2: the argument was wrong, and nothing reached the server — so this must not
        // render as "the server rejected the values in this request".
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("1.0, 2.0"), "{e}");
    }

    #[tokio::test]
    async fn list_renders_progress_counters() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::tty(90), forgejo_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    #[tokio::test]
    async fn list_json_uses_the_api_field_names() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts {
            json: Some("title,open_issues,closed_issues".to_owned()),
            ..GlobalOpts::default()
        };
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), forgejo_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_json", text(&buf));
    }

    /// `issues` must send the milestone *and* `type=issues`; without the latter it lists pull
    /// requests attached to the milestone as well.
    #[tokio::test]
    async fn milestone_issues_filters_by_title_and_excludes_pull_requests() {
        let fake = Arc::new(with_milestones().on_sequence(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/issues",
            Vec::from([
                Canned::json(
                    200,
                    r#"[{"id":1,"number":42,"title":"It broke","state":"open","milestone":{"id":7,"title":"1.0"}}]"#,
                ),
                Canned::json(200, "[]"),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::tty(90), forgejo_client::fields::FIELDS_ISSUE);
        let args = IssuesArgs {
            target: TitleArgs { title: "1.0".to_owned() },
            state: StateFilter::Open,
            kind: IssueKind::Issues,
        };
        issues(&mut cx, &globals, &args).await.unwrap();

        let call = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/fjo/issues")
            .expect("the issue list request");
        assert!(call.query.contains("milestones=1.0"), "{}", call.query);
        assert!(call.query.contains("type=issues"), "{}", call.query);
        insta::assert_snapshot!("issues_human", text(&buf));
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        let args = EditArgs {
            target: TitleArgs { title: "1.0".to_owned() },
            new_title: None,
            deadline: None,
            description: DescriptionArgs::default(),
            state: None,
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

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;
    const ONE: &str = r#"{"id": 7, "title": "1.0", "state": "closed", "open_issues": 2,
        "closed_issues": 3, "due_on": "2026-12-31T00:00:00Z"}"#;
    const ISSUES: &str = r#"[{"id": 942, "number": 42, "title": "It broke", "state": "open",
        "milestone": {"id": 7, "title": "1.0"},
        "labels": [{"id": 4, "name": "bug", "color": "e11d21"}]}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/milestones", t::one_page(MILESTONES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/milestones", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/milestones", Canned::json(201, ONE));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/milestones/7", Canned::json(200, ONE));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/milestones/7", t::empty());
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", |call| {
            match call.query_param("milestones") {
                Some("1.0") => t::one_page(ISSUES),
                _ => t::one_page("[]"),
            }
        });

        let issue = |n: i64, more: &str| {
            let body = format!(r#"{{"number":{n},"title":"t{n}","state":"open"{more}}}"#);
            Canned::json(200, body)
        };
        let within = r#","milestone":{"id":7,"title":"1.0"}"#;
        let fake = [(1, within, ""), (2, "", within), (3, r#","pull_request":{}"#, within)]
            .into_iter()
            .fold(fake, |fake, (n, before, after)| {
                let at = format!("/api/v1/repos/o/r/issues/{n}");
                t::on(t::on(fake, "GET", &at, issue(n, before)), "PATCH", &at, issue(n, after))
            });

        let runs: [&[&str]; 35] = [
            &["milestone", "list"],
            &["milestone", "list", "--json", "title,open_issues"],
            &["milestone", "list", "--jq", ".[].title"],
            &["milestone", "list", "--json"],
            &["milestone", "list", "-R", "o/empty"],
            &["milestone", "list", "-R", "o/empty", "--json", "title"],
            &["milestone", "create", "3.0"],
            &["milestone", "create", "3.0", "--json", "id,title"],
            &["milestone", "create", "3.0", "--jq", ".due_on"],
            &["milestone", "edit", "1.0", "--description", "x"],
            &["milestone", "edit", "1.0", "--description", "x", "--json", "state"],
            &["milestone", "close", "1.0"],
            &["milestone", "close", "1.0", "--json", "state"],
            &["milestone", "close", "1.0", "--jq", ".state"],
            &["milestone", "reopen", "1.0"],
            &["milestone", "reopen", "1.0", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes"],
            &["milestone", "delete", "1.0", "--yes", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes", "--jq", ".id"],
            &["milestone", "delete", "1.0", "--json"],
            &["milestone", "issues", "1.0"],
            &["milestone", "issues", "1.0", "--json", "number,title"],
            &["milestone", "issues", "1.0", "--jq", ".[].number"],
            &["milestone", "issues", "1.0", "--json"],
            &["milestone", "issues", "2.0"],
            &["milestone", "issues", "2.0", "--json", "number"],
            &["milestone", "create", "1.0", "-s", "closed", "--update-existing"],
            &["milestone", "issues", "1.0", "--kind", "all"],
            &["milestone", "view", "1.0"],
            &["milestone", "view", "1.0", "--json", "title,open_issues"],
            &["milestone", "view", "2.0"],
            &["milestone", "view", "2.0", "-w"],
            &["milestone", "issue", "add", "1.0", "1", "2", "3"],
            &["milestone", "issue", "add", "1.0", "1", "2", "--json", "number"],
            &["milestone", "issue", "remove", "1.0", "1", "2"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}

#[cfg(test)]
mod writes {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use forgejo_client::Api;
    use forgejo_core::error::Result;
    use forgejo_core::error::render::{Color, render};
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoSlug;
    use serde_json::json;

    use crate::cmd::support::testing as t;

    const STONES: &str = "/api/v1/repos/o/r/milestones";
    const ISSUES: &str = "/api/v1/repos/o/r/issues";

    /// `Beta` (7), `1.0` (8), which is closed, and twice `Two` (9, 10). Issue 1 is in `Beta`, 2 is
    /// in `1.0`, 3 is a pull request in none, 4 is not there. `may` is whether you can write.
    fn forge(may: bool) -> FakeTransport {
        let stones = json!([
            {"id": 7, "title": "Beta", "state": "open", "description": "old",
             "due_on": "2026-12-31T00:00:00Z"},
            {"id": 8, "title": "1.0", "state": "closed"},
            {"id": 9, "title": "Two", "state": "open"}, {"id": 10, "title": "Two", "state": "open"},
        ]);
        let fake = t::on(t::transport(), "GET", STONES, t::one_page(&stones.to_string()));
        let new = json!({"id": 11, "title": "new", "state": "open"}).to_string();
        let fake = t::on(fake, "POST", STONES, Canned::json(201, new.clone()));
        let fake = t::on(fake, "PATCH", &format!("{STONES}/7"), Canned::json(200, new));
        let gone = Canned::json(404, r#"{"message":"no"}"#);
        let fake = t::on(fake, "GET", &format!("{ISSUES}/4"), gone);
        [(1, 7), (2, 8), (3, 0)].into_iter().fold(fake, |fake, (n, id)| {
            let at = format!("{ISSUES}/{n}");
            let issue = move |id: i64| {
                let stone = if id == 0 { json!(null) } else { json!({"id": id, "title": "x"}) };
                Canned::json(200, json!({"number": n, "milestone": stone}).to_string())
            };
            let fake = t::on(fake, "GET", &at, issue(id));
            t::on_fn(fake, "PATCH", &at, move |call| {
                let sent: serde_json::Value = serde_json::from_str(&call.body_str()).expect("JSON");
                issue(if may { sent["milestone"].as_i64().expect("an id") } else { id })
            })
        })
    }

    /// `fjo milestone <argv> -R o/r`: how it ended, what it printed, and its writes.
    fn run(argv: &[&str], may: bool) -> (Result<()>, String, Vec<String>) {
        let fake = Arc::new(forge(may));
        let argv: Vec<&str> =
            ["milestone"].iter().chain(argv).chain(&["-R", "o/r"]).copied().collect();
        let (ran, out) = t::run_captured(&argv, fake.clone(), t::checkout);
        let writes = fake.calls().into_iter().filter(|c| c.method != "GET").map(|c| {
            let at = c.path.trim_start_matches("/api/v1/repos/o/r/").to_owned();
            format!("{} {at} {}", c.method, c.body_str())
        });
        (ran, out, writes.collect())
    }

    /// Bug this prevents: `--deadline 2026-12-31` due as that day begins, and the day before on a
    /// server west of UTC, which is where the listing shows it too.
    #[test]
    fn a_due_date_is_the_whole_day_where_the_server_is() {
        let stone = json!({"id": 7, "title": "Beta", "state": "open",
            "created_at": "2026-06-01T08:00:00-05:00", "due_on": "2026-12-31T22:59:59-05:00"});
        let run = |argv: &str| {
            let there = t::one_page(&json!([stone]).to_string());
            let fake = t::on(t::transport(), "GET", STONES, there);
            let fake = t::on(fake, "POST", STONES, Canned::json(201, stone.to_string()));
            let path = format!("{STONES}/7");
            let fake = Arc::new(t::on(fake, "PATCH", &path, Canned::json(200, stone.to_string())));
            let argv: Vec<&str> = argv.split(' ').chain(["-R", "o/r"]).collect();
            let (ran, out) = t::run_captured(&argv, fake.clone(), t::checkout);
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            let writes = fake.calls().into_iter().filter(|c| c.method != "GET");
            (writes.map(|c| c.body_str()).collect::<String>(), out)
        };
        for command in ["create new", "edit Beta"] {
            let (sent, _) = run(&format!("milestone {command} --deadline 2026-12-30"));
            assert!(sent.contains(r#""due_on":"2026-12-31T03:59:59Z""#), "{sent}");
            let (sent, _) = run(&format!("milestone {command} --deadline 2026-12-30T08:00:00Z"));
            assert!(sent.contains(r#""due_on":"2026-12-30T08:00:00Z""#), "{sent}");
        }
        let (sent, _) = run("milestone create Beta --update-existing --deadline 2026-12-31");
        assert_eq!(sent, "", "it is due that day already");
        assert!(run("milestone list").1.contains("2026-12-31"));
        assert!(run("milestone view Beta").1.contains("2026-12-31"));
    }

    /// Bug this prevents: `milestone delete v2` typed a second time deleting `V2`, which is another
    /// milestone.
    #[test]
    fn what_changes_a_milestone_for_good_takes_its_exact_title() {
        for argv in [&["delete", "beta", "--yes"][..], &["edit", "beta", "--description", "x"]] {
            let (ran, _, writes) = run(argv, true);
            let e = ran.expect_err("not the title of any");
            assert_eq!((e.exit_code(), writes.len()), (2, 0), "{argv:?}: {e:?}");
            assert!(e.to_string().contains(r#"did you mean "Beta"?"#), "{e}");
        }
        let warned = |argv: &str| {
            let argv: Vec<&str> = argv.split(' ').chain(["-R", "o/r"]).collect();
            let said = t::run_both(&argv, &Arc::new(forge(true)), t::checkout);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            said.err
        };
        let said = warned("milestone create beta");
        assert!(said.contains(r#"also has the milestone "Beta","#), "{said}");
        // 1.0 has no case, and a title of its own is nobody else's.
        assert_eq!(warned("milestone create 1.1"), "");
        assert_eq!(warned("milestone edit Beta --title BETA"), "");
        assert_eq!(warned("milestone edit Beta --title gamma"), "");
    }

    /// Bug this prevents: a second milestone of one title, which every later look by that title
    /// refuses. The editor is not opened: a test that opens one panics.
    #[test]
    fn a_title_that_is_taken_or_blank_is_refused_before_the_editor() {
        for argv in [
            &["create", "Beta", "-e"][..],
            // Forgejo trims it.
            &["create", " Beta ", "-e"],
            &["create", "Two", "--update-existing", "-e"],
            &["create", "  ", "-e"],
            &["edit", "Beta", "--title", " 1.0 ", "-e"],
            &["edit", "Beta", "--title", " "],
        ] {
            let (ran, _, writes) = run(argv, true);
            let e = ran.expect_err("refused");
            assert_eq!((e.exit_code(), writes.len()), (2, 0), "{argv:?}: {e:?}");
            t::assert_pasteable(&e.to_string());
        }
    }

    #[test]
    fn what_is_sent_is_what_was_asked_for() {
        let dir = tempfile::tempdir().expect("a directory");
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "the plan\n").expect("a file");
        let notes = notes.display().to_string();
        for (argv, sent) in [
            (
                &["create", " 2.0 ", "-s", "closed", "-F", &notes][..],
                r#"POST milestones {"description":"the plan\n","state":"closed","title":"2.0"}"#,
            ),
            // Another title than `Beta`, though a look by it finds that one.
            (&["create", "beta", "--update-existing"], r#"POST milestones {"title":"beta"}"#),
            (
                &["create", "Beta", "--update-existing", "-s", "closed", "--description", "old"],
                r#"PATCH milestones/7 {"state":"closed"}"#,
            ),
            // Its own title in another case is not somebody else's.
            (&["edit", "Beta", "--title", "BETA"], r#"PATCH milestones/7 {"title":"BETA"}"#),
            (&["edit", "Beta", "-F", &notes], r#"PATCH milestones/7 {"description":"the plan\n"}"#),
        ] {
            let (ran, _, writes) = run(argv, true);
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, [sent], "{argv:?}");
        }
        let (ran, out, writes) =
            run(&["create", "Beta", "--update-existing", "-d", "2026-12-31"], true);
        assert!(ran.is_ok() && out.contains("already as asked"), "{out}");
        assert_eq!(writes.len(), 0);
    }

    /// Bug this prevents: an editor that opens empty on a milestone with a description, so that
    /// saving it erases that.
    #[test]
    fn the_editor_starts_from_the_description_there_is() {
        for argv in [&["edit", "Beta", "-e"][..], &["create", "Beta", "--update-existing", "-e"]] {
            crate::runtime::testing::configure("editor", "sed -i -e '1s/^/very /'");
            let (ran, _, writes) = run(argv, true);
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, [r#"PATCH milestones/7 {"description":"very old"}"#], "{argv:?}");
        }
    }

    #[test]
    fn issues_are_put_in_a_milestone_and_taken_out() {
        for (argv, sent) in [
            // One that is there already is left alone, and one in another milestone is moved.
            (
                &["issue", "add", "beta", "1", "#2", "3"][..],
                &[r#"PATCH issues/2 {"milestone":7}"#, r#"PATCH issues/3 {"milestone":7}"#][..],
            ),
            // One in another milestone stays there.
            (&["issue", "remove", "Beta", "1", "2", "3"], &[r#"PATCH issues/1 {"milestone":0}"#]),
        ] {
            let (ran, out, writes) = run(argv, true);
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, sent, "{argv:?}");
            assert_eq!(out.lines().count(), 3, "{out}");
        }
        // Every number is looked up before the first write.
        let (ran, _, writes) = run(&["issue", "add", "Beta", "2", "4"], true);
        assert!(ran.is_err() && writes.is_empty(), "{writes:?}");
    }

    /// Bug this prevents: "Added" said to the author of an issue who may not write to the
    /// repository: Forgejo leaves the milestone out of the edit and answers with success.
    #[test]
    fn a_milestone_that_forgejo_left_out_is_a_failure() {
        for argv in [["issue", "add", "Beta", "3"], ["issue", "remove", "Beta", "1"]] {
            let (ran, out, writes) = run(&argv, false);
            assert!(ran.expect_err("nothing changed").to_string().contains("cannot write"));
            assert_eq!((out.as_str(), writes.len()), ("", 1), "{argv:?}");
        }
    }

    /// Bug this prevents: "cannot write" said when somebody else moved the issue to a third
    /// milestone at the same moment.
    #[test]
    fn a_milestone_that_somebody_else_changed_is_named() {
        let stones = r#"[{"id":7,"title":"Beta"},{"id":8,"title":"1.0"}]"#;
        let path = format!("{ISSUES}/3");
        for (now, said) in [
            (json!({"id": 8, "title": "1.0"}), r#"#3 is now in milestone "1.0""#),
            (json!(null), "cannot write"),
        ] {
            let issue =
                |stone| Canned::json(200, json!({"number": 3, "milestone": stone}).to_string());
            let fake = t::on(t::transport(), "GET", STONES, t::one_page(stones));
            let fake = t::on(fake, "GET", &path, issue(json!(null)));
            let fake = t::on(fake, "PATCH", &path, issue(now));
            let argv = ["milestone", "issue", "add", "Beta", "3", "-R", "o/r"];
            let (ran, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
            let e = ran.expect_err("not in Beta").to_string();
            assert!(e.contains(said), "{e}");
        }
    }

    /// Bug this prevents: `milestone issues 'a, b'` listing the whole repository, since Forgejo
    /// splits the value at its commas and drops titles it does not know; or nothing, by the id, when
    /// that is the title of another milestone.
    #[test]
    fn a_title_with_a_comma_is_asked_for_by_what_names_it() {
        const ALL: [(i64, &str); 3] = [(7, "a, b"), (8, "7"), (9, "c, d")];
        let stones: Vec<_> = ALL.iter().map(|(id, t)| json!({"id": id, "title": t})).collect();
        let fake = t::on(t::transport(), "GET", STONES, t::one_page(&json!(stones).to_string()));
        // As Forgejo: each part a title or else an id, the unknown ones dropped, and with none left
        // no filter. Issue 1 is in no milestone, and 17, 18 and 19 are in 7, 8 and 9.
        let fake = Arc::new(t::on_fn(fake, "GET", ISSUES, |call| {
            let given = call.query_param("milestones").unwrap_or_default();
            let known = |part: &str| {
                let titled = ALL.iter().find(|(_, title)| *title == part);
                let found = titled.or_else(|| ALL.iter().find(|(id, _)| id.to_string() == part));
                found.map(|(id, _)| *id)
            };
            let ids: Vec<i64> = given.split(',').filter_map(known).collect();
            let within = ALL.iter().filter(|(id, _)| ids.is_empty() || ids.contains(id));
            let mut found: Vec<_> =
                within.map(|(id, _)| json!({"number": id + 10, "milestone": {"id": id}})).collect();
            if ids.is_empty() {
                found.push(json!({"number": 1, "milestone": null}));
            }
            t::one_page(&json!(found).to_string())
        }));
        for (title, issue, asked) in
            [("a, b", "17\n", None), ("7", "18\n", Some("7")), ("c, d", "19\n", Some("9"))]
        {
            let argv = ["milestone", "issues", title, "--jq", ".[].number", "-R", "o/r"];
            let (ran, out) = t::run_captured(&argv, fake.clone(), t::checkout);
            ran.expect("listed");
            assert_eq!(out, issue, "{title}");
            let call = t::calls(&fake, "GET", ISSUES).pop().expect("the list");
            assert_eq!(call.query_param("milestones"), asked, "{title}");
            assert_eq!(call.query_param("type"), Some("issues"));
        }
        let argv = ["milestone", "issues", "7", "--kind", "all", "-R", "o/r"];
        t::run_captured(&argv, fake.clone(), t::checkout).0.expect("listed");
        let call = t::calls(&fake, "GET", ISSUES).pop().expect("the list");
        assert_eq!(call.query_param("type"), None);
    }

    /// Bug this prevents: `milestone delete` of id 7, whose answer was lost, sent again and
    /// deleting the milestone titled `7`, since Forgejo looks for a title once the id is gone.
    #[tokio::test]
    async fn a_delete_without_an_answer_is_not_sent_again() {
        let at = format!("{STONES}/7");
        let both = r#"[{"id":7,"title":"Beta"},{"id":8,"title":"7"}]"#;
        let down = || Canned::json(502, r#"{"message":"down"}"#);
        let slow = || Canned::json(429, "{}").with_header("retry-after", "0");
        for (answer, after, says) in [
            (t::empty(), Canned::json(403, "{}"), None),
            (Canned::lost(), t::one_page(r#"[{"id":8,"title":"7"}]"#), None),
            (slow(), t::one_page(both), None),
            (down(), t::one_page(both), Some("is still there; `fjo milestone delete Beta ")),
            (Canned::lost(), Canned::json(403, "{}"), Some("may have been deleted all the same")),
            (
                Canned::json(200, "{}").cut_off(),
                Canned::json(403, "{}"),
                Some("may have been deleted all the same"),
            ),
        ] {
            let fake = t::on(t::transport(), "GET", STONES, after);
            let slow = answer.status == 429;
            let sent = AtomicUsize::new(0);
            let fake = Arc::new(t::on_fn(fake, "DELETE", &at, move |_| {
                match slow && sent.fetch_add(1, Ordering::Relaxed) > 0 {
                    true => t::empty(),
                    false => answer.clone(),
                }
            }));
            let client = Client::builder(t::BASE, Auth::token("t"))
                .transport(fake.clone())
                .retry(RetryPolicy { base: Duration::from_millis(1), ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("test client");
            let beta = serde_json::from_str(r#"{"id":7,"title":"Beta"}"#).expect("a milestone");
            let slug = RepoSlug::new("o", "r");
            let ended = super::delete_one(&Api::new(client), &slug, &beta).await;
            assert_eq!(t::calls(&fake, "DELETE", &at).len(), if slow { 2 } else { 1 });
            let Some(says) = says else {
                ended.expect("deleted");
                continue;
            };
            let said = render(&ended.expect_err("not known to be deleted"), Color::Never);
            let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(said.contains(says), "{said}");
            assert!(!said.contains("-X DELETE"), "{said}");
            assert!(!said.contains("before retrying a write"), "said twice: {said}");
            t::assert_pasteable(&said);
        }
    }
}
