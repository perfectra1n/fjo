//! `fjo pr close`, `reopen`, `ready`, `comment` and `edit`.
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
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::LabelId;
use forgejo_core::{Error, Result, http::Request, http::encode};
use forgejo_model::{CreateIssueCommentOption, PullRequest};
use serde_json::{Map, Value};

use super::common;
use crate::args::{PrSelector, UserArg, resolve_users};
use crate::cmd::support::branch::{self, Deleted};
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Compare, Emit, SetEdit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// ------------------------------------------------------------------------------- close and reopen

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Close a pull request without merging.

Use -c/--comment to add a comment before closing.

  fjo pr close
  fjo pr close 42 -c 'superseded by #45'
  fjo pr close 42 -d")]
pub struct CloseArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Leave this comment before closing
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,

    /// Delete the head branch as well
    #[arg(short = 'd', long)]
    pub delete_branch: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen a closed pull request.

Merged pull requests cannot be reopened.

  fjo pr reopen 42")]
pub struct ReopenArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run_close(rt: &Runtime, globals: &GlobalOpts, args: &CloseArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &[Named(args.pr.as_ref())],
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
        // The comment goes first, so a failure to close does not leave an explanation for
        // something that is still open — and so the explanation is never lost to a failed close.
        if let Some(text) = &args.comment {
            let body = CreateIssueCommentOption { body: text.clone(), ..Default::default() };
            api.issue()
                .create_comment(&found.slug.owner, &found.slug.name, found.index(), &body)
                .await?;
            steps.done(format!("the comment was added to #{number}"));
        }
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "closed" }))
            .await
            .map_err(|e| {
                let retry = support::Reach::of(globals)
                    .in_repo("pr close", &found.slug)
                    .operand(&number.to_string());
                let retry = if args.delete_branch { retry.flag("--delete-branch") } else { retry };
                steps.failed(format!("close #{number}"), e, [retry.into()])
            })?;
        support::note(rt.term(), &format!("Closed #{number}"));
        steps.done(format!("#{number} was closed"));

        if args.delete_branch {
            delete_head_branch(rt, &api, &found.slug, &found.pr, &steps).await?;
        }
        Ok(())
    })
    .await
}

pub async fn run_reopen(rt: &Runtime, globals: &GlobalOpts, args: &ReopenArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &[Named(args.pr.as_ref())],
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
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "open" })).await?;
        support::note(rt.term(), &format!("Reopened #{}", found.pr.number));
        Ok(())
    })
    .await
}

/// A pull request as the user named it, for a failure report: the selector they typed, or the
/// current branch's when they typed none.
struct Named<'a>(Option<&'a PrSelector>);

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(selector) => selector.fmt(f),
            None => f.write_str("the current branch's pull request"),
        }
    }
}

/// Delete the head branch on the server after closing, which `steps` says was done.
///
/// An AGit pull request has no branch, and a fork's branch is not ours to delete — so both are
/// skipped with a note rather than producing a 403 that looks like a failure of the close. A
/// branch that is already gone is a note too.
async fn delete_head_branch(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    steps: &Steps,
) -> Result<()> {
    if common::is_agit(pr) {
        support::note(rt.term(), "no head branch to delete: this pull request arrived over AGit");
        return Ok(());
    }
    let Some(head) = pr.head.as_ref() else { return Ok(()) };
    if !common::head_in_repo(slug, pr) {
        support::note(rt.term(), "the head branch is in another repository, so it was left alone");
        return Ok(());
    }
    let branch = &head.r#ref;
    let said = match branch::delete_branch(api, slug, branch).await {
        Ok(Deleted::Now) => format!("deleted branch {branch}"),
        // By whoever owns it or with an earlier close: as asked.
        Ok(Deleted::Before) => format!("branch {branch} was already gone"),
        Err(e) => {
            let retry = [steps::delete("branch delete", slug, branch)];
            return Err(steps.failed(format!("delete branch {branch}"), e, retry));
        }
    };
    support::note(rt.term(), &said);
    Ok(())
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
Add a comment to a pull request.

Use -b for text, -F for a file (- for stdin), or -e to open an editor.

  fjo pr comment -b 'rebased onto main'
  fjo pr comment 42 -F notes.md
  fjo pr comment 42 -e")]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct CommentArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub body: BodyOpts,
}

