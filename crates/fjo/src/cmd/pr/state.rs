//! `fjo pr close`, `reopen`, `lock`, `unlock`, `ready`, `comment` and `edit`.
//!
//! # `ready` is a title edit
//!
//! Forgejo has no draft field and no `ready` endpoint — a pull request is a draft when its title
//! carries a work-in-progress prefix (`WIP:` by default). So `fjo pr ready` reads the title, strips
//! the prefix, and PATCHes it back, and `--undo` puts it on. Both are one call and would be a
//! two-step guessing game by hand, which is exactly what a porcelain command is for.
//!
//! # `edit` builds its own body, and mutates rather than replaces
//!
//! Two reasons, and both are load-bearing:
//!
//! 1. [`forgejo_model::EditPullRequestOption`] cannot express an absent field — the same defect
//!    documented at length in [`crate::cmd::repo::edit`]. Worse here than there, because its
//!    `labels: Vec<i64>` serialises to `[]`, and Forgejo reads a present-but-empty label list as
//!    "remove every label".
//! 2. `--add-label`/`--remove-label` rather than `--label`, because the API replaces the whole set.
//!    An edit with replace-semantics silently discards labels somebody else added between your read
//!    and your write; the add/remove pair reads the current set first and sends the union.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::Command;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{IssueId, IssueIndex};
use forgejo_core::{Result, http::Request, http::encode};
use forgejo_model::{CreateIssueCommentOption, PullRequest, StateType};
use serde_json::{Map, Value};

use super::common;
use super::head_branch::{Closed, HeadBranch};
use super::reviewers::{self, Reviewers};
use crate::args::{PrSelector, Principal, Switch, UserArg, resolve_users};
use crate::cmd::issue::attachment::{self, AttachmentCmd};
use crate::cmd::issue::board::{BoardEdit, Move};
use crate::cmd::issue::comment::{self, CommentOpts, On};
use crate::cmd::issue::label_edit::LabelEdit;
use crate::cmd::issue::meta::{
    Asked, At, Due, DueEdit, Got, Link, Links, LinksEdit, Rest, Written, not_made, offset_of,
};
use crate::cmd::issue::{lock, timeline};
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Compare, Emit, SetEdit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// ------------------------------------------------------------------------------- close and reopen

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Close pull requests without merging.

Use -c/--comment to add a comment before closing. Every pull request named is
found before any is closed; with none named, the branch you are on picks it.

  fjo pr close
  fjo pr close 42 -c 'superseded by #45'
  fjo pr close 42 43 -d")]
pub struct CloseArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,

    /// Leave this comment before closing
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,

    /// Delete the head branch as well
    #[arg(short = 'd', long)]
    pub delete_branch: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen closed pull requests.

Merged pull requests cannot be reopened. Every pull request named is found
before any is reopened; with none named, the branch you are on picks it.

  fjo pr reopen 42
  fjo pr reopen 42 43")]
pub struct ReopenArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,
}

pub async fn run_close(rt: &Runtime, globals: &GlobalOpts, args: &CloseArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &Named::each(&args.prs),
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} is merged, so there is nothing to close",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        let mut steps = Steps::default();
        let number = found.pr.number;
        let closed = if found.pr.state == StateType::Closed { Closed::Before } else { Closed::Now };
        let head = match args.delete_branch {
            true => Some(HeadBranch::of(&api, &found.slug, &found.pr, closed).await?),
            false => None,
        };
        if closed == Closed::Before {
            support::note(rt.term(), &format!("#{number} is already closed"));
            if args.comment.is_some() {
                support::warn(&format!(
                    "#{number} is already closed, so the comment was not added"
                ));
            }
        } else {
            close(rt, globals, &api, &found, args, &mut steps).await?;
        }
        match head {
            Some(head) => {
                let again = support::command("pr close").operand(&number.to_string());
                let again = again.with_repo(&found.slug).flag("--delete-branch");
                head.carry_out(rt.term(), &api, (&found.slug, again), &steps).await
            }
            None => Ok(()),
        }
    })
    .await
}

