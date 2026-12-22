//! The `fjo issue` verbs.
//!
//! Split from the argument definitions so that the clap surface can be read in one screen and
//! reviewed against `docs/porcelain-conventions.md` without scrolling past request assembly.
//!
//! Two behaviours here are load-bearing and easy to regress:
//!
//! * **`list` sends `type=issues`.** `GET /repos/{o}/{r}/issues` returns pull requests as well
//!   as issues, so without it `fjo issue list` shows pull requests — and then
//!   `fjo issue close` on one of them mangles a pull request.
//! * **`edit` adds and removes labels through the label endpoints, never through the issue
//!   body.** `PUT /issues/{i}/labels` replaces the whole set, so an edit that used it would
//!   silently discard a label somebody else added between the read and the write.

use forgejo_client::fields;
use forgejo_client::query::{
    IssueGetCommentsQuery, IssueListBlocksQuery, IssueListIssueDependenciesQuery,
    IssueListIssuesQuery,
};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::ids::{CommentId, IssueIndex, LabelId};
use forgejo_model::{Comment, Issue, Label};
use futures::TryStreamExt;

use crate::args::{OpenClosed, UserArg, resolve_users};
use crate::cmd::support::render::Blank;
use crate::global::GlobalOpts;
use crate::output::escape;

use super::shared::{self, Cx, IssuePatch};
use super::{
    Args, Cmd, CommentArgs, CreateArgs, DeleteArgs, DependsArgs, DependsCmd, EditArgs, ListArgs,
    PinArgs, TargetArgs, ViewArgs,
};
use crate::cmd::support::editor::BodySource;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::interact::{Holds, Needed};
use crate::cmd::support::resolve::{IdFallback, Matching, Miss, pick};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Compare, SetEdit};

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // The field table depends on what the verb answers with, and `--json` discovery has to be
    // able to answer before anything is built. `comment` produces a Comment; everything that
    // produces output at all produces an Issue.
    let table = match &args.command {
        Cmd::Comment(_) => fields::FIELDS_COMMENT,
        Cmd::Create(_)
        | Cmd::List(_)
        | Cmd::View(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Edit(_)
        | Cmd::Delete(_)
        | Cmd::Pin(_)
        | Cmd::Unpin(_)
        | Cmd::Depends(_) => fields::FIELDS_ISSUE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };

    support::with_runtime(globals, async |rt| {
        let cx = &mut Cx::in_repo(rt, globals, emit)?;
        match &args.command {
            Cmd::Create(a) => create(cx, a).await,
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Close(a) => close(cx, &a.target, a.comment.as_deref()).await,
            Cmd::Reopen(a) => reopen(cx, a).await,
            Cmd::Comment(a) => comment(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Pin(a) => pin(cx, a).await,
            Cmd::Unpin(a) => unpin(cx, a).await,
            Cmd::Depends(DependsCmd::List(a)) => depends_list(cx, globals, a).await,
            Cmd::Depends(DependsCmd::Add(a)) => depends_write(cx, a, true).await,
            Cmd::Depends(DependsCmd::Remove(a)) => depends_write(cx, a, false).await,
        }
    })
}

// -------------------------------------------------------------------------------- create

/// What `issue create` decided to send, and what it saves on failure.
///
/// Serialisable so that a create that fails after the user typed a long body can be recovered
/// with `--recover`. Losing a paragraph of prose to a 502 is the single most annoying failure
/// an issue tracker CLI has.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct Draft {
    title: String,
    body: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<UserArg>,
    #[serde(default)]
    milestone: Option<String>,
}

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    let (mut draft, template) = compose(cx, a).await?;
    if a.web {
        if a.editor {
            edit_draft(cx, &mut draft)?;
        }
        return open_new_issue(cx, a, &draft, template.as_ref()).await;
    }
    if !a.editor {
        ensure_title(&mut draft)?;
    }
    // Looked up before the editor opens: a label that is not there must not cost the text.
    let option = create_option(cx, &draft).await?;
    if a.editor {
        edit_draft(cx, &mut draft)?;
    }
    let issue = match file_issue(cx, &mut draft, option).await {
        Ok(i) => i,
        // A dry run's withheld request is not a failure: there is no draft to rescue.
        Err(e) if forgejo_core::dry_run::withheld(&e) => return Err(e),
        Err(e) => {
            // Never swallow the server's reason; add the draft path and re-raise.
            let target = support::fs::Target::Fresh { prefix: "fjo-issue-draft", ext: "json" };
            if let Some(path) = support::drafts::save(target, &cx.host, cx.repo()?, &draft) {
                support::interact::delivered();
                let shown = path.display().to_string();
                let retry = recover(cx, &shown);
                support::warn(&match support::arrival(&e) {
                    None => format!(
                        "the issue was not created; your draft is at {shown} — retry with `{retry}`"
                    ),
                    Some(arrival) => format!(
                        "the issue {arrival}. Your draft is at {shown}, and `{retry}` sends it"
                    ),
                });
            }
            return Err(e);
        }
    };
    support::interact::delivered();
    emit_issue(cx, &issue, "Created")
}

/// What an issue's editor buffer is: its title, then its body.
const TITLED: Holds = Holds::TitleAndBody { title: Some("--title") };

/// Send `draft` with the rest of its request, looked up already.
async fn file_issue(
    cx: &Cx,
    draft: &mut Draft,
    option: forgejo_model::CreateIssueOption,
) -> Result<Issue> {
    ensure_title(draft)?;
    let body = forgejo_model::CreateIssueOption {
        title: draft.title.clone(),
        body: Some(draft.body.clone()),
        ..option
    };
    cx.api.issue().create_issue(cx.owner()?, cx.name()?, &body).await
}

/// Open the editor on `draft`: its title on the first line, so that `-t 'x' -e` opens on `x`
/// rather than on an empty buffer.
fn edit_draft(cx: &Cx, draft: &mut Draft) -> Result<()> {
    let seed = support::editor_seed(&draft.title, &draft.body);
    let text = cx.interact.edit(&seed, support::Ext::Markdown, TITLED)?;
    (draft.title, draft.body) = support::split_editor_text(&text).parts();
    Ok(())
}

/// The draft the flags describe, layered in order: a recovered draft, then a template, then the
/// body and title flags. The editor, and a prompt for a title still missing, come after it.
async fn compose(
    cx: &mut Cx,
    a: &CreateArgs,
) -> Result<(Draft, Option<forgejo_model::IssueTemplate>)> {
    // `--recover` first, so a template and explicit flags can still override the recovered
    // draft rather than being overridden by it.
    let mut draft = match &a.recover {
        Some(path) => recovered(cx, a, path)?,
        None => Draft {
            labels: a.label.clone(),
            assignees: a.assignee.clone(),
            milestone: a.milestone.clone(),
            ..Draft::default()
        },
    };

    let template = match &a.template {
        Some(name) => Some(pick_template(cx, name).await?),
        None => None,
    };
    // The page fills in a template by itself, its labels with it.
    if let Some(chosen) = template.clone().filter(|_| !a.web) {
        apply_template(&mut draft, chosen);
    }

    if let Some(body) = (BodySource {
        text: a.body.as_deref(),
        file: a.body_file.as_deref(),
        names: support::editor::BODY,
    })
    .read(&mut std::io::stdin())?
    {
        draft.body = body;
    }
    if let Some(title) = &a.title {
        draft.title = title.clone();
    }

    Ok((draft, template))
}

/// The draft saved at `path` by a failed create, with any label, assignee or milestone flag
/// given now taking precedence over the saved one.
fn recovered(cx: &Cx, a: &CreateArgs, path: &std::path::Path) -> Result<Draft> {
    let saved: Draft = support::drafts::load(path, &cx.host, cx.repo()?)?;
    Ok(Draft {
        labels: if a.label.is_empty() { saved.labels } else { a.label.clone() },
        assignees: if a.assignee.is_empty() { saved.assignees } else { a.assignee.clone() },
        milestone: a.milestone.clone().or(saved.milestone),
        title: saved.title,
        body: saved.body,
    })
}

/// Fill what the draft lacks from `template`, and add its labels to the draft's.
fn apply_template(draft: &mut Draft, template: forgejo_model::IssueTemplate) {
    if draft.title.is_empty() {
        draft.title = template.title;
    }
    if draft.body.is_empty() {
        draft.body = template.content;
    }
    for label in template.labels {
        if !draft.labels.iter().any(|l| crate::cmd::support::resolve::same_name_ci(l, &label)) {
            draft.labels.push(label);
        }
    }
}

/// Refuse a draft with no title, asking for one first where a prompt is allowed.
fn ensure_title(draft: &mut Draft) -> Result<()> {
    if !draft.title.trim().is_empty() {
        return Ok(());
    }
    if !support::may_prompt() {
        return Err(support::usage(
            "an issue needs a title; pass --title, or -e/--editor to write one (the first line \
             is the title)",
        ));
    }
    draft.title = support::interact::ask(Needed::Flag("--title"), "Title", None)?;
    if draft.title.trim().is_empty() {
        return Err(support::usage("an issue needs a title"));
    }
    Ok(())
}

/// The request body for `draft` but for its text, its names resolved to ids.
///
/// Named labels and a named milestone are resolved before anything is written, so a typo is a
/// validation error naming the labels that do exist rather than a half-created issue.
async fn create_option(cx: &Cx, draft: &Draft) -> Result<forgejo_model::CreateIssueOption> {
    // All three are read-only lookups that depend on nothing but the command line, so they run
    // at the same time. `join!` with a fixed unwrap order rather than `try_join!`, and that is a
    // correctness choice: today a bad label name always beats a bad milestone title because the
    // labels were looked up first, and `try_join!` returns the first error to *occur* — so
    // `-l nope -m nope` would report a different problem depending on which response the network
    // delivered first.
    let resolve_labels = support::resolve::label_ids(&cx.api, cx.repo()?, &draft.labels);
    let resolve_milestone = async {
        match &draft.milestone {
            Some(title) => {
                support::resolve::milestone_id(&cx.api, cx.repo()?, title, IdFallback::Refuse)
                    .await
                    .map(Some)
            }
            None => Ok(None),
        }
    };
    let resolve_assignees = resolve_users(&cx.api, &draft.assignees);
    let resolved = futures::join!(resolve_labels, resolve_milestone, resolve_assignees);
    let label_ids = resolved.0?;
    let milestone = resolved.1?;
    let assignees = resolved.2?;

    Ok(forgejo_model::CreateIssueOption {
        assignees: Some(assignees),
        labels: Some(label_ids.into_iter().map(LabelId::get).collect()),
        milestone: milestone.map(|m| m.get()),
        ..forgejo_model::CreateIssueOption::default()
    })
}