pub async fn run_comment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &CommentArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    // The whole buffer: a comment has no title for an editor's first line to become.
    let body = match args.body.read(rt, "", support::Ext::Markdown)? {
        Some(b) if !b.trim().is_empty() => b,
        _ if support::can_prompt(rt) => {
            support::interact::ask(support::interact::Needed::Flag("--body"), "Comment", None)?
        }
        _ => return Err(support::missing("-b/--body or -F/--body-file", "a comment body")),
    };
    if body.trim().is_empty() {
        return Err(support::interact::cancelled());
    }

    let option = CreateIssueCommentOption { body, ..Default::default() };
    let comment = api
        .issue()
        .create_comment(&found.slug.owner, &found.slug.name, found.index(), &option)
        .await?;
    support::interact::delivered();

    if emit.machine() {
        return emit.json(&comment);
    }
    emit.line(&comment.html_url)
}

// ------------------------------------------------------------------------------------------- edit

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a pull request's title, body, base branch, labels, or assignees.

Use --add-label/--remove-label and --add-assignee/--remove-assignee to change sets.
Use --title for titles; -t is reserved for output templates.

  fjo pr edit --title 'Teach the parser about tabs'
  fjo pr edit 42 --add-label bug --remove-label needs-triage
  fjo pr edit 42 -B main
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

    /// Milestone, by title. An empty value clears it
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,
}

/// `pr edit`'s label and assignee changes, each checked for a value both added and removed.
///
/// Built by [`EditSets::check`] before the runtime exists, so the contradiction is refused with
/// no credential lookup and no request; [`run_edit`] takes it rather than checking again.
pub struct EditSets<'a> {
    labels: SetEdit<'a>,
    assignees: SetEdit<'a, UserArg>,
}

impl<'a> EditSets<'a> {
    /// Refuse `--add-X v --remove-X v`, for labels and for assignees.
    pub fn check(args: &'a EditArgs) -> Result<Self> {
        let labels = SetEdit::new(&args.add_label, &args.remove_label);
        let assignees = SetEdit::new(&args.add_assignee, &args.remove_assignee);
        labels.validate("label", Compare::IgnoreCase)?;
        assignees.validate("assignee", Compare::IgnoreCase)?;
        Ok(Self { labels, assignees })
    }
}

pub async fn run_edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    sets: EditSets<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let EditSets { labels, assignees } = sets;
    let (updated, notes) = edit(rt, globals, args, labels, assignees).await?;
    for line in &notes {
        support::note(rt.term(), line);
    }
    if emit.machine() {
        return emit.json(&updated);
    }
    support::note(rt.term(), &format!("Updated #{}", updated.number));
    emit.line(&updated.html_url)
}