/// Comment on and close `found`, saying each in `steps`.
async fn close(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    found: &common::Found,
    args: &CloseArgs,
    steps: &mut Steps,
) -> Result<()> {
    let number = found.pr.number;
    // The comment goes first, so a failure to close does not leave an explanation for
    // something that is still open — and so the explanation is never lost to a failed close.
    if let Some(text) = &args.comment {
        let body = CreateIssueCommentOption { body: text.clone(), ..Default::default() };
        api.issue()
            .create_comment(&found.slug.owner, &found.slug.name, found.index(), &body)
            .await?;
        steps.done(format!("the comment was added to #{number}"));
    }
    patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "closed" })).await.map_err(
        |e| {
            let retry = support::Reach::of(globals)
                .in_repo("pr close", &found.slug)
                .operand(&number.to_string());
            let retry = if args.delete_branch { retry.flag("--delete-branch") } else { retry };
            steps.failed(format!("close #{number}"), e, [retry.into()])
        },
    )?;
    support::note(rt.term(), &format!("Closed #{number}"));
    steps.done(format!("#{number} was closed"));
    Ok(())
}

pub async fn run_reopen(rt: &Runtime, globals: &GlobalOpts, args: &ReopenArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &Named::each(&args.prs),
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} was merged, and a merged pull request cannot be reopened; open a new one",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        if found.pr.state == StateType::Open {
            support::note(rt.term(), &format!("#{} is already open", found.pr.number));
            return Ok(());
        }
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "open" })).await?;
        support::note(rt.term(), &format!("Reopened #{}", found.pr.number));
        Ok(())
    })
    .await
}

// ------------------------------------------------------------------------------- lock and unlock

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Lock the conversation on pull requests, so only collaborators can comment.

The reason is shown on the pull request: too-heated, off-topic, resolved, spam,
or your own words.

  fjo pr lock 42 -r resolved
  fjo pr lock 42 43 -r 'moved to the mailing list'")]
pub struct LockArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,

    #[command(flatten)]
    pub reason: lock::ReasonArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Unlock the conversation on pull requests, so everyone can comment again.

  fjo pr unlock 42")]
pub struct UnlockArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,
}

/// `pr lock` and `pr unlock`: the issue lock, by the pull request's number.
pub async fn run_lock(
    rt: &Runtime,
    globals: &GlobalOpts,
    prs: &[PrSelector],
    change: lock::Change<'_>,
) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &Named::each(prs),
        async |named: &Named<'_>| common::find(rt, globals, &api, named.0).await,
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        let number = found.pr.number;
        let made = lock::apply(&api, &found.slug, number, found.pr.is_locked, change).await?;
        let said = match made {
            true => format!("{} #{number}", change.done()),
            false => format!("#{number} is already {}", change.state()),
        };
        support::note(rt.term(), &said);
        Ok(())
    })
    .await
}

// --------------------------------------------------------------------------------------- timeline

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show what happened on a pull request, oldest first: comments, reviews, pushes,
labels, state changes, references and the rest. Comments on lines of the diff
are left out by Forgejo; `fjo pr threads` lists those.

  fjo pr timeline 42
  fjo pr timeline 42 --since 7d")]
pub struct TimelineArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub opts: timeline::Opts,
}

pub async fn run_timeline(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &TimelineArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    timeline::show(&api, &found.slug, found.pr.number, &args.opts, globals, emit).await
}

/// The pull request `pr attachment` is about. It cannot be left out for the branch's own, since
/// the names of files come after it.
#[derive(Debug, ClapArgs)]
pub struct AttachedTo {
    /// Pull request number, URL, or branch
    #[arg(value_name = "PR")]
    pub pr: PrSelector,
}

pub async fn run_attachment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &AttachmentCmd<AttachedTo>,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, Some(&args.target().pr)).await?;
    let at = At { api: &api, slug: &found.slug, term: rt.term() };
    let on = On { at, index: found.pr.number, group: "pr" };
    attachment::run(on, args, globals, emit).await
}

/// A pull request as the user named it, for a failure report: the selector they typed, or the
/// current branch's when they typed none.
struct Named<'a>(Option<&'a PrSelector>);

impl<'a> Named<'a> {
    /// Each pull request typed, or the current branch's when none was.
    fn each(prs: &'a [PrSelector]) -> Vec<Self> {
        if prs.is_empty() {
            vec![Named(None)]
        } else {
            prs.iter().map(|p| Named(Some(p))).collect()
        }
    }
}

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(selector) => selector.fmt(f),
            None => f.write_str("the current branch's pull request"),
        }
    }
}

// ------------------------------------------------------------------------------------------ ready

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Mark a pull request as ready for review.

Removes the work-in-progress title prefix. --undo restores it.

  fjo pr ready
  fjo pr ready 42 --undo")]