/// `fjo issue create --recover <draft>`, on this instance and repository and as this caller: the
/// draft holds the issue's text, and who files it is who ran the command.
fn recover(cx: &Cx, draft: &str) -> forgejo_core::error::render::Command {
    cx.command("issue create").flag_value("--recover", draft)
}

/// Open the page a new issue is written on, filled in as far as the page can be.
async fn open_new_issue(
    cx: &Cx,
    a: &CreateArgs,
    draft: &Draft,
    template: Option<&forgejo_model::IssueTemplate>,
) -> Result<()> {
    // A YAML template is a form of its own fields, and the page has nowhere to put a body.
    let form =
        template.is_some_and(|t| t.file_name.ends_with(".yaml") || t.file_name.ends_with(".yml"));
    let lost = form && !draft.body.is_empty();
    let body_given = a.body.is_some() || a.body_file.is_some() || a.editor;
    support::left_behind(
        "new issue page",
        &[
            ("--label", !draft.labels.is_empty()),
            ("--assignee", !draft.assignees.is_empty()),
            ("--body", lost && a.body.is_some()),
            ("--body-file", lost && a.body_file.is_some()),
            ("--editor", lost && a.editor),
            ("the body from --recover", lost && !body_given),
        ],
    );
    let milestone = match &draft.milestone {
        Some(title) => {
            let (repo, ids) = (cx.repo()?, IdFallback::Refuse);
            Some(support::resolve::milestone_id(&cx.api, repo, title, ids).await?.to_string())
        }
        None => None,
    };
    let prefill: Vec<(&str, &str)> = [
        ("template", template.map_or("", |t| t.file_name.as_str())),
        ("title", draft.title.as_str()),
        ("body", if form { "" } else { draft.body.as_str() }),
        ("milestone", milestone.as_deref().unwrap_or_default()),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .collect();
    cx.interact.open(&cx.web.clone().repo(cx.repo()?)?.path("issues/new").query(&prefill))
}

async fn pick_template(cx: &Cx, name: &str) -> Result<forgejo_model::IssueTemplate> {
    let templates = cx.api.repo().get_issue_templates(cx.owner()?, cx.name()?).await?;
    // By the name the web UI shows, else by file name (`bug.md`).
    let by = |key: fn(&forgejo_model::IssueTemplate) -> &str| {
        pick(&templates, name, key, Matching::IgnoreCase)
    };
    let hit = by(|t| t.name.as_str()).or_else(|miss| match miss {
        Miss::None { .. } => by(|t| t.file_name.as_str()),
        ambiguous @ Miss::Ambiguous { .. } => Err(ambiguous),
    });
    match hit {
        Ok(t) => Ok(t.clone()),
        Err(Miss::None { .. }) => {
            let mut names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            Err(support::usage(format!(
                "{} has no issue template called {name:?}; it has: {}",
                cx.repo()?,
                if names.is_empty() { "none".to_owned() } else { names.join(", ") }
            )))
        }
        Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
            "{} has {} issue templates called {name:?} ({}); pass the file name of one",
            cx.repo()?,
            hits.len(),
            hits.iter().map(|t| t.file_name.as_str()).collect::<Vec<_>>().join(", ")
        ))),
    }
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    if a.web {
        let filters = support::ListPage {
            state: a.state.as_query(),
            search: a.search.as_deref(),
            labels: &a.label,
            milestone: a.milestone.as_deref(),
            author: a.author.as_ref(),
            assignee: a.assignee.as_ref(),
        };
        let url = cx
            .web
            .clone()
            .repo(cx.repo()?)?
            .segment("issues")?
            .query(&filters.query(&cx.api, cx.repo()?).await?);
        return cx.interact.open(&url);
    }

    // `type=issues`: this endpoint answers with pull requests too, and a pull request that
    // arrives in `fjo issue list` is one `fjo issue close` away from real damage.
    let mut query =
        IssueListIssuesQuery::default().with_state(a.state.as_query()).with_type("issues");
    if !a.label.is_empty() {
        query = query.with_labels(&a.label.join(","));
    }
    if let Some(m) = &a.milestone {
        // The API takes names and falls back to ids, so a title goes straight through — and
        // unlike `create`, a missing milestone here means "no matches", not an error.
        query = query.with_milestones(m);
    }
    if let Some(user) = &a.assignee {
        query = query.with_assigned_by(&user.resolve(&cx.api).await?);
    }
    if let Some(user) = &a.author {
        query = query.with_created_by(&user.resolve(&cx.api).await?);
    }
    if let Some(q) = &a.search {
        query = query.with_q(q);
    }

    let support::Fetched { items: issues, total, window } = {
        let (owner, name, ops) = (cx.owner()?, cx.name()?, cx.api.issue());
        support::fetch(
            globals,
            support::Window::new(globals),
            ops.list_issues(owner, name, &query),
            |p| ops.list_issues_page(owner, name, &query, p),
        )
        .await?
    };
    cx.trace(&format!("{} issue(s) after a cap of {}", issues.len(), window.cap()));

    if cx.emit.machine() {
        return cx.emit.json(&issues);
    }
    let repo = cx.repo()?.clone();
    if issues.is_empty() {
        let otherwise = format!("no {} issues in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(issues.len() as u64);
    let noun = format!("{} issue{} in {repo}", a.state.as_query(), support::plural_s(n));
    let term = *cx.emit.term();
    // Still exit 0, with an empty table: emptiness is not an error.
    cx.emit.one(&issues, |table| {
        if issues.is_empty() {
            return;
        }
        table.headers(["NUMBER", "STATE", "TITLE", "LABELS", "UPDATED"]);
        for issue in &issues {
            table.row([
                format!("#{}", issue.number),
                issue.state.to_string(),
                issue.title.clone(),
                issue
                    .labels
                    .iter()
                    .map(|l| support::render::label_chip(&term, l))
                    .collect::<Vec<_>>()
                    .join(", "),
                support::render::ago(issue.updated_at.as_ref(), Blank::EmDash),
            ]);
        }
        table.banner(support::banner(issues.len(), total, &noun));
    })
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    // The comments are a second read of the same index, independent of the issue itself, so the
    // two overlap into one round trip's worth of waiting instead of two.
    //
    // Gated on all three flags, not just `-c`: `--web` returns below without rendering anything
    // and `--json` emits the issue alone, so fetching comments for either would buy a slowdown
    // for output nobody reads. That is the guard `fjo pr view` was missing.
    let (issue, comments) = if a.comments && !a.web && !cx.emit.machine() {
        let both = futures::join!(
            shared::get_issue(cx, a.target.number),
            all_comments(cx, a.target.number)
        );
        // Unwrapped in the order the two requests used to run in, rather than through
        // `try_join!`: an issue that 404s must still report the issue's error and not whichever
        // arm the network happened to fail first.
        (both.0?, both.1?)
    } else {
        (shared::get_issue(cx, a.target.number).await?, Vec::new())
    };
    if a.web {
        return cx.interact.open(&support::WebUrl::from_server(&issue.html_url));
    }
    if cx.emit.machine() {
        return cx.emit.json(&issue);
    }
    let issue = escape::shown(cx.emit.term(), issue)?;
    let comments = escape::shown(cx.emit.term(), comments)?;
    cx.emit.one_text(&issue, |term| view_text(term, &issue, a.comments.then_some(&comments[..])))
}

/// `issue view`'s human form, with the comments when `-c` asked for them.
fn view_text(term: &crate::output::Term, issue: &Issue, comments: Option<&[Comment]>) -> String {
    let mut text = String::new();
    text.push_str(&format!("{} #{}\n", issue.title, issue.number));
    // Assembled as facts and joined, so a server that omits `created_at` yields
    // "open • opened by alice • 1 comment" rather than "opened —".
    let mut facts = Vec::from([issue.state.to_string()]);
    facts.push(match (&issue.user, issue.created_at.filter(|t| !t.is_unset())) {
        (Some(u), Some(t)) => {
            format!("opened by {} {}", u.login, support::render::ago(Some(&t), Blank::EmDash))
        }
        (Some(u), None) => format!("opened by {}", u.login),
        (None, Some(t)) => format!("opened {}", support::render::ago(Some(&t), Blank::EmDash)),
        (None, None) => "opened".to_owned(),
    });
    facts.push(format!("{} comment{}", issue.comments, if issue.comments == 1 { "" } else { "s" }));
    text.push_str(&format!("{}\n", facts.join(" • ")));
    if !issue.labels.is_empty() {
        let labels: Vec<String> =
            issue.labels.iter().map(|l| support::render::label_chip(term, l)).collect();
        text.push_str(&format!("Labels: {}\n", labels.join(", ")));
    }
    if let Some(m) = &issue.milestone {
        text.push_str(&format!("Milestone: {}\n", m.title));
    }
    if !issue.assignees.is_empty() {
        let who: Vec<&str> = issue.assignees.iter().map(|u| u.login.as_str()).collect();
        text.push_str(&format!("Assignees: {}\n", who.join(", ")));
    }
    if let Some(due) = issue.due_date.filter(|t| !t.is_unset()) {
        text.push_str(&format!("Due: {}\n", support::render::date(Some(&due), Blank::EmDash)));
    }
    if issue.pin_order > 0 {
        text.push_str(&format!("Pinned at position {}\n", issue.pin_order));
    }
    text.push('\n');
    if issue.body.trim().is_empty() {
        text.push_str("No description provided.\n");
    } else {
        text.push_str(&support::render::markdown(term, &issue.body));
    }

    if let Some(comments) = comments {
        for c in comments {
            text.push_str(&format!(
                "\n─── {} commented {} (comment {})\n",
                c.user.as_ref().map(|u| u.login.as_str()).unwrap_or("someone"),
                support::render::ago(c.created_at.as_ref(), Blank::EmDash),
                c.id
            ));
            text.push_str(&support::render::markdown(term, &c.body));
        }
        if comments.is_empty() {
            text.push_str("\nNo comments.\n");
        }
    }

    text.push_str(&format!("\n{}\n", issue.html_url));
    text
}

async fn all_comments(cx: &Cx, index: IssueIndex) -> Result<Vec<Comment>> {
    let q = IssueGetCommentsQuery::default();
    // A single-page endpoint in the specification, so no walk to do.
    cx.api.issue().get_comments(cx.owner()?, cx.name()?, index.get(), &q).await
}

// ------------------------------------------------------------------- close, reopen, delete

async fn close(cx: &mut Cx, target: &TargetArgs, comment_text: Option<&str>) -> Result<()> {
    let plan = numbered(&target.number).await?;
    plan.run(async |index| {
        let mut steps = Steps::default();
        // The comment goes first: closing and *then* failing to explain why is the worse order.
        if let Some(text) = comment_text {
            let body = forgejo_model::CreateIssueCommentOption {
                body: text.to_owned(),
                ..forgejo_model::CreateIssueCommentOption::default()
            };
            cx.api.issue().create_comment(cx.owner()?, cx.name()?, index.get(), &body).await?;
            steps.done(format!("the comment was added to #{index}"));
        }
        let patch = IssuePatch { state: Some(OpenClosed::Closed), ..IssuePatch::default() };
        let issue = shared::patch_issue(cx, index, &patch).await.map_err(|e| {
            let retry = cx.command("issue close").operand(&index.to_string());
            steps.failed(format!("close #{index}"), e, [retry.into()])
        })?;
        emit_issue(cx, &issue, "Closed")
    })
    .await
}

async fn reopen(cx: &mut Cx, a: &TargetArgs) -> Result<()> {
    let plan = numbered(&a.number).await?;
    plan.run(async |index| {
        let patch = IssuePatch { state: Some(OpenClosed::Open), ..IssuePatch::default() };
        let issue = shared::patch_issue(cx, index, &patch).await?;
        emit_issue(cx, &issue, "Reopened")
    })
    .await
}

/// The plan for a state change. An issue number needs no lookup to be acted on: the write is
/// what finds a missing one, so the request sequence stays one `PATCH` per issue.
async fn numbered(number: &IssueIndex) -> Result<Plan<IssueIndex>> {
    Plan::resolve(std::slice::from_ref(number), async |n: &IssueIndex| Ok(*n), |n| *n).await
}

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = Plan::resolve(
        std::slice::from_ref(&a.target.number),
        async |n: &IssueIndex| shared::get_issue(cx, *n).await,
        |issue| issue.number,
    )
    .await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |issue| {
        format!("Delete issue #{} ({}) from {repo}", issue.number, issue.title)
    })?;
    plan.run(async |issue| {
        cx.api.issue().delete(cx.owner()?, cx.name()?, issue.number.get()).await?;
        cx.emit.one_text(&issue, |_| format!("Deleted issue #{} ({})\n", issue.number, issue.title))
    })
    .await
}