/// `pr edit`'s work: resolve every flag, send the one `PATCH`, and answer the pull request as it
/// now is with the notes about the edit (a `--remove-label` naming a label that is not attached).
/// The notes come back only once every lookup has succeeded and the `PATCH` has too, so a
/// refused edit prints no note about a change it never made.
async fn edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    labels: SetEdit<'_>,
    assignees: SetEdit<'_, UserArg>,
) -> Result<(PullRequest, Vec<String>)> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    // The milestone title, the label names and the `@me` assignees are three independent
    // read-only lookups made before the patch is sent, so they run at the same time, and before
    // an editor opens, so that a name that is not there costs no text.
    //
    // `join!` with a fixed unwrap order rather than `try_join!`: today a bad milestone title
    // always beats a bad label name because the milestone was looked up first, and
    // `try_join!` returns the first error to *occur* — so `-m nope -l nope` would report a
    // different problem depending on which response arrived first.
    //
    // The `--add-assignee @me --remove-assignee @me` pair is joined too: it was two identical
    // `GET /user` requests, one after the other, for one answer.
    let resolve_milestone = async {
        match &args.milestone {
            None => Ok(None),
            Some(title) if title.trim().is_empty() => Ok(Some(0)),
            Some(title) => {
                support::resolve::milestone_id(&api, &found.slug, title, IdFallback::Accept)
                    .await
                    .map(|id| Some(id.get()))
            }
        }
    };
    let resolve_labels = async {
        if labels.is_empty() {
            return Ok(None);
        }
        support::resolve::plan_label_change(&api, &found.slug, &found.pr.labels, labels)
            .await
            .map(|(change, notes)| Some((change.result, notes)))
    };
    let resolve_assignees = async {
        if assignees.is_empty() {
            return Ok::<_, Error>(None);
        }
        let (add, remove) = futures::join!(
            resolve_users(&api, assignees.add),
            resolve_users(&api, assignees.remove)
        );
        let (add, remove) = (add?, remove?);
        // Again once `@me` is a login, since `@me` and your own login are one assignee.
        let resolved = SetEdit::new(&add, &remove);
        resolved.validate("assignee", Compare::IgnoreCase)?;
        let names = resolved.apply(
            found.pr.assignees.iter().map(|u| u.login.clone()).collect(),
            Compare::IgnoreCase,
        );
        Ok(Some(names))
    };
    let resolved = futures::join!(resolve_milestone, resolve_labels, resolve_assignees);
    let (milestone, label_ids, assignee_names) = (resolved.0?, resolved.1?, resolved.2?);

    // Seeded with the current title and body, so `-e` opens what is there rather than a blank
    // buffer — an editor that discards the existing description is a trap, not a convenience —
    // and its first line is the title, as `-e` promises and `issue edit -e` does.
    let title = args.title.as_deref().unwrap_or(&found.pr.title);
    let supplied = args.body.resolve(rt, &support::editor_seed(title, &found.pr.body))?;
    // After an editor session the buffer is the title and the whole description: its first line
    // is the title over `--title`, which only seeded it, and a body deleted there is cleared
    // rather than left as it was. A buffer with no title is refused, as `issue edit -e` refuses
    // it, before anything is sent.
    let (title, text) = if args.body.editor {
        let (title, text) = supplied.edited()?;
        (Some(title), Some(text))
    } else {
        (args.title.clone(), supplied.body)
    };
    let mut body = Map::new();
    if let Some(title) = title {
        body.insert("title".to_owned(), Value::String(title));
    }
    if let Some(text) = text {
        body.insert("body".to_owned(), Value::String(text));
    }
    if let Some(base) = &args.base {
        body.insert("base".to_owned(), Value::String(base.clone()));
    }
    // Inserted in the order the serial version inserted them, so the patch body is
    // byte-identical.
    if let Some(id) = milestone {
        body.insert("milestone".to_owned(), Value::from(id));
    }
    let mut notes = Vec::new();
    if let Some((ids, label_notes)) = label_ids {
        let ids: Vec<i64> = ids.into_iter().map(LabelId::get).collect();
        body.insert("labels".to_owned(), Value::from(ids));
        notes = label_notes;
    }
    if let Some(names) = assignee_names {
        body.insert("assignees".to_owned(), Value::from(names));
    }

    if body.is_empty() {
        return Err(usage(
            "no changes specified; see `fjo pr edit --help` for settings".to_owned(),
        ));
    }

    let updated = patch(rt, &found.slug, found.index(), Value::Object(body)).await?;
    support::interact::delivered();
    Ok((updated, notes))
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
            let (labels, assignees) = (
                SetEdit::new(&line.edit.add_label, &line.edit.remove_label),
                SetEdit::new(&line.edit.add_assignee, &line.edit.remove_assignee),
            );
            let tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let result = tokio.block_on(async {
                let rt = Runtime::new(&globals)?;
                edit(&rt, &globals, &line.edit, labels, assignees).await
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

        let fake = routes(Canned::json(200, pr));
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