pub struct ReadyArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Mark it as a draft again instead
    #[arg(long)]
    pub undo: bool,
}

pub async fn run_ready(rt: &Runtime, globals: &GlobalOpts, args: &ReadyArgs) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let title = if args.undo {
        common::add_wip(&found.pr.title)
    } else {
        common::strip_wip(&found.pr.title)
    };
    if title == found.pr.title {
        support::note(
            rt.term(),
            &format!(
                "#{} is already {}",
                found.pr.number,
                if args.undo { "a draft" } else { "ready for review" }
            ),
        );
        return Ok(());
    }
    patch(rt, &found.slug, found.index(), serde_json::json!({ "title": title })).await?;
    support::note(
        rt.term(),
        &format!(
            "#{} is now {}",
            found.pr.number,
            if args.undo { "a draft" } else { "ready for review" }
        ),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------- comment

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Add a comment to a pull request, or edit or delete one that is there.

Use -b for text, -F for a file (- for stdin), or -e to open an editor. A comment
to edit or delete is named by its id, as `fjo pr view --comments` prints it, or
is your last one. --attachment adds files to the comment that is written.
Comments on lines of the diff are `fjo pr threads` and `fjo pr reply`.

  fjo pr comment -b 'rebased onto main'
  fjo pr comment 42 -F notes.md
  fjo pr comment 42 --edit-last -e
  fjo pr comment 42 --delete 1234")]
pub struct CommentArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub opts: CommentOpts,
}

pub async fn run_comment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &CommentArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let at = At { api: &api, slug: &found.slug, term: rt.term() };
    let on = On { at, index: found.pr.number, group: "pr" };
    comment::run(on, &args.opts, &support::Interact::of(rt), emit).await
}

// ------------------------------------------------------------------------------------------- edit

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a pull request: its text, base branch, labels, assignees, reviewers, milestone,
due date, dependencies or project board.

Use --add-label/--remove-label, --add-assignee/--remove-assignee and
--add-reviewer/--remove-reviewer to change sets: whoever is there already stays.
Use --title for titles; -t is reserved for output templates.

  fjo pr edit --title 'Teach the parser about tabs'
  fjo pr edit 42 --add-label bug --remove-label needs-triage
  fjo pr edit 42 --add-reviewer alice --add-reviewer acme/core
  fjo pr edit 42 -B main
  fjo pr edit 42 --deadline 2026-12-31 --add-blocked-by 41
  fjo pr edit 42 -e")]
pub struct EditArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// New title. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Retarget the pull request at this branch
    #[arg(short = 'B', long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub base: Option<String>,

    /// Add a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub add_label: Vec<String>,
    /// Remove a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub remove_label: Vec<String>,

    /// Add an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<UserArg>,
    /// Remove an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<UserArg>,

    /// Request a review from a user or a team of the repository's organization. Repeatable;
    /// `@me` is you
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_reviewer: Vec<Principal>,
    /// Withdraw the review request of a user or a team. Repeatable; `@me` is you
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_reviewer: Vec<Principal>,

    /// Milestone, by title. An empty value clears it
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    #[command(flatten)]
    pub due: DueEdit,

    #[command(flatten)]
    pub links: LinksEdit,

    #[command(flatten)]
    pub board: BoardEdit,

    /// Let who may write to the base repository push to the head branch. Only the author of the
    /// pull request can
    #[arg(long, overrides_with = "no_maintainer_edit")]
    pub maintainer_edit: bool,
    /// Let them push to it no longer
    #[arg(long, overrides_with = "maintainer_edit")]
    pub no_maintainer_edit: bool,
}

/// `pr edit`'s changes to a set, each checked for a value both added and removed.
///
/// Built by [`EditSets::check`] before the runtime exists, so the contradiction is refused with
/// no credential lookup and no request; [`run_edit`] takes it rather than checking again.
pub struct EditSets<'a> {
    labels: SetEdit<'a>,
    assignees: SetEdit<'a, UserArg>,
    reviewers: SetEdit<'a, Principal>,
    links: Vec<Link>,
}