// -------------------------------------------------------------------------------- comment

async fn comment(cx: &mut Cx, a: &CommentArgs) -> Result<()> {
    if a.web {
        support::left_behind(
            "issue page",
            &[
                ("--body", a.body.is_some()),
                ("--body-file", a.body_file.is_some()),
                ("--editor", a.editor),
                ("--edit", a.edit.is_some()),
            ],
        );
        let issue = shared::get_issue(cx, a.target.number).await?;
        return cx.interact.open(&support::WebUrl::from_server(&issue.html_url));
    }

    let flags = BodySource {
        text: a.body.as_deref(),
        file: a.body_file.as_deref(),
        names: support::editor::BODY,
    };
    let mut body = flags.read(&mut std::io::stdin())?.unwrap_or_default();

    // Editing prefills the editor with what is there now, so `--edit <id> -e` is an amend
    // rather than a blind overwrite.
    if a.editor {
        let seed = match a.edit {
            Some(id) => existing_comment(cx, id).await?.body,
            None => body.clone(),
        };
        body = cx.interact.edit(&seed, support::Ext::Markdown, Holds::Body)?;
    }
    if body.trim().is_empty() {
        if !support::may_prompt() {
            return Err(support::usage(
                "a comment needs a body; pass -b/--body, -F/--body-file, or -e/--editor",
            ));
        }
        body = support::interact::ask(Needed::Flag("--body"), "Comment", None)?;
        if body.trim().is_empty() {
            return Err(support::usage("a comment needs a body"));
        }
    }

    let comment = match a.edit {
        // A comment id, **not** an issue index: this is `/issues/comments/{id}`, a different
        // route from `/issues/{index}`. Passing one where the other belongs edits a real
        // comment on some other issue.
        Some(id) => {
            let option = forgejo_model::EditIssueCommentOption {
                body,
                ..forgejo_model::EditIssueCommentOption::default()
            };
            cx.api.issue().edit_comment(cx.owner()?, cx.name()?, id.get(), &option).await?
        }
        None => {
            let option = forgejo_model::CreateIssueCommentOption {
                body,
                ..forgejo_model::CreateIssueCommentOption::default()
            };
            cx.api
                .issue()
                .create_comment(cx.owner()?, cx.name()?, a.target.number.get(), &option)
                .await?
        }
    };
    support::interact::delivered();

    cx.emit.one_text(&comment, |_| format!("{}\n", comment.html_url))
}

async fn existing_comment(cx: &Cx, id: CommentId) -> Result<Comment> {
    cx.api.issue().get_comment(cx.owner()?, cx.name()?, id.get()).await
}

// ----------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let (issue, notes) = apply_edit(cx, a).await?;
    for note in &notes {
        support::note(&cx.term, note);
    }
    emit_issue(cx, &issue, "Updated")
}

/// The edit `a` asks for, written, and the issue as it is now with the notes about the edit (a
/// `--remove-label` naming a label that is not attached). The notes come back only once the last
/// write has gone through, so a failed edit never prints a note about a change it did not make.
async fn apply_edit(cx: &mut Cx, a: &EditArgs) -> Result<(Issue, Vec<String>)> {
    let assignees = validate_edit(a)?;

    // Read up front when a flag will need it, so a missing issue is reported before stdin or
    // an editor is consumed; the flags below then take the copy already read.
    let mut current = Current::of(a.target.number);
    if a.editor || !assignees.is_empty() {
        current.get(cx).await?;
    }

    // Everything the flags name is looked up before the text is read, so that no mistake in them
    // costs what is typed in the editor.
    let mut patch = IssuePatch::default();
    if let Some(title) = &a.milestone {
        patch.milestone = Some(
            support::resolve::milestone_id(&cx.api, cx.repo()?, title, IdFallback::Refuse)
                .await?
                .get(),
        );
    }
    if a.remove_milestone {
        // 0 is Forgejo's "no milestone". It is only ever sent when asked for, which is the
        // whole reason this body is a sparse patch.
        patch.milestone = Some(0);
    }

    if !assignees.is_empty() {
        patch.assignees = Some(edited_assignees(cx, &assignees, &mut current).await?);
    }

    let labels = plan_labels(cx, a, &mut current).await?;
    edit_text(cx, a, &mut current, &mut patch).await?;

    let mut steps = Steps::default();
    edit_labels(cx, a, &labels, &patch, &mut steps).await?;

    let number = a.target.number;
    let issue = if patch.is_empty() {
        shared::get_issue(cx, number).await.map_err(|e| {
            let retry = cx.command("issue view").operand(&number.to_string());
            steps.failed(format!("read #{number} back"), e, [retry.into()])
        })?
    } else {
        let issue = shared::patch_issue(cx, number, &patch).await.map_err(|e| {
            let retry = steps.reports(&e).then(|| rest_of_edit(cx, a, &[], &patch).into());
            steps.failed(format!("make the other changes to #{number}"), e, retry)
        })?;
        support::interact::delivered();
        steps.done(format!("the other changes were made to #{number}"));
        issue
    };
    let detached = &labels.change.remove;
    Ok((detach_missed(cx, number, issue, detached, &mut steps).await?, labels.notes))
}

/// `label` coming off, as the [`Steps`] of an edit name it.
fn label_removed(label: &Label) -> String {
    format!("label {} was removed", label.name)
}

/// The command that does what is left of the edit `a` once its new labels are on: take `labels`
/// off, and make the changes of `patch`. A body that is in no file and does not fit on the
/// command line (it came from the editor or a pipe, or has several lines) is saved in one.
fn rest_of_edit(cx: &Cx, a: &EditArgs, labels: &[Label], patch: &IssuePatch) -> Command {
    let mut cmd = cx.command("issue edit").operand(&a.target.number.to_string());
    for label in labels {
        cmd = cmd.flag_value("--remove-label", &label.name);
    }
    if let Some(title) = &patch.title {
        cmd = cmd.flag_value("--title", title);
    }
    if let Some(body) = &patch.body {
        let file = a.body_file.as_deref().filter(|f| *f != "-" && !a.editor);
        cmd = match file {
            Some(file) => cmd.flag_value("--body-file", file),
            None if a.body.is_some() && !a.editor && !body.contains('\n') => {
                cmd.flag_value("--body", body)
            }
            None => match support::interact::save_body(body, support::Ext::Markdown) {
                Some(saved) => {
                    support::interact::delivered();
                    cmd.flag_value("--body-file", &saved)
                }
                // Long, but whole.
                None => cmd.flag_value("--body", body),
            },
        };
    }
    if let Some(title) = &a.milestone {
        cmd = cmd.flag_value("--milestone", title);
    }
    if a.remove_milestone {
        cmd = cmd.flag("--remove-milestone");
    }
    for user in &a.add_assignee {
        cmd = cmd.flag_value("--add-assignee", user.as_ref());
    }
    for user in &a.remove_assignee {
        cmd = cmd.flag_value("--remove-assignee", user.as_ref());
    }
    cmd
}

/// Refuse an `edit` that names nothing to change, or one value on both sides of a set, and
/// answer its assignee edit.
fn validate_edit(a: &EditArgs) -> Result<SetEdit<'_, UserArg>> {
    let labels = SetEdit::new(&a.add_label, &a.remove_label);
    let assignees = SetEdit::new(&a.add_assignee, &a.remove_assignee);
    labels.validate("label", Compare::IgnoreCase)?;
    assignees.validate("assignee", Compare::IgnoreCase)?;
    let nothing = a.title.is_none()
        && a.body.is_none()
        && a.body_file.is_none()
        && !a.editor
        && labels.is_empty()
        && assignees.is_empty()
        && a.milestone.is_none()
        && !a.remove_milestone;
    if nothing {
        return Err(support::usage(
            "nothing to change; pass --title, -b/--body, -e/--editor, --add-label, \
             --remove-label, --add-assignee, --remove-assignee, -m/--milestone or \
             --remove-milestone",
        ));
    }
    Ok(assignees)
}

/// The title and body `edit` sends: from the flags, then from the editor seeded with them.
async fn edit_text(
    cx: &mut Cx,
    a: &EditArgs,
    current: &mut Current,
    patch: &mut IssuePatch,
) -> Result<()> {
    if let Some(title) = &a.title {
        patch.title = Some(title.clone());
    }
    let flags = BodySource {
        text: a.body.as_deref(),
        file: a.body_file.as_deref(),
        names: support::editor::BODY,
    };
    if let Some(body) = flags.read(&mut std::io::stdin())? {
        patch.body = Some(body);
    }
    if a.editor {
        let issue = current.get(cx).await?;
        let seed = support::editor_seed(
            patch.title.as_deref().unwrap_or(&issue.title),
            patch.body.as_deref().unwrap_or(&issue.body),
        );
        let (title, body) =
            support::split_editor_text(&cx.interact.edit(&seed, support::Ext::Markdown, TITLED)?)
                .edited()?;
        patch.title = Some(title);
        patch.body = Some(body);
    }
    Ok(())
}

/// The whole assignee set after `assignees` is applied to the issue's current one.
///
/// Assignees are a replace-only field on the API, so "add one" has to read first. This is the
/// one place `edit` is racy, and it is racy because the endpoint offers nothing better.
async fn edited_assignees(
    cx: &Cx,
    assignees: &SetEdit<'_, UserArg>,
    current: &mut Current,
) -> Result<Vec<String>> {
    let issue = current.get(cx).await?;
    let add = resolve_users(&cx.api, assignees.add).await?;
    let remove = resolve_users(&cx.api, assignees.remove).await?;
    // Again once `@me` is a login, since `@me` and your own login are one assignee.
    let resolved = SetEdit::new(&add, &remove);
    resolved.validate("assignee", Compare::IgnoreCase)?;
    let who = issue.assignees.iter().map(|u| u.login.clone()).collect();
    Ok(resolved.apply(who, Compare::IgnoreCase))
}

/// Resolve the labels `a` adds and removes. Every name is resolved before the first write, so a
/// typo in the second name changes nothing.
async fn plan_labels(cx: &Cx, a: &EditArgs, current: &mut Current) -> Result<LabelEdit> {
    let labels = SetEdit::new(&a.add_label, &a.remove_label);
    if labels.is_empty() {
        return Ok(LabelEdit::default());
    }
    let attached = current.get(cx).await?.labels.clone();
    let (change, notes) =
        support::resolve::plan_label_change(&cx.api, cx.repo()?, &attached, labels).await?;
    let removing = attached.iter().filter(|l| change.remove.contains(&l.id)).cloned().collect();
    Ok(LabelEdit { change, attached, removing, notes })
}

/// Make the change of `labels` through the label endpoints. `PUT /labels` would replace the set,
/// which is exactly the silent data loss `--add-label` exists to avoid.
///
/// What goes through is recorded in `steps`; `patch` is the rest of the edit, for the command
/// that finishes it when a removal fails.
async fn edit_labels(
    cx: &Cx,
    a: &EditArgs,
    labels: &LabelEdit,
    patch: &IssuePatch,
    steps: &mut Steps,
) -> Result<()> {
    if !labels.change.add.is_empty() {
        shared::add_labels(cx, a.target.number, &labels.change.add).await?;
        steps.done(format!("the new labels were added to #{}", a.target.number));
    }
    for (i, label) in labels.removing.iter().enumerate() {
        shared::detach_label(cx, a.target.number, label, &labels.attached).await.map_err(|e| {
            let left = &labels.removing[i..];
            let retry = steps.reports(&e).then(|| rest_of_edit(cx, a, left, patch).into());
            steps.failed(format!("remove label {}", label.name), e, retry)
        })?;
        steps.done(label_removed(label));
    }
    Ok(())
}

/// The label part of an edit, planned.
#[derive(Debug, Default)]
struct LabelEdit {
    change: support::resolve::LabelChange,
    /// Every label on the issue before the edit.
    attached: Vec<Label>,
    /// Those of them to take off.
    removing: Vec<Label>,
    /// Notes about the edit, for the caller to print once its last write has gone through.
    notes: Vec<String>,
}

/// Take off by id what is left on `issue` of the labels `detached` by name: the name went to
/// another label called that, which the issue does not carry. Answers the issue as it then is,
/// or the refusal of a label that no request takes off.
async fn detach_missed(
    cx: &Cx,
    index: IssueIndex,
    issue: Issue,
    detached: &[LabelId],
    steps: &mut Steps,
) -> Result<Issue> {
    let left = |issue: &Issue| -> Vec<forgejo_model::Label> {
        issue.labels.iter().filter(|l| detached.contains(&l.id)).cloned().collect()
    };
    let missed = left(&issue);
    if missed.is_empty() {
        return Ok(issue);
    }
    for label in &missed {
        steps.not_done(&label_removed(label));
    }
    let failed = |steps: &mut Steps, label: &Label, e: Error| {
        steps.failed(format!("remove label {}", label.name), e, [])
    };
    for label in &missed {
        match shared::detach_label_by_id(cx, index, label).await {
            Ok(true) => steps.done(label_removed(label)),
            Ok(false) => {
                let e = shared::still_attached(cx, index, label);
                return Err(failed(steps, label, e));
            }
            Err(e) => return Err(failed(steps, label, e)),
        }
    }
    let issue = shared::get_issue(cx, index).await.map_err(|e| {
        let retry = cx.command("issue view").operand(&index.to_string());
        steps.failed(format!("read #{index} back"), e, [retry.into()])
    })?;
    match left(&issue).first() {
        Some(label) => {
            steps.not_done(&label_removed(label));
            Err(failed(steps, label, shared::still_attached(cx, index, label)))
        }
        None => Ok(issue),
    }
}

/// The issue as the server has it now, read at most once and only when a flag needs it.
struct Current {
    number: IssueIndex,
    issue: Option<Issue>,
}

impl Current {
    fn of(number: IssueIndex) -> Self {
        Self { number, issue: None }
    }

    /// The issue, read on the first call and remembered for the rest.
    async fn get(&mut self, cx: &Cx) -> Result<&Issue> {
        let issue = match self.issue.take() {
            Some(issue) => issue,
            None => shared::get_issue(cx, self.number).await?,
        };
        Ok(self.issue.insert(issue))
    }
}

// ------------------------------------------------------------------------------ pin, unpin

async fn pin(cx: &mut Cx, a: &PinArgs) -> Result<()> {
    // Validated before anything is sent, for the reason `create` gives above: a `--position 0`
    // checked *after* the pin left the issue pinned and the command exiting 2 with
    // "--position counts from 1", which every user reads as "nothing happened".
    if let Some(position) = a.position
        && position < 1
    {
        return Err(support::usage("--position counts from 1"));
    }

    // Pinning something already pinned is a 400 from Forgejo, and `fjo issue pin 42
    // --position 1` on an already-pinned issue is a completely reasonable thing to type. One
    // read makes it work instead of failing on the first of two calls.
    let issue = shared::get_issue(cx, a.target.number).await?;
    let mut steps = Steps::default();
    let number = a.target.number;
    let mut wrote = false;
    if issue.pin_order == 0 {
        cx.api.issue().pin_issue(cx.owner()?, cx.name()?, number.get()).await?;
        steps.done(format!("#{number} was pinned"));
        wrote = true;
    } else {
        cx.trace(&format!("#{} is already pinned at {}", issue.number, issue.pin_order));
    }
    if let Some(position) = a.position {
        cx.api
            .issue()
            .move_issue_pin(cx.owner()?, cx.name()?, number.get(), position)
            .await
            .map_err(|e| {
                // It is pinned by now, so this only moves it.
                let retry = cx.command("issue pin").operand(&number.to_string());
                let retry = retry.flag_value("--position", &position.to_string());
                steps.failed(format!("move the pin to position {position}"), e, [retry.into()])
            })?;
        steps.done(format!("the pin of #{number} was moved to position {position}"));
        wrote = true;
    }
    // `pin_issue` and `move_issue_pin` both answer with no body, so a `pin_order` that reflects
    // the write has to come from a fresh read. When nothing was written — an issue that was
    // already pinned and no `--position` to move it to — the issue already in hand *is* the
    // current one, and re-reading it is a round trip that can only answer with what we have.
    let issue = if wrote {
        shared::get_issue(cx, number).await.map_err(|e| {
            let retry = cx.command("issue view").operand(&number.to_string());
            steps.failed(format!("read #{number} back"), e, [retry.into()])
        })?
    } else {
        issue
    };
    emit_issue(cx, &issue, "Pinned")
}

async fn unpin(cx: &mut Cx, a: &TargetArgs) -> Result<()> {
    cx.api.issue().unpin_issue(cx.owner()?, cx.name()?, a.number.get()).await?;
    if cx.emit.machine() {
        // Unpinning answers with no body, so the document comes from a fresh read.
        let mut steps = Steps::default();
        steps.done(format!("#{} was unpinned", a.number));
        let issue = shared::get_issue(cx, a.number).await.map_err(|e| {
            let retry = cx.command("issue view").operand(&a.number.to_string());
            steps.failed(format!("read #{} back", a.number), e, [retry.into()])
        })?;
        return cx.emit.json(&issue);
    }
    cx.emit.text(&format!("Unpinned issue #{}\n", a.number))
}

// ------------------------------------------------------------------------- dependencies