impl<'a> EditSets<'a> {
    /// Refuse `--add-X v --remove-X v`, for each of the sets, and an empty title, which Forgejo
    /// ignores with a success.
    pub fn check(args: &'a EditArgs) -> Result<Self> {
        let labels = SetEdit::new(&args.add_label, &args.remove_label);
        let assignees = SetEdit::new(&args.add_assignee, &args.remove_assignee);
        let reviewers = SetEdit::new(&args.add_reviewer, &args.remove_reviewer);
        labels.validate("label", Compare::IgnoreCase)?;
        assignees.validate("assignee", Compare::IgnoreCase)?;
        reviewers.validate("reviewer", Compare::IgnoreCase)?;
        if args.title.as_ref().is_some_and(|t| t.trim().is_empty()) {
            return Err(usage("--title was given no text; a pull request needs a title"));
        }
        Ok(Self { labels, assignees, reviewers, links: args.links.links()? })
    }
}

pub async fn run_edit(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    sets: EditSets<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let (updated, notes) = edit(rt, globals, args, sets).await?;
    for line in &notes {
        support::note(rt.term(), line);
    }
    if emit.machine() {
        return emit.json(&updated);
    }
    support::note(rt.term(), &format!("Updated #{}", updated.number));
    emit.line(&updated.html_url)
}

/// The body of the `PATCH` that sets what is given: the title, the text and the base, then the
/// rest.
fn edit_body(
    (title, text, base): (Option<String>, Option<String>, Option<String>),
    milestone: Option<i64>,
    due: Option<&Due>,
    assignees: Option<&[String]>,
) -> Map<String, Value> {
    let texts = [("title", title), ("body", text), ("base", base)];
    let texts = texts.into_iter().filter_map(|(name, value)| Some((name, Value::String(value?))));
    let milestone = milestone.map(|id| ("milestone", Value::from(id)));
    let assignees = assignees.map(|names| ("assignees", Value::from(names.to_vec())));
    let rest = milestone.into_iter().chain(due.map(|due| due.property())).chain(assignees);
    texts.chain(rest).map(|(name, value)| (name.to_owned(), value)).collect()
}

/// The id of the milestone `title` names: 0 for an empty title, which clears it, and nothing when
/// none was given.
async fn milestone_of(api: &Api, slug: &RepoSlug, title: Option<&str>) -> Result<Option<i64>> {
    match title {
        None => Ok(None),
        Some(title) if title.trim().is_empty() => Ok(Some(0)),
        Some(title) => {
            let id = support::resolve::milestone_id(api, slug, title, IdFallback::Accept).await?;
            Ok(Some(id.get()))
        }
    }
}

/// Who is assigned to `pr` after `edit`, or nothing when it changes nobody.
async fn assignees_after(
    api: &Api,
    pr: &PullRequest,
    edit: SetEdit<'_, UserArg>,
) -> Result<Option<Vec<String>>> {
    if edit.is_empty() {
        return Ok(None);
    }
    // Joined, since `@me` in both is one identical `GET /user` each.
    let (add, remove) =
        futures::join!(resolve_users(api, edit.add), resolve_users(api, edit.remove));
    let (add, remove) = (add?, remove?);
    // Again once `@me` is a login, since `@me` and your own login are one assignee.
    let resolved = SetEdit::new(&add, &remove);
    resolved.validate("assignee", Compare::IgnoreCase)?;
    let now = pr.assignees.iter().map(|u| u.login.clone()).collect();
    Ok(Some(resolved.apply(now, Compare::IgnoreCase)))
}

/// Who `edit` asks for a review, and whose request it withdraws, each checked before anything is
/// sent.
async fn asked_reviews(
    api: &Api,
    slug: &RepoSlug,
    edit: SetEdit<'_, Principal>,
) -> Result<(Reviewers, Reviewers)> {
    let who: Vec<&Principal> = edit.add.iter().chain(edit.remove).collect();
    reviewers::check(api, slug, &who).await?;
    let ask = Reviewers::resolve(api, edit.add).await?;
    let withdraw = Reviewers::resolve(api, edit.remove).await?;
    ask.apart_from(&withdraw)?;
    Ok((ask, withdraw))
}

/// The title and the text that `args` give `pr`, each only when it is to be written.
///
/// The editor is seeded with the current title and body, so `-e` opens what is there rather than
/// a blank buffer: an editor that discards the existing description is a trap, not a convenience.
/// Its first line is the title, as `-e` promises and `issue edit -e` does.
fn new_texts(
    rt: &mut Runtime,
    args: &EditArgs,
    pr: &PullRequest,
) -> Result<(Option<String>, Option<String>)> {
    let title = args.title.as_deref().unwrap_or(&pr.title);
    let supplied = args.body.resolve(rt, &support::editor_seed(title, &pr.body))?;
    if !args.body.editor {
        return Ok((args.title.clone(), supplied.body));
    }
    // After an editor session the buffer is the title and the whole description: its first line
    // is the title over `--title`, which only seeded it, and a body deleted there is cleared
    // rather than left as it was. A buffer with no title is refused, as `issue edit -e` refuses
    // it, before anything is sent.
    let (title, text) = supplied.edited()?;
    Ok((Some(title), Some(text)))
}

/// The id that `board` moves the pull request by, when it is to move: its id as an issue, which is
/// another number than its own.
async fn issue_id(
    api: &Api,
    found: &common::Found,
    board: Option<&Move>,
) -> Result<Option<IssueId>> {
    if board.is_none() {
        return Ok(None);
    }
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    Ok(Some(api.issue().get_issue(owner, name, found.index()).await?.id))
}

/// The due date `args` set or clear, in the server's zone, or nothing when they leave it.
async fn due_after(api: &Api, slug: &RepoSlug, args: &EditArgs, pr: &PullRequest) -> Option<Due> {
    let due = args.due.change()?;
    Some(due.on_server(offset_of(api, slug, pr.created_at).await))
}

/// Take the milestone off through the issue route, and answer whether it is off. A failure is
/// recorded in `rest`.
async fn clear_milestone(
    rt: &Runtime,
    slug: &RepoSlug,
    number: IssueIndex,
    rest: &mut Rest,
) -> Result<bool> {
    let (owner, name) = (encode::seg(&slug.owner)?, encode::seg(&slug.name)?);
    let sent = Request::patch(format!("/repos/{owner}/{name}/issues/{number}"))
        .json_body(&serde_json::json!({ "milestone": 0 }))?;
    match rt.client().json::<forgejo_model::Issue>(sent).await {
        Ok(_) => {
            rest.done(format!("the milestone of #{number} was cleared"));
            Ok(true)
        }
        Err(e) => {
            let step = format!("clear the milestone of #{number}");
            rest.failed(step, e, |cmd| cmd.flag_value("--milestone", ""))?;
            Ok(false)
        }
    }
}

/// `pr edit`'s work: resolve every flag, send the writes, and answer the pull request as it now is
/// with the notes about the edit (a `--remove-label` naming a label that is not attached).
/// The notes come back only once every lookup has succeeded and the `PATCH` has too, so a
/// refused edit prints no note about a change it never made.
async fn edit(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    EditSets { labels, assignees, reviewers, links }: EditSets<'_>,
) -> Result<(PullRequest, Vec<String>)> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    refuse_new_base_once_merged(&found.pr, args.base.as_deref())?;
    // The milestone title, the label names and the `@me` assignees are three independent
    // read-only lookups made before the patch is sent, so they run at the same time, and before
    // an editor opens, so that a name that is not there costs no text.
    //
    // `join!` with a fixed unwrap order rather than `try_join!`: today a bad milestone title
    // always beats a bad label name because the milestone was looked up first, and
    // `try_join!` returns the first error to *occur* — so `-m nope -l nope` would report a
    // different problem depending on which response arrived first.
    let resolve_milestone = milestone_of(&api, &found.slug, args.milestone.as_deref());
    let relabels = !labels.is_empty();
    let resolve_labels = LabelEdit::plan(&api, &found.slug, &found.pr.labels, labels);
    let resolve_assignees = assignees_after(&api, &found.pr, assignees);
    let resolved = futures::join!(resolve_milestone, resolve_labels, resolve_assignees);
    let (milestone, labels, assignees) = (resolved.0?, resolved.1?, resolved.2?);
    let links = Links::find(&api, &found.slug, Some(found.pr.number), links).await?;
    let (ask, withdraw) = asked_reviews(&api, &found.slug, reviewers).await?;
    let (withdraw, never) = withdraw.asked_before(&api, &found.slug, found.pr.number).await?;
    let allow = Switch::from_flags(args.maintainer_edit, args.no_maintainer_edit).get();
    let board = Move::asked(rt, &found.slug, &args.board).await?;
    let issue = issue_id(&api, &found, board.as_ref()).await?;

    let (title, text) = new_texts(rt, args, &found.pr)?;
    // Without a milestone there is none to clear, and Forgejo's pull request route takes 0 for
    // "leave it", so clearing one goes through the issue route.
    let had = found.pr.milestone.is_some();
    let clears = milestone == Some(0) && had;
    let due = due_after(&api, &found.slug, args, &found.pr).await;
    let set = milestone.filter(|id| *id != 0);
    let texts = (title, text, args.base.clone());
    let body = edit_body(texts, set, due.as_ref(), assignees.as_deref());

    let nothing = !relabels && body.is_empty() && milestone.is_none() && allow.is_none();
    if nothing
        && ask.is_empty()
        && reviewers.remove.is_empty()
        && links.is_empty()
        && board.is_none()
    {
        return Err(usage(
            "no changes specified; see `fjo pr edit --help` for settings".to_owned(),
        ));
    }

    let asked = Asked { labels: None, milestone: set, assignees, due, base: args.base.clone() };
    let (slug, number) = (&found.slug, found.pr.number);
    let at = At { api: &api, slug, term: rt.term() };
    let edit = support::Reach::of(globals).in_repo("pr edit", slug).operand(&number.to_string());
    let mut rest = Rest::after(Steps::default(), edit);
    labels.write(at, number, &mut rest).await?;
    let sent = Sent { args, body: &body, asked: &asked, labels: &labels };
    let mut updated = sent.send(rt, globals, at, found.pr, &mut rest).await?;
    if clears && clear_milestone(rt, slug, number, &mut rest).await? {
        updated.milestone = None;
    }
    links.write(at, number, Written::Before, &mut rest).await?;
    if let (Some(board), Some(id)) = (&board, issue) {
        board.write(rt, slug, (number, id), &mut rest).await?;
    }
    let mut notes = labels.notes;
    for name in never {
        notes.push(format!("{name} was not asked to review; nothing to withdraw"));
    }
    if let Some(allow) = allow {
        updated = allow_maintainers(rt, slug, updated, allow, &mut rest).await?;
    }
    let at = At { api: &api, slug, term: rt.term() };
    let view = support::Reach::of(globals).in_repo("pr view", slug).operand(&number.to_string());
    updated = reviewers::write(at, updated, (&ask, &withdraw), view, &mut rest).await?;
    rest.finish()?;
    Ok((updated, notes))
}