/// Which of Forgejo's two dependency endpoints a flag means.
///
/// `/issues/{i}/dependencies` holds the issues that must be finished **before** `i`;
/// `/issues/{i}/blocks` holds the ones that are waiting **on** `i`. Naming them after the
/// endpoints would leave every reader guessing, so the flags are `--blocked-by` and `--blocks`.
async fn depends_write(cx: &mut Cx, a: &DependsArgs, add: bool) -> Result<()> {
    let slug = cx.repo()?.clone();
    let (other, blocked_by) = match (a.blocked_by, a.blocks) {
        (Some(n), None) => (n, true),
        (None, Some(n)) => (n, false),
        // clap's ArgGroup makes both and neither unreachable; a panic here would be a crash on
        // a command line, so it is an error instead.
        _ => return Err(support::usage("pass exactly one of --blocked-by or --blocks")),
    };
    if other == a.target.number {
        return Err(support::usage("an issue cannot depend on itself"));
    }

    let meta = forgejo_model::IssueMeta {
        index: other.get(),
        owner: slug.owner.clone(),
        repo: slug.name.clone(),
    };
    let index = a.target.number.get();
    let issue = match (add, blocked_by) {
        (true, true) => {
            cx.api.issue().create_issue_dependencies(&slug.owner, &slug.name, index, &meta).await?
        }
        (false, true) => {
            cx.api.issue().remove_issue_dependencies(&slug.owner, &slug.name, index, &meta).await?
        }
        (true, false) => {
            cx.api.issue().create_issue_blocking(&slug.owner, &slug.name, index, &meta).await?
        }
        (false, false) => {
            cx.api.issue().remove_issue_blocking(&slug.owner, &slug.name, index, &meta).await?
        }
    };

    // Spelled out per case rather than assembled from fragments: "#42 is now blocks #9" is
    // what fragment-joining produces, and a sentence a user cannot parse is not a confirmation.
    let this = a.target.number;
    cx.emit.one_text(&issue, |_| match (add, blocked_by) {
        (true, true) => format!("#{this} is now blocked by #{other}\n"),
        (false, true) => format!("#{this} is no longer blocked by #{other}\n"),
        (true, false) => format!("#{this} now blocks #{other}\n"),
        (false, false) => format!("#{this} no longer blocks #{other}\n"),
    })
}

async fn depends_list(cx: &mut Cx, globals: &GlobalOpts, a: &TargetArgs) -> Result<()> {
    let index = a.number.get();
    // `/dependencies` and `/blocks` are two independent collections, both keyed by an index that
    // is known before either starts, so they are walked at the same time rather than one after
    // the other.
    let walk_blockers = async {
        let q = IssueListIssueDependenciesQuery::default();
        let out: Vec<Issue> = cx
            .api
            .issue()
            .list_issue_dependencies(cx.owner()?, cx.name()?, index, &q)
            .try_collect()
            .await?;
        Ok::<_, Error>(out)
    };
    let walk_blocked = async {
        let q = IssueListBlocksQuery::default();
        let out: Vec<Issue> =
            cx.api.issue().list_blocks(cx.owner()?, cx.name()?, index, &q).try_collect().await?;
        Ok::<_, Error>(out)
    };
    // `join!` and a fixed unwrap order, not `try_join!`: on a repository where both walks fail
    // `try_join!` reports whichever request lost the race, so the message would change between
    // runs. This reports the blockers' error — the one the serial version always reported.
    let (blockers, blocked) = futures::join!(walk_blockers, walk_blocked);
    // One list, blockers first, so that `--limit` and `--page` count the same rows in the table
    // and in the JSON.
    let mut rows: Vec<(Dependency, Issue)> = blockers?
        .into_iter()
        .map(|i| (Dependency::BlockedBy, i))
        .chain(blocked?.into_iter().map(|i| (Dependency::Blocks, i)))
        .collect();
    let total = rows.len() as u64;
    let window = support::Window::whole(globals);
    window.apply_vec(&mut rows);

    // One array, each item tagged with its direction, so `--jq` can split them. Two separate
    // documents would make `--json` on this command mean something different from `--json` on
    // every other list.
    let mut items: Vec<serde_json::Value> = Vec::new();
    for (direction, issue) in &rows {
        let mut value = support::to_value(issue)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("dependency".to_owned(), serde_json::Value::from(direction.key()));
        }
        items.push(value);
    }

    if rows.is_empty() && !cx.emit.machine() {
        let otherwise = format!("#{} has no dependencies", a.number);
        support::note(&cx.term, &window.empty_note(Some(total), otherwise));
    }
    cx.emit.value(serde_json::Value::Array(items), |table| {
        if rows.is_empty() {
            return;
        }
        table.headers(["DIRECTION", "NUMBER", "STATE", "TITLE"]);
        for (direction, issue) in &rows {
            table.row([
                direction.words().to_owned(),
                format!("#{}", issue.number),
                issue.state.to_string(),
                issue.title.clone(),
            ]);
        }
        table.banner(format!("Dependencies of #{}", a.number));
    })
}

/// Which way a dependency points from the issue asked about.
#[derive(Debug, Clone, Copy)]
enum Dependency {
    BlockedBy,
    Blocks,
}

impl Dependency {
    /// Its value in the JSON's `dependency` field.
    fn key(self) -> &'static str {
        match self {
            Self::BlockedBy => "blocked_by",
            Self::Blocks => "blocks",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::BlockedBy => "blocked by",
            Self::Blocks => "blocks",
        }
    }
}

// -------------------------------------------------------------------------------- output