/// Say whether who may write to the base repository may push to the head branch of `pr`, and
/// answer the pull request as it then is. Only its author can, and only while they may write to the
/// head repository (`SetAllowEdits` in `services/pull/edits.go`).
pub async fn allow_maintainers(
    rt: &Runtime,
    slug: &RepoSlug,
    pr: PullRequest,
    allow: bool,
    rest: &mut Rest,
) -> Result<PullRequest> {
    let number = pr.number;
    let (flag, may) = match allow {
        true => ("--maintainer-edit", "may push to"),
        false => ("--no-maintainer-edit", "may no longer push to"),
    };
    let step = "change whether maintainers may push to the head branch".to_owned();
    let body = serde_json::json!({ "allow_maintainer_edit": allow });
    match patch(rt, slug, number.get(), body).await {
        Ok(now) if now.allow_maintainer_edit == allow => {
            rest.done(format!("maintainers {may} the head branch of #{number}"));
            return Ok(now);
        }
        Ok(_) => {
            let e = support::not_made("Forgejo accepted it and left it as it was");
            rest.failed_apart(&step, e.look_with(view(slug, number)), None)?;
        }
        Err(e) => {
            let e = match e.ctx.status {
                Some(403) => e.with_hint(
                    "only the author of a pull request can change this, with write access to its \
                     head branch",
                ),
                _ => e,
            };
            rest.failed(step, e, |cmd| cmd.flag(flag))?;
        }
    }
    Ok(pr)
}

/// The part of an edit that one `PATCH` makes, and the labels that were changed before it.
struct Sent<'a> {
    args: &'a EditArgs,
    body: &'a Map<String, Value>,
    asked: &'a Asked,
    labels: &'a LabelEdit,
}

impl Sent<'_> {
    /// Send it, or with only labels changed read the pull request, and record in `rest` what became
    /// of both. Answers the pull request as it then is, or `was` when nothing says so.
    async fn send(
        &self,
        rt: &Runtime,
        globals: &GlobalOpts,
        at: At<'_>,
        was: PullRequest,
        rest: &mut Rest,
    ) -> Result<PullRequest> {
        let Self { args, body, asked, labels } = *self;
        let (slug, number) = (at.slug, was.number);
        let mut updated = if !body.is_empty() {
            let text = body.contains_key("title") || body.contains_key("body");
            match patch(rt, slug, number.get(), Value::Object(body.clone())).await {
                Ok(pr) => {
                    support::interact::delivered();
                    came_of(slug, args, (asked, text), (&Got::from(&was), &pr), rest)?;
                    pr
                }
                Err(e) => {
                    let flags = |cmd| edit_flags(cmd, args, body);
                    rest.failed(format!("make the other changes to #{number}"), e, flags)?;
                    labels.settle_unanswered(at, number, rest).await?;
                    return Ok(was);
                }
            }
        } else if !labels.is_empty() {
            match at.api.repo().get_pull_request(&slug.owner, &slug.name, number.get()).await {
                Ok(pr) => pr,
                Err(e) => {
                    let view = support::Reach::of(globals).in_repo("pr view", slug);
                    let view = view.operand(&number.to_string()).into();
                    rest.failed_apart(&labels.read_back(number, rest), e, Some(view))?;
                    return Ok(was);
                }
            }
        } else {
            return Ok(was);
        };
        updated.labels = labels.settle(at, number, updated.labels, rest).await?;
        Ok(updated)
    }
}