/// One issue, rendered the way every mutating verb renders it: JSON when asked, otherwise the
/// line a human wants — what happened, and the URL to look at.
fn emit_issue(cx: &mut Cx, issue: &Issue, verb: &str) -> Result<()> {
    cx.emit.one_text(issue, |_| {
        format!("{verb} issue #{} ({})\n{}\n", issue.number, issue.title, issue.html_url)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::StateFilter;
    use crate::cmd::issue::TargetArgs;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoSlug;
    use std::sync::Arc;

    /// An `http::Method` without naming the type.
    ///
    /// `http` is not a direct dependency of `fjo` — `forgejo_core::http` re-exports what the
    /// binary needs and deliberately not `Method`, which appears only in `FakeTransport`'s test
    /// API. A macro sidesteps the missing name: the literal is parsed into whatever the
    /// parameter wants. A `fn` would have to declare a return type, and there is none to write.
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
        Cx::for_test(api, Some(slug()), term, globals, fields::FIELDS_ISSUE, buf)
    }

    /// Bug this prevents: the `--recover` retry printed without the repository and the `--login`
    /// and `--sudo` the failed create ran with, so pasted it filed the issue somewhere else, or as
    /// the default account.
    #[test]
    fn the_recover_retry_files_the_issue_as_the_caller() {
        let globals = GlobalOpts {
            login: Some("ops".into()),
            sudo: Some("bob".into()),
            ..GlobalOpts::default()
        };
        let buf = Buffer::default();
        let cx = cx(Arc::new(testing::transport()), &buf, &globals, Term::piped());
        assert_eq!(
            recover(&cx, "/tmp/d.json").to_string(),
            "fjo issue create -R perf3ct/fjo --login ops --sudo bob --recover /tmp/d.json"
        );
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    /// Issue #42, with its timestamps a fixed distance *behind now* rather than at a fixed
    /// date.
    ///
    /// `timeago` is relative, so a fixture with an absolute `created_at` would render
    /// "about 11 days ago" today and "about 12 days ago" tomorrow — every snapshot below would
    /// expire on its own. Two hours ago always renders as "about 2 hours ago".
    ///
    /// `r##` rather than `r#`: the body contains `"#`, which would close a single-hash raw
    /// string in the middle of the JSON.
    fn issue_42() -> String {
        let ago =
            |hours: i64| (jiff::Timestamp::now() - jiff::Span::new().hours(hours)).to_string();
        format!(
            r##"{{
        "id": 918273, "number": 42, "title": "It broke", "state": "open",
        "body": "# Steps\n\n- one\n- two\n",
        "html_url": "https://git.example.org/perf3ct/fjo/issues/42",
        "created_at": "{}", "updated_at": "{}",
        "comments": 1, "pin_order": 0,
        "user": {{"login": "alice"}},
        "labels": [{{"id": 4, "name": "bug", "color": "e11d21"}}],
        "milestone": {{"id": 7, "title": "1.0"}},
        "assignees": [{{"login": "bob"}}]
    }}"##,
            ago(2),
            ago(1)
        )
    }

    #[tokio::test]
    async fn view_uses_the_issue_index_not_the_database_id() {
        // Bug this prevents: sending `Issue.id` (918273) where `{index}` belongs. The request
        // would 404 at best and, on a large instance, address a different real issue.
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/issues/42",
            Canned::json(200, issue_42()),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: false,
            web: false,
        };
        view(&mut cx, &args).await.unwrap();

        assert_eq!(fake.calls()[0].path, "/api/v1/repos/perf3ct/fjo/issues/42");
        assert!(
            !fake.calls()[0].path.contains("918273"),
            "the database id must not reach the path"
        );
        insta::assert_snapshot!("view_human", text(&buf));
    }

    #[tokio::test]
    async fn view_json_projects_the_requested_fields() {
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/issues/42",
            Canned::json(200, issue_42()),
        ));
        let buf = Buffer::default();
        let globals =
            GlobalOpts { json: Some("number,title,state".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: false,
            web: false,
        };
        view(&mut cx, &args).await.unwrap();
        insta::assert_snapshot!("view_json", text(&buf));
    }

    /// Bug this prevents: `--add-label` sending `PUT /labels` (replace) or putting labels in
    /// the issue patch, either of which discards a label somebody else added.
    #[tokio::test]
    async fn add_label_adds_and_never_replaces() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/labels",
                    Canned::json(200, "[]"),
                )
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on_fn(method!("GET"), "/api/v1/repos/perf3ct/fjo/labels", |c| {
                    crate::cmd::support::testing::paged(c, r#"[{"id":7,"name":"ci"}]"#)
                }),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::from(["ci".to_owned()]),
            remove_label: Vec::new(),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
        };
        edit(&mut cx, &args).await.unwrap();

        let posts = fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/fjo/issues/42/labels");
        assert_eq!(posts.len(), 1, "one additive call");
        // By id: a name would let the server pick the repository label over the organization's.
        assert_eq!(posts[0].body_str(), r#"{"labels":[7]}"#);
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PUT"),
            "PUT /labels replaces the set and must never be used by an edit"
        );
        // And no PATCH at all, because nothing else changed: an empty patch is not sent.
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "PATCH"), "{:?}", fake.calls());
    }

    /// [`issue_42`] once its label is gone.
    fn unlabelled() -> String {
        let mut issue: serde_json::Value = serde_json::from_str(&issue_42()).unwrap();
        issue["labels"] = serde_json::json!([]);
        issue.to_string()
    }

    fn remove_label(name: &str) -> EditArgs {
        EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: Vec::from([name.to_owned()]),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
        }
    }

    /// Bug this prevents: an organization's label taken off by its id, which Forgejo's removal
    /// looks up among the repository's labels only and answers with a 422. And, when a label of
    /// the repository shares the name, the removal resolving to that one and answering 204 while
    /// the issue keeps the label: the command must not then report success.
    #[tokio::test]
    async fn an_organization_label_is_removed_by_name_and_checked() {
        let org = || {
            let mut issue: serde_json::Value = serde_json::from_str(&issue_42()).unwrap();
            issue["labels"][0]["url"] = "https://git.example.org/api/v1/orgs/o/labels/4".into();
            issue.to_string()
        };
        for (after, removed) in [(unlabelled(), true), (org(), false)] {
            let path = "/api/v1/repos/perf3ct/fjo/issues/42/labels/bug";
            let fake = Arc::new(
                FakeTransport::new().on(method!("DELETE"), path, Canned::new(204)).on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42",
                    Vec::from([Canned::json(200, org()), Canned::json(200, after)]),
                ),
            );
            let buf = Buffer::default();
            let globals = GlobalOpts::default();
            let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
            let done = edit(&mut cx, &remove_label("bug")).await;
            assert_eq!(fake.calls_to(&method!("DELETE"), path).len(), 1, "{:?}", fake.calls());
            match done {
                Ok(()) => assert!(removed),
                Err(e) => assert!(!removed && e.to_string().contains("still attached"), "{e}"),
            }
        }
    }

    /// Bug this prevents: `--remove-label` resolving the name against the repository's labels,
    /// which refused a name two labels share and could pick a label the issue does not carry.
    /// It takes off the attached label of that name, as the issue spells it, without listing any
    /// labels.
    #[tokio::test]
    async fn remove_label_takes_off_the_attached_label() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/labels/bug",
                    Canned::new(204),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42",
                    Vec::from([Canned::json(200, issue_42()), Canned::json(200, unlabelled())]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = remove_label("BUG");
        edit(&mut cx, &args).await.unwrap();

        let deletes =
            fake.calls_to(&method!("DELETE"), "/api/v1/repos/perf3ct/fjo/issues/42/labels/bug");
        assert_eq!(deletes.len(), 1, "{:?}", fake.calls());
        assert!(
            fake.calls().iter().all(|c| !c.path.ends_with("/fjo/labels")),
            "no label listing: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: removing `bug`, whose id is 3, taking off the label *named* `3`.
    /// Forgejo reads what it is given as a name first, so the server here does too.
    #[tokio::test]
    async fn remove_label_takes_off_no_other_label() {
        type Attached = &'static [(i64, &'static str)];
        // What the issue carries, what is removed, and the ids left on it.
        let cases: &[(Attached, &str, &[i64])] = &[
            (&[(3, "bug"), (9, "3")], "bug", &[9]),
            (&[(3, "bug"), (9, "3")], "3", &[3]),
            // Two of one name: each is told apart by its id.
            (&[(3, "bug"), (4, "bug"), (9, "7")], "bug", &[9]),
        ];
        for (attached, name, left) in cases {
            let labels = Arc::new(std::sync::Mutex::new(attached.to_vec()));
            let issue = {
                let labels = Arc::clone(&labels);
                move |_: &forgejo_core::http::transport::RecordedCall| {
                    let mut issue: serde_json::Value = serde_json::from_str(&issue_42()).unwrap();
                    let of = |(id, name): &(i64, &str)| {
                        let url = format!("https://git.example.org/api/v1/repos/o/r/labels/{id}");
                        serde_json::json!({ "id": id, "name": name, "url": url })
                    };
                    issue["labels"] = labels.lock().unwrap().iter().map(of).collect();
                    Canned::json(200, issue.to_string())
                }
            };
            let mut fake = FakeTransport::new().on_fn(
                method!("GET"),
                "/api/v1/repos/perf3ct/fjo/issues/42",
                issue,
            );
            for identifier in ["bug", "3", "4"] {
                let labels = Arc::clone(&labels);
                let path = format!("/api/v1/repos/perf3ct/fjo/issues/42/labels/{identifier}");
                fake = fake.on_fn(method!("DELETE"), &path, move |_| {
                    let mut labels = labels.lock().unwrap();
                    let named = labels.iter().position(|(_, n)| *n == identifier);
                    let hit = named
                        .or_else(|| labels.iter().position(|(id, _)| id.to_string() == identifier));
                    hit.map_or_else(
                        || Canned::new(422),
                        |at| {
                            labels.remove(at);
                            Canned::new(204)
                        },
                    )
                });
            }
            let buf = Buffer::default();
            let globals = GlobalOpts::default();
            let mut cx = cx(Arc::new(fake), &buf, &globals, Term::piped());
            edit(&mut cx, &remove_label(name)).await.unwrap();
            let ids: Vec<i64> = labels.lock().unwrap().iter().map(|(id, _)| *id).collect();
            assert_eq!(&ids, left, "removing {name} from {attached:?}");
        }
    }

    /// Bug this prevents: `--remove-label bug` refused when the repository has two labels called
    /// `bug` and the issue carries the second: the name is the first one's to Forgejo, so only the
    /// id takes the other off, and only while no label is *called* that number. A label called
    /// `..` has no name that can be sent at all.
    #[tokio::test]
    async fn a_label_whose_name_is_anothers_is_removed_by_its_id() {
        type Labels = &'static [(i64, &'static str)];
        // The repository's labels, the organization's, the attached one, and whether it goes.
        let cases: &[(Labels, Labels, (i64, &str), bool)] = &[
            (&[(3, "bug"), (4, "bug")], &[], (4, "bug"), true),
            (&[(3, "bug"), (4, "bug"), (9, "4")], &[], (4, "bug"), false),
            (&[(3, "bug"), (4, "bug")], &[(9, "4")], (4, "bug"), false),
            (&[(4, "..")], &[], (4, ".."), true),
            (&[(4, ".."), (9, "4")], &[], (4, ".."), false),
        ];
        let list = |labels: Labels| {
            let of = |(id, name): &(i64, &str)| serde_json::json!({ "id": id, "name": name });
            serde_json::Value::Array(labels.iter().map(of).collect()).to_string()
        };
        for (repo, org, (id, name), goes) in cases {
            let gone = Arc::new(std::sync::Mutex::new(false));
            let issue = {
                let gone = Arc::clone(&gone);
                move |_: &forgejo_core::http::transport::RecordedCall| {
                    let mut issue: serde_json::Value = serde_json::from_str(&issue_42()).unwrap();
                    issue["labels"] = if *gone.lock().unwrap() {
                        serde_json::json!([])
                    } else {
                        let url = format!("https://git.example.org/api/v1/repos/o/r/labels/{id}");
                        serde_json::json!([{ "id": id, "name": name, "url": url }])
                    };
                    Canned::json(200, issue.to_string())
                }
            };
            let (in_repo, in_org) = (list(repo), list(org));
            let base = "/api/v1/repos/perf3ct/fjo";
            let mut fake = FakeTransport::new()
                .on_fn(method!("GET"), &format!("{base}/issues/42"), issue)
                .on_fn(method!("GET"), &format!("{base}/labels"), move |c| {
                    crate::cmd::support::testing::paged(c, &in_repo)
                })
                .on_fn(method!("GET"), "/api/v1/orgs/perf3ct/labels", move |c| {
                    crate::cmd::support::testing::paged(c, &in_org)
                });
            for identifier in ["bug", "4"] {
                let gone = Arc::clone(&gone);
                let named: Vec<i64> = repo
                    .iter()
                    .chain(*org)
                    .filter(|(_, n)| *n == identifier)
                    .map(|l| l.0)
                    .collect();
                let hit = named.first().copied().or_else(|| identifier.parse().ok());
                let path = format!("{base}/issues/42/labels/{identifier}");
                fake = fake.on_fn(method!("DELETE"), &path, move |_| {
                    // One that is not attached is answered the same way.
                    *gone.lock().unwrap() |= hit == Some(*id);
                    Canned::new(204)
                });
            }
            let buf = Buffer::default();
            let globals = GlobalOpts::default();
            let fake = Arc::new(fake);
            let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
            let done = edit(&mut cx, &remove_label(name)).await;
            assert_eq!((done.is_ok(), *gone.lock().unwrap()), (*goes, *goes), "{repo:?}: {done:?}");
            // A number that is another label's name is not sent at all.
            let by_id = format!("{base}/issues/42/labels/{id}");
            assert_eq!(testing::calls(&fake, "DELETE", &by_id).len(), usize::from(*goes));
        }
    }

    /// Bug this prevents: closing an issue with the generated `EditIssueOption`, which also
    /// sends `body:""` (erasing the body) and `assignees:[]` (unassigning everybody).
    #[tokio::test]
    async fn close_sends_only_the_state() {
        let fake = Arc::new(FakeTransport::new().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/issues/42",
            Canned::json(200, issue_42()),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        close(&mut cx, &TargetArgs { number: IssueIndex::new(42) }, None).await.unwrap();
        assert_eq!(fake.calls()[0].body_str(), r#"{"state":"closed"}"#);
    }

    /// Bug this prevents: `fjo issue list` showing pull requests, because
    /// `GET /repos/{o}/{r}/issues` returns both unless `type=issues` is sent.
    #[tokio::test]
    async fn list_asks_for_issues_only() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                // `on_sequence`, not `on`: a fake that answers every page with the same
                // non-empty body makes the paginator walk forever, because with no `Link`
                // header it can only stop on a short page. A real server answers page 2 with
                // `[]`, and so must the fake.
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            label: Vec::from(["bug".to_owned()]),
            milestone: Some("1.0".to_owned()),
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        let call = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/fjo/issues")
            .expect("the list request");
        assert!(call.query.contains("type=issues"), "{}", call.query);
        assert!(call.query.contains("state=open"), "{}", call.query);
        assert!(call.query.contains("labels=bug"), "{}", call.query);
        assert!(call.query.contains("milestones=1.0"), "{}", call.query);
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents — the reported one. Against a real Forgejo with 43 open issues the
    /// banner said `Showing 30 open issues`, hiding the 13 it had dropped, while `X-Total-Count`
    /// sat unread in the response.
    ///
    /// The fix cannot come from the list request itself: `ItemStream` is a bare `Stream`, so the
    /// `x-total-count` its pages carried is consumed by the paginator and has nowhere to surface.
    /// Switching the whole list onto the `_page` twin would read the header for free but would
    /// re-introduce the clamped-page data loss the stream exists to avoid, so the total comes
    /// from a separate one-item probe — and only when the list came back full.
    #[tokio::test]
    async fn a_truncated_list_asks_the_collection_how_many_there_were() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues",
                    Vec::from([
                        // The list itself, filled to the `-L 1` cap...
                        Canned::json(200, format!("[{}]", issue_42())),
                        // ...then the probe, whose only job is the header.
                        Canned::json(200, format!("[{}]", issue_42()))
                            .with_header("x-total-count", "43"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts { limit: Some(1), ..GlobalOpts::default() };
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            label: Vec::new(),
            milestone: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        let out = text(&buf);
        assert!(
            out.starts_with("Showing 1 of 43 open issues in perf3ct/fjo\n"),
            "the banner must admit what it withheld: {out}"
        );

        // The probe is one item wide: it is paying for a header, not for rows.
        let probe = fake
            .calls()
            .into_iter()
            .rfind(|c| c.path == "/api/v1/repos/perf3ct/fjo/issues")
            .expect("the probe request");
        assert!(
            probe.query.contains("limit=1"),
            "the probe must not refetch the list: {}",
            probe.query
        );
        assert!(
            probe.query.contains("state=open"),
            "the probe must count the same set: {}",
            probe.query
        );
    }

    /// ...and a list that fits under its cap pays for no probe at all: it already is the whole
    /// collection, so there is nothing to ask anybody.
    #[tokio::test]
    async fn a_complete_list_costs_no_extra_request() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            label: Vec::new(),
            milestone: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        assert!(text(&buf).starts_with("Showing 1 open issue in perf3ct/fjo\n"), "{}", text(&buf));
        // Two: the one page of issues, and the `[]` that ends the walk. No third.
        let hits = fake
            .calls()
            .into_iter()
            .filter(|c| c.path == "/api/v1/repos/perf3ct/fjo/issues")
            .count();
        assert_eq!(hits, 2, "a complete list must not probe for a total it already knows");
    }

    /// An issue that is already pinned and is not being moved has nothing written to it, so the
    /// trailing re-read has nothing to learn. `pin_issue` and `move_issue_pin` answer with no
    /// body, which is the only reason that second GET exists at all.
    #[tokio::test]
    async fn pinning_an_already_pinned_issue_costs_one_request() {
        let pinned = issue_42().replace(r#""pin_order": 0"#, r#""pin_order": 3"#);
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/issues/42",
            Canned::json(200, pinned),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = PinArgs { target: TargetArgs { number: IssueIndex::new(42) }, position: None };

        pin(&mut cx, &args).await.unwrap();
        assert_eq!(
            fake.call_count(),
            1,
            "nothing was written, so nothing to re-read: {:?}",
            fake.calls()
        );
    }

    /// `/dependencies` and `/blocks` are independent collections keyed by the same index, so
    /// `depends list` walks them at the same time. Matched on **path**, never on position: the
    /// two now race, and a positional assertion would go flaky rather than fail honestly.
    #[tokio::test]
    async fn depends_list_walks_both_directions() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/dependencies",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/blocks",
                    Vec::from([Canned::json(200, "[]".to_owned())]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));

        depends_list(&mut cx, &globals, &TargetArgs { number: IssueIndex::new(42) }).await.unwrap();

        for direction in ["dependencies", "blocks"] {
            let path = format!("/api/v1/repos/perf3ct/fjo/issues/42/{direction}");
            assert!(
                fake.calls().iter().any(|c| c.path == path),
                "{direction} was never walked: {:?}",
                fake.calls()
            );
        }
        // Blockers first, then what the issue blocks — the order `push_dependencies` is called
        // in, which concurrency must not be allowed to reshuffle.
        let out = text(&buf);
        assert!(out.contains("blocked by"), "{out}");
    }

    /// Bug this prevents: `--json` and `--web` paying for comments neither one prints. `-c` is a
    /// display flag; both of those paths return before any comment is rendered, so the fetch has
    /// to be gated on all three and not just on `-c`.
    #[tokio::test]
    async fn view_fetches_comments_only_when_it_will_print_them() {
        let routes = || {
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/comments",
                    Canned::json(200, "[]"),
                )
        };
        let args = || ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: true,
            web: false,
        };

        // Human `-c`: both reads happen, and they happen together.
        let fake = Arc::new(routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut human = cx(fake.clone(), &buf, &globals, Term::piped());
        view(&mut human, &args()).await.unwrap();
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
        // Matched on path, not position: the two arms race, and an index would be flaky.
        for path in
            ["/api/v1/repos/perf3ct/fjo/issues/42", "/api/v1/repos/perf3ct/fjo/issues/42/comments"]
        {
            assert!(fake.calls().iter().any(|c| c.path == path), "{path} was never read");
        }

        // `-c --json`: the issue alone, because `--json` emits the issue and returns.
        let fake = Arc::new(routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("number".to_owned()), ..GlobalOpts::default() };
        let mut machine = cx(fake.clone(), &buf, &globals, Term::piped());
        view(&mut machine, &args()).await.unwrap();
        assert_eq!(fake.call_count(), 1, "--json must not pay for comments: {:?}", fake.calls());
        assert_eq!(fake.calls()[0].path, "/api/v1/repos/perf3ct/fjo/issues/42");
    }

    /// `--jq` is a filter over the whole document, never a field selection: only `--json FIELDS`
    /// is checked against the field table. jq's object shorthand (`{dependency, number}`) names
    /// keys of the document, `dependency` among them though no field table lists it.
    #[test]
    fn jq_object_shorthand_is_a_filter_not_a_field_selection() {
        let routes = || {
            let fake = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/issues/42/dependencies",
                |c| testing::paged(c, r#"[{"number":7}]"#),
            );
            Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/42/blocks", |c| {
                testing::paged(c, r#"[{"number":9}]"#)
            }))
        };
        let both = r#"[{"dependency":"blocked_by","number":7},{"dependency":"blocks","number":9}]"#;
        for (jq, want) in [
            ("map({dependency, number})", both),
            ("map({dependency: .dependency, number})", both),
            (r#"map({"dependency", number})"#, both),
            ("map({a: .number})", r#"[{"a":7},{"a":9}]"#),
            (r#""number" as $k | map({$k})"#, r#"[{"k":"number"},{"k":"number"}]"#),
        ] {
            let argv = ["issue", "depends", "list", "42", "--jq", jq];
            let (result, out) = testing::run_captured(&argv, routes(), testing::checkout);
            assert!(result.is_ok(), "{jq}: {result:?}");
            assert_eq!(out.trim_end(), want, "{jq}");
        }
        // A jq syntax error is still a usage error, before any request.
        let fake = routes();
        let argv = ["issue", "depends", "list", "42", "--jq", "map({dependency"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    }

    /// Bug this prevents: `--blocked-by` and `--blocks` being wired to each other's endpoint.
    /// Both return 200 and an Issue, so nothing fails — the dependency is simply backwards.
    #[tokio::test]
    async fn dependency_directions_hit_their_own_endpoints() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/dependencies",
                    Canned::json(200, issue_42()),
                )
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/issues/42/blocks",
                    Canned::json(200, issue_42()),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());

        let blocked_by = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: Some(IssueIndex::new(7)),
            blocks: None,
        };
        depends_write(&mut cx, &blocked_by, true).await.unwrap();
        let blocks = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: None,
            blocks: Some(IssueIndex::new(9)),
        };
        depends_write(&mut cx, &blocks, true).await.unwrap();

        let calls = fake.calls();
        assert_eq!(calls[0].path, "/api/v1/repos/perf3ct/fjo/issues/42/dependencies");
        assert!(calls[0].body_str().contains(r#""index":7"#), "{}", calls[0].body_str());
        assert_eq!(calls[1].path, "/api/v1/repos/perf3ct/fjo/issues/42/blocks");
        assert!(calls[1].body_str().contains(r#""index":9"#), "{}", calls[1].body_str());
        insta::assert_snapshot!("depends_human", text(&buf));
    }

    /// Bug this prevents — the reported one. `fjo issue pin 42 --position 0` sent `POST
    /// .../pin`, pinned the issue, and *then* exited 2 saying "--position counts from 1". The
    /// user reads a usage error as "nothing happened" and the issue is pinned anyway, which is
    /// exactly the half-written state `create` refuses at the top of this file.
    #[tokio::test]
    async fn a_position_below_one_is_refused_before_anything_is_pinned() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on(method!("POST"), "/api/v1/repos/perf3ct/fjo/issues/42/pin", Canned::new(204)),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args =
            PinArgs { target: TargetArgs { number: IssueIndex::new(42) }, position: Some(0) };

        assert_eq!(pin(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(
            fake.call_count(),
            0,
            "a rejected --position must not pin first: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn an_issue_cannot_depend_on_itself() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: Some(IssueIndex::new(42)),
            blocks: None,
        };
        assert_eq!(depends_write(&mut cx, &args, true).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0, "a self-dependency is rejected before any request");
    }

    /// Bug this prevents: a comment edit addressed by issue index. `/issues/comments/{id}`
    /// takes a **comment** id; sending 42 there edits comment 42, which belongs to some other
    /// issue entirely.
    #[tokio::test]
    async fn editing_a_comment_uses_the_comment_id_route() {
        let fake = Arc::new(FakeTransport::new().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/issues/comments/555",
            Canned::json(
                200,
                r#"{"id":555,"body":"fixed","html_url":"https://git.example.org/c/555"}"#,
            ),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CommentArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            body: Some("fixed".to_owned()),
            body_file: None,
            editor: false,
            edit: Some(CommentId::new(555)),
            web: false,
        };
        comment(&mut cx, &args).await.unwrap();
        assert_eq!(fake.calls()[0].path, "/api/v1/repos/perf3ct/fjo/issues/comments/555");
        assert_eq!(text(&buf), "https://git.example.org/c/555\n");
    }

    #[tokio::test]
    async fn an_empty_list_is_success_with_an_empty_table() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/fjo/issues", Canned::json(200, "[]")),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            label: Vec::new(),
            milestone: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();
        assert_eq!(text(&buf), "", "an empty table, not a message, on stdout");
    }

    /// Bug this prevents: `issue edit --remove-label docs --title x` printing "label docs is
    /// not attached" before its writes, so an edit whose `PATCH` then failed had already told the
    /// user about a change. The notes come back with the updated issue, after the last write.
    #[tokio::test]
    async fn label_notes_come_back_only_after_the_last_write() {
        let routes = |patch: Canned| {
            let issue = r#"{"number":4,"title":"t","state":"open","labels":[]}"#;
            let fake = FakeTransport::new().fallback(Canned::json(404, r#"{"message":"no"}"#));
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/perf3ct/fjo/issues/4",
                Canned::json(200, issue),
            );
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/perf3ct/fjo/labels", |c| {
                testing::paged(c, r#"[{"id":2,"name":"docs"}]"#)
            });
            Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/perf3ct/fjo/issues/4", patch))
        };
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(4) },
            title: Some("x".to_owned()),
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: vec!["docs".to_owned()],
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
        };
        let buf = Buffer::default();
        let globals = GlobalOpts::default();

        let fake = routes(Canned::json(500, r#"{"message":"boom"}"#));
        let mut failing = cx(fake, &buf, &globals, Term::piped());
        apply_edit(&mut failing, &args).await.expect_err("the PATCH fails");

        let patched = r#"{"number":4,"title":"x","state":"open","labels":[]}"#;
        let fake = routes(Canned::json(200, patched));
        let mut working = cx(fake, &buf, &globals, Term::piped());
        let (issue, notes) = apply_edit(&mut working, &args).await.expect("edited");
        assert_eq!(issue.title, "x");
        assert_eq!(notes, [r#"label "docs" is not attached; nothing to remove"#]);
    }

    /// Bug this prevents: `edit` with no flags silently doing nothing (or worse, sending an
    /// empty patch that Forgejo reads as "clear everything").
    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: Vec::new(),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
        };
        let e = edit(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--add-label"), "{e}");
        assert_eq!(fake.call_count(), 0);
    }

    /// Bug this prevents: a draft of an issue in one repository filed in another, because
    /// `--recover` was run from a different checkout.
    #[test]
    fn a_draft_is_recovered_only_into_the_repository_it_was_written_for() {
        let host = forgejo_core::config::HostKey::parse("forge.test").unwrap();
        let draft = Draft { title: "leak".into(), body: "private".into(), ..Draft::default() };
        for (repo, sent) in [("o/r", 1), ("o/private", 0)] {
            let target = support::fs::Target::Fresh { prefix: "fjo-test-draft", ext: "json" };
            let path =
                support::drafts::save(target, &host, &repo.parse().unwrap(), &draft).unwrap();
            let fake =
                Arc::new(FakeTransport::new().fallback(Canned::json(201, r#"{"number":4}"#)));
            let argv = ["issue", "create", "--recover", path.to_str().unwrap()];
            let done = testing::run_argv(&argv, fake.clone(), testing::checkout);
            std::fs::remove_file(&path).unwrap();
            let posts = testing::calls(&fake, "POST", "/api/v1/repos/o/r/issues");
            assert_eq!(posts.len(), sent, "{repo}: {done:?}");
            match done {
                Ok(()) => assert_eq!(sent, 1),
                Err(e) => {
                    assert!(e.to_string().contains("written for forge.test/o/private"), "{e}");
                }
            }
        }
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "remove" here and "add"
    /// on `pr edit`. It is refused before any request, so nothing is read or changed.
    #[test]
    fn the_same_value_added_and_removed_is_refused_before_any_request() {
        for (argv, pair) in [
            (
                &["issue", "edit", "4", "--add-label", "bug", "--remove-label", "Bug"][..],
                "`--add-label bug` and `--remove-label Bug` cancel out",
            ),
            (
                &["issue", "edit", "4", "--add-assignee", "alice", "--remove-assignee", "ALICE"][..],
                "`--add-assignee alice` and `--remove-assignee ALICE` cancel out",
            ),
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains(pair), "{err}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `--remove-label nope` (a typo, or a label that does not exist) ignored
    /// in silence, so the edit reported success having removed nothing. A name no label has is
    /// refused before anything is written; a label that exists but is not attached is a note.
    #[test]
    fn removing_a_label_no_label_has_is_refused_before_any_write() {
        let fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/4",
            Canned::json(
                200,
                r#"{"number":4,"title":"t","state":"open","labels":[{"id":1,"name":"bug"}]}"#,
            ),
        );
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(c, r#"[{"id":1,"name":"bug"},{"id":2,"name":"docs"}]"#)
        });
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/orgs/o/labels", |c| {
            testing::paged(c, r#"[{"id":11,"name":"org-only"}]"#)
        }));
        let writes =
            || -> Vec<_> { fake.calls().into_iter().filter(|c| c.method != "GET").collect() };

        let argv = ["issue", "edit", "4", "--add-label", "docs", "--remove-label", "nope"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: bug, docs, org-only"#),
            "{err}"
        );
        assert!(writes().is_empty(), "wrote {:?}", writes());

        // Not attached, but a label there is: nothing to remove, and nothing written.
        for name in ["docs", "org-only"] {
            let argv = ["issue", "edit", "4", "--remove-label", name];
            testing::run_argv(&argv, fake.clone(), testing::checkout)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(writes().is_empty(), "{name}: wrote {:?}", writes());
        }
    }

    /// `@me` and your own login name one assignee, so adding one and removing the other is the
    /// same contradiction. It is caught once `@me` is known, before anything is written.
    #[test]
    fn me_and_your_own_login_are_the_same_assignee() {
        let fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
        let fake =
            testing::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"tester"}"#));
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/4",
            Canned::json(200, r#"{"number":4,"title":"t","state":"open"}"#),
        ));
        let argv = ["issue", "edit", "4", "--add-assignee", "@me", "--remove-assignee", "tester"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("--remove-assignee tester` cancel out"), "{err}");
        let writes: Vec<_> = fake.calls().into_iter().filter(|c| c.method != "GET").collect();
        assert!(writes.is_empty(), "wrote {writes:?}");
    }

    /// A template is named by its title or its file name, ignoring case; a miss lists the
    /// titles there are.
    #[tokio::test]
    async fn a_template_is_found_by_title_or_file_name() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/perf3ct/fjo/issue_templates",
            Canned::json(
                200,
                r#"[{"name":"Bug report","file_name":"bug.md"},{"name":"Feature","file_name":"feature.yaml"}]"#,
            ),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake, &buf, &globals, Term::piped());
        assert_eq!(pick_template(&cx, "bug REPORT").await.unwrap().file_name, "bug.md");
        assert_eq!(pick_template(&cx, "FEATURE.yaml").await.unwrap().name, "Feature");
        let err = pick_template(&cx, "docs").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"perf3ct/fjo has no issue template called "docs"; it has: Bug report, Feature"#
        );
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// Issue #`n`, with no timestamps so the human view does not age.
    fn issue(n: u64, state: &str, pin_order: u64) -> String {
        format!(
            r##"{{"id": 9{n}, "number": {n}, "title": "It broke", "state": "{state}",
               "body": "# Steps\n\n- one\n", "comments": 1, "pin_order": {pin_order},
               "html_url": "https://forge.test/o/r/issues/{n}",
               "user": {{"login": "alice"}},
               "labels": [{{"id": 4, "name": "bug", "color": "e11d21"}}],
               "milestone": {{"id": 7, "title": "1.0"}},
               "assignees": [{{"login": "bob"}}]}}"##
        )
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let open = issue(42, "open", 0);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues", t::one_page(&format!("[{open}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/issues", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/issues", Canned::json(201, &open));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/42", Canned::json(200, &open));
        let fake = t::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/issues/42",
            Canned::json(200, issue(42, "closed", 0)),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/42/comments", Canned::json(200, "[]"));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/42/comments",
            Canned::json(
                201,
                r#"{"id":555,"body":"hi","html_url":"https://forge.test/o/r/issues/42#issuecomment-555"}"#,
            ),
        );
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/issues/42/pin", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42/pin", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/42/dependencies",
            t::one_page(&format!("[{}]", issue(7, "open", 0))),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/42/blocks",
            t::one_page(&format!("[{}]", issue(9, "closed", 0))),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/43/dependencies", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/43/blocks", t::one_page("[]"));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/42/dependencies",
            Canned::json(201, &open),
        );
        let fake =
            t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42/blocks", Canned::json(200, &open));

        let runs: [&[&str]; 46] = [
            &["issue", "list"],
            &["issue", "list", "--json", "number,title"],
            &["issue", "list", "--jq", ".[].title"],
            &["issue", "list", "--json"],
            &["issue", "list", "-R", "o/empty"],
            &["issue", "list", "-R", "o/empty", "--json", "number"],
            &["issue", "view", "42"],
            &["issue", "view", "42", "-c"],
            &["issue", "view", "42", "--json", "number,title"],
            &["issue", "view", "42", "--jq", ".title"],
            &["issue", "view", "42", "--json"],
            &["issue", "create", "--title", "It broke"],
            &["issue", "create", "--title", "It broke", "--json", "number"],
            &["issue", "create", "--title", "It broke", "--jq", ".html_url"],
            &["issue", "close", "42"],
            &["issue", "close", "42", "--json", "state"],
            &["issue", "close", "42", "--jq", ".state"],
            &["issue", "reopen", "42"],
            &["issue", "reopen", "42", "--json", "number"],
            &["issue", "comment", "42", "-b", "hi"],
            &["issue", "comment", "42", "-b", "hi", "--json", "id"],
            &["issue", "comment", "42", "-b", "hi", "--jq", ".body"],
            &["issue", "comment", "42", "--json"],
            &["issue", "edit", "42", "--title", "It broke"],
            &["issue", "edit", "42", "--title", "It broke", "--json", "title,state"],
            &["issue", "edit", "42", "--title", "It broke", "--jq", ".number"],
            &["issue", "delete", "42", "--yes"],
            &["issue", "delete", "42", "--yes", "--json", "number"],
            &["issue", "delete", "42", "--yes", "--jq", ".title"],
            &["issue", "pin", "42"],
            &["issue", "pin", "42", "--json", "number"],
            &["issue", "pin", "42", "--jq", ".number"],
            &["issue", "unpin", "42"],
            &["issue", "unpin", "42", "--json", "number"],
            &["issue", "unpin", "42", "--jq", ".title"],
            &["issue", "depends", "list", "42"],
            &["issue", "depends", "list", "42", "--json", "number,state"],
            &["issue", "depends", "list", "42", "--jq", ".[] | [.number, .dependency]"],
            &["issue", "depends", "list", "42", "--json"],
            &["issue", "depends", "list", "43"],
            &["issue", "depends", "list", "43", "--json", "number"],
            &["issue", "depends", "add", "42", "--blocked-by", "7"],
            &["issue", "depends", "add", "42", "--blocked-by", "7", "--json", "number"],
            &["issue", "depends", "add", "42", "--blocked-by", "7", "--jq", ".title"],
            &["issue", "depends", "remove", "42", "--blocks", "9"],
            &["issue", "depends", "remove", "42", "--blocks", "9", "--json", "number"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