/// Forgejo leaves the base branch of a merged pull request as it is, and answers with success.
fn refuse_new_base_once_merged(pr: &PullRequest, base: Option<&str>) -> Result<()> {
    let now = pr.base.as_ref().map(|b| b.r#ref.as_str());
    match base.filter(|base| pr.merged && Some(*base) != now) {
        None => Ok(()),
        Some(base) => Err(usage(format!(
            "#{} is merged already, so its base branch cannot be changed to {base}",
            pr.number
        ))),
    }
}

/// Record in `rest` what became of the `PATCH` that `asked`, and changed the `text`, going by the
/// pull request before it and in its answer.
fn came_of(
    slug: &RepoSlug,
    args: &EditArgs,
    (asked, text): (&Asked, bool),
    (before, now): (&Got, &PullRequest),
    rest: &mut Rest,
) -> Result<()> {
    let got = Got::from(now);
    let (left, moved) =
        (asked.left_out(Some(before), &got), asked.moved(now.number, Some(before), &got));
    if text || asked.made_any(left.as_ref(), moved.is_some()) {
        rest.done(format!("#{} was updated", now.number));
    }
    let look = view(slug, now.number);
    if let Some(e) = moved {
        rest.failed("change the milestone".to_owned(), e.look_with(look.clone()), |cmd| {
            args.milestone.iter().fold(cmd, |cmd, title| cmd.flag_value("--milestone", title))
        })?;
    }
    let Some(left) = left else { return Ok(()) };
    let e = not_made(&left, slug).look_with(look);
    rest.failed_apart(&format!("change the {left}"), e, None)
}

/// The command that shows pull request `number` of `slug`.
fn view(slug: &RepoSlug, number: IssueIndex) -> Command {
    support::command("pr view").with_repo(slug).operand(&number.to_string())
}

/// `cmd`, a `pr edit`, with the flags that ask for `body` again.
fn edit_flags(mut cmd: Command, args: &EditArgs, body: &Map<String, Value>) -> Command {
    let text = |name| body.get(name).and_then(Value::as_str);
    if let Some(title) = text("title") {
        cmd = cmd.flag_value("--title", title);
    }
    if let Some(text) = text("body") {
        // `-e` is given without the other two.
        let file = args.body.body_file.as_deref();
        cmd = support::interact::body_again(cmd, text, file, args.body.body.is_some());
    }
    if let Some(base) = &args.base {
        cmd = cmd.flag_value("--base", base);
    }
    if let Some(title) = args.milestone.as_ref().filter(|_| body.contains_key("milestone")) {
        cmd = cmd.flag_value("--milestone", title);
    }
    for user in &args.add_assignee {
        cmd = cmd.flag_value("--add-assignee", user.as_ref());
    }
    for user in &args.remove_assignee {
        cmd = cmd.flag_value("--remove-assignee", user.as_ref());
    }
    match args.due.change() {
        Some(due) => due.flag(cmd),
        None => cmd,
    }
}

/// `PATCH /repos/{owner}/{repo}/pulls/{index}` with a body we built. See the module docs.
async fn patch(rt: &Runtime, slug: &RepoSlug, index: i64, body: Value) -> Result<PullRequest> {
    let path = format!(
        "/repos/{}/{}/pulls/{}",
        encode::seg(&slug.owner)?,
        encode::seg(&slug.name)?,
        index
    );
    rt.trace(&format!("PATCH {path} {body}"));
    rt.client().json(Request::patch(path).json_body(&body)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `labels: []` on the wire means "remove every label", so a title-only edit that sent one
    /// would strip the labels. The generated model no longer sends it: a not-required
    /// request-body field is `Option<T>` with `skip_serializing_if`.
    ///
    /// Kept as a regression test — this is the shape of the bug, and it is invisible at the
    /// call site.
    #[test]
    fn a_title_only_pull_request_edit_touches_nothing_else() {
        let model = forgejo_model::EditPullRequestOption {
            title: Some("new title".to_owned()),
            ..forgejo_model::EditPullRequestOption::default()
        };
        let sent = serde_json::to_value(&model).expect("serialisable");
        assert_eq!(sent, serde_json::json!({"title": "new title"}));
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "add" here and "remove"
    /// on `issue edit`. It is refused before any request, so nothing is read or changed.
    #[test]
    fn the_same_value_added_and_removed_is_refused_before_any_request() {
        use std::sync::Arc;

        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing;

        for (argv, pair) in [
            (
                &["pr", "edit", "7", "--add-label", "bug", "--remove-label", "BUG"][..],
                "`--add-label bug` and `--remove-label BUG` cancel out",
            ),
            (
                &["pr", "edit", "7", "--add-assignee", "@me", "--remove-assignee", "@me"][..],
                "`--add-assignee @me` and `--remove-assignee @me` cancel out",
            ),
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains(pair), "{err}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `pr edit --remove-label x` printing "label x is not attached" for an
    /// edit that was then refused (a milestone title no milestone has) or whose `PATCH` failed,
    /// so the user read a note about a change that never happened. The notes come back only with
    /// the updated pull request.
    #[test]
    fn label_notes_come_back_only_after_every_lookup_and_the_patch_succeed() {
        use std::sync::Arc;

        use clap::Parser;
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing;
        use crate::runtime::testing as seam;

        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            edit: EditArgs,
        }
        let pr = r#"{"number":7,"html_url":"https://forge.test/o/r/pulls/7","labels":[]}"#;
        let routes = |patch: Canned| {
            let fake = FakeTransport::new().fallback(Canned::json(404, r#"{"message":"no"}"#));
            let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
                testing::paged(c, r#"[{"id":2,"name":"dup"}]"#)
            });
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(c, r#"[{"id":5,"title":"1.0"}]"#)
            });
            Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/7", patch))
        };
        let run = |argv: &[&str], fake: Arc<FakeTransport>| {
            seam::install(seam::Seam { transport: fake, git: testing::checkout });
            let globals = GlobalOpts::default();
            let line = Line::try_parse_from(argv).expect("parses");
            let sets = EditSets::check(&line.edit).expect("no contradiction");
            let tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let result = tokio.block_on(async {
                let mut rt = Runtime::new(&globals)?;
                edit(&mut rt, &globals, &line.edit, sets).await
            });
            seam::clear();
            result
        };

        let fake = routes(Canned::json(200, pr));
        let err = run(&["edit", "7", "--remove-label", "dup", "-m", "nope"], fake.clone())
            .expect_err("no milestone is called nope");
        assert!(err.to_string().contains("nope"), "{err}");
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7").is_empty());

        let fake = routes(Canned::json(500, r#"{"message":"boom"}"#));
        run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake)
            .expect_err("the PATCH fails");

        let moved = r#"{"number":7,"labels":[],"milestone":{"id":5,"title":"1.0"}}"#;
        let fake = routes(Canned::json(200, moved));
        let (updated, notes) =
            run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake).expect("edited");
        assert_eq!(updated.number.get(), 7);
        assert_eq!(notes, [r#"label "dup" is not attached; nothing to remove"#]);
    }

    /// `ready` is a title edit, in both directions, and must be a no-op when nothing would change —
    /// a PATCH that rewrites the title to itself still bumps `updated_at` and emails watchers.
    #[test]
    fn ready_and_undo_are_title_edits_and_no_ops_when_nothing_changes() {
        assert_eq!(common::strip_wip("WIP: Add the thing"), "Add the thing");
        assert_eq!(common::strip_wip("Add the thing"), "Add the thing");
        assert_eq!(common::add_wip("Add the thing"), "WIP: Add the thing");
        assert_eq!(common::add_wip("WIP: Add the thing"), "WIP: Add the thing");
    }
}
