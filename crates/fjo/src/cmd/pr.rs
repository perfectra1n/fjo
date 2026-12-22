//! `fjo pr` — pull requests, including AGit.
//!
//! The group people will type most, so its shape is worth stating plainly.
//!
//! **Every verb takes the same optional selector**, and every verb infers it from the branch you are
//! on when you leave it out. `fjo pr merge`, `fjo pr diff`, `fjo pr checks` with no arguments, in a
//! checkout, are the commands this whole layer exists for. The selector accepts a number, a URL, or a
//! branch name; see [`common`], which owns the rule and its tests. `reply`, `resolve` and
//! `unresolve` keep the rule too: the comment they act on is a flag. See [`threads`].
//!
//! **AGit is here.** `fjo pr create --agit` opens a pull request with no branch and no fork, by
//! pushing to `refs/for/<base>/<topic>`. That is a Forgejo capability with no GitHub equivalent — not
//! a feature `gh` has not got round to, but one there is no API call for — and [`create`] documents
//! it at length because most users will never have met it.
//!
//! **Two Forgejo shapes that surprise people**, both documented where they bite:
//!
//! * A **draft** is a `WIP:` title prefix, not a field. `--draft` and `fjo pr ready` are title
//!   edits. See [`common`].
//! * A **merge style** is one enum value, not three booleans, and it has `fast-forward-only`, which
//!   `gh` lacks. `--merge`/`--rebase`/`--squash` are kept as aliases. See [`merge`].
//!
//! # Flag names that differ from `gh`
//!
//! The flags in [`crate::global`] are clap *globals*: propagated into every subcommand, and a
//! duplicate long or short name makes clap panic. So `-t/--title` is `--title` (the global
//! `--template` owns `-t`), `pr diff` uses the global `--color`, and
//! `pr checkout --force` is `-f`. Each one says so in its own help.

pub mod backport;
pub mod checkout;
pub mod checks;
pub mod clean;
pub mod cleanup;
pub mod common;
pub mod create;
pub mod delete;
pub mod diff;
pub mod files;
pub mod head_branch;
pub mod list;
pub mod local;
pub mod merge;
pub mod pin;
pub mod record;
pub mod review;
mod reviewers;
pub mod state;
pub mod threads;
pub mod update;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_core::Result;

use crate::cmd::issue::attachment::AttachmentCmd;
use crate::cmd::issue::lock::Change;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
// `about` and not a doc comment on a verb, which would hide the long help its arguments bring.
pub enum Cmd {
    #[command(about = "Create a pull request, with a branch or over AGit")]
    Create(create::Args),
    #[command(about = "List pull requests")]
    List(list::Args),
    #[command(about = "Show one pull request")]
    View(view::Args),
    #[command(about = "Check out a pull request locally, fork or AGit included")]
    Checkout(checkout::Args),
    #[command(about = "Show a pull request's diff")]
    Diff(diff::Args),
    #[command(about = "Merge a pull request")]
    Merge(merge::Args),
    #[command(about = "Close one or more pull requests without merging")]
    Close(state::CloseArgs),
    #[command(about = "Reopen one or more closed pull requests")]
    Reopen(state::ReopenArgs),
    #[command(about = "Show what happened on a pull request, oldest first")]
    Timeline(state::TimelineArgs),
    #[command(
        about = "Lock the conversation on one or more pull requests, so only collaborators can comment"
    )]
    Lock(state::LockArgs),
    #[command(about = "Unlock the conversation on one or more pull requests")]
    Unlock(state::UnlockArgs),
    #[command(about = "Take a pull request out of draft")]
    Ready(state::ReadyArgs),
    /// Review a pull request, or list, submit, dismiss or delete its reviews
    #[command(long_about = review::LONG_ABOUT)]
    Review(Box<review::Args>),
    #[command(about = "Add a comment to a pull request, or edit or delete one")]
    Comment(state::CommentArgs),
    #[command(about = "Change a pull request's title, body, base or metadata")]
    Edit(Box<state::EditArgs>),
    #[command(about = "State, mergeability and checks, at a glance")]
    Status(checks::StatusArgs),
    #[command(about = "CI checks (exit code 8 while pending)")]
    Checks(checks::Args),
    #[command(about = "Files a pull request changes")]
    Files(files::Args),
    #[command(about = "Inline review threads, and whether each is resolved")]
    Threads(threads::ThreadsArgs),
    #[command(about = "Reply to an inline review comment")]
    Reply(threads::ReplyArgs),
    #[command(about = "Resolve inline review threads")]
    Resolve(threads::ResolveArgs),
    #[command(about = "Reopen resolved inline review threads")]
    Unresolve(threads::UnresolveArgs),
    #[command(
        name = "update-branch",
        about = "Bring the head branch up to date with the base, on the server"
    )]
    UpdateBranch(update::Args),
    #[command(about = "Pin a pull request to the top of the list")]
    Pin(pin::PinArgs),
    #[command(about = "Unpin a pull request")]
    Unpin(pin::UnpinArgs),
    #[command(
        about = "Delete the branches of a merged or closed pull request, here and on the server"
    )]
    Clean(clean::Args),
    #[command(about = "Cherry-pick a merged pull request onto other branches")]
    Backport(backport::Args),
    #[command(about = "Delete pull requests permanently")]
    Delete(delete::DeleteArgs),
    /// Files attached to a pull request, or to a comment on it
    #[command(
        subcommand,
        long_about = "\
Files attached to a pull request, or with --comment to a comment on it. The pull
request is always named, by its number, URL or branch.

  fjo pr attachment upload 42 before.png after.png
  fjo pr attachment list my-branch
  fjo pr attachment download 42 --comment 1234 -D shots"
    )]
    Attachment(AttachmentCmd<state::AttachedTo>),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        use forgejo_client::fields;
        match self {
            Self::List(a) if a.local => FieldTable::Local(local::FIELDS),
            Self::Create(_)
            | Self::List(_)
            | Self::View(_)
            | Self::Edit(_)
            | Self::Status(_)
            | Self::Backport(_)
            | Self::Pin(_)
            | Self::Unpin(_)
            | Self::Delete(_) => FieldTable::Model(fields::FIELDS_PULL_REQUEST),
            Self::Attachment(a) => a.fields(),
            Self::Comment(_) => FieldTable::Model(fields::FIELDS_COMMENT),
            Self::Review(_) => review::fields(),
            Self::Checks(_) => FieldTable::Model(fields::FIELDS_COMBINED_STATUS),
            Self::Timeline(_) => FieldTable::Model(fields::FIELDS_TIMELINE_COMMENT),
            Self::Files(_) => FieldTable::Model(fields::FIELDS_CHANGED_FILE),
            Self::Threads(_) | Self::Reply(_) => {
                FieldTable::Model(fields::FIELDS_PULL_REVIEW_COMMENT)
            }
            Self::Diff(_) => FieldTable::Prose("`pr diff` prints the diff itself, not a document"),
            Self::Checkout(_)
            | Self::Merge(_)
            | Self::Clean(_)
            | Self::Close(_)
            | Self::Reopen(_)
            | Self::Lock(_)
            | Self::Unlock(_)
            | Self::Ready(_)
            | Self::Resolve(_)
            | Self::Unresolve(_)
            | Self::UpdateBranch(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    // The checks below read only the command line, and run before the runtime exists.
    match &args.command {
        Cmd::Create(a) => {
            in_runtime(globals, emit, async |rt, out| create::run(rt, globals, a, out).await)
        }
        Cmd::List(a) => {
            a.check()?;
            in_runtime(globals, emit, async |rt, out| list::run(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::Checkout(a) => {
            in_runtime(globals, emit, async |rt, _| checkout::run(rt, globals, a).await)
        }
        Cmd::Diff(a) => {
            in_runtime(globals, emit, async |rt, out| diff::run(rt, globals, a, out).await)
        }
        Cmd::Merge(a) => {
            let requested = merge::Requested::check(globals, a)?;
            in_runtime(globals, emit, async |rt, _| merge::run(rt, globals, a, requested).await)
        }
        Cmd::Close(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_close(rt, globals, a).await)
        }
        Cmd::Reopen(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_reopen(rt, globals, a).await)
        }
        Cmd::Timeline(a) => in_runtime(globals, emit, async |rt, out| {
            state::run_timeline(rt, globals, a, out).await
        }),
        Cmd::Lock(a) => {
            let reason = a.reason.or_asked(support::may_prompt())?;
            let change = Change::Lock(&reason);
            in_runtime(globals, emit, async |rt, _| {
                state::run_lock(rt, globals, &a.prs, change).await
            })
        }
        Cmd::Unlock(a) => in_runtime(globals, emit, async |rt, _| {
            state::run_lock(rt, globals, &a.prs, Change::Unlock).await
        }),
        Cmd::Ready(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_ready(rt, globals, a).await)
        }
        Cmd::Review(a) => review::run(globals, a, emit),
        Cmd::Comment(a) => {
            in_runtime(globals, emit, async |rt, out| state::run_comment(rt, globals, a, out).await)
        }
        Cmd::Edit(a) => {
            let sets = state::EditSets::check(a)?;
            in_runtime(globals, emit, async |rt, out| {
                state::run_edit(rt, globals, a, sets, out).await
            })
        }
        Cmd::Status(a) => {
            in_runtime(globals, emit, async |rt, out| checks::run_status(rt, globals, a, out).await)
        }
        Cmd::Checks(a) => {
            in_runtime(globals, emit, async |rt, out| checks::run(rt, globals, a, out).await)
        }
        Cmd::Files(a) => {
            in_runtime(globals, emit, async |rt, out| files::run(rt, globals, a, out).await)
        }
        Cmd::Threads(a) => in_runtime(globals, emit, async |rt, out| {
            threads::run_threads(rt, globals, a, out).await
        }),
        Cmd::Reply(a) => {
            let target = threads::reply_target(globals, a)?;
            in_runtime(globals, emit, async |rt, out| {
                threads::run_reply(rt, globals, a, target, out).await
            })
        }
        Cmd::Resolve(a) => {
            let targets = threads::targets(globals, a.pr.as_deref(), &a.comments, "--comment")?;
            in_runtime(globals, emit, async |rt, _| {
                threads::run_resolve(rt, globals, targets, true).await
            })
        }
        Cmd::Unresolve(a) => {
            let a = &a.inner;
            let targets = threads::targets(globals, a.pr.as_deref(), &a.comments, "--comment")?;
            in_runtime(globals, emit, async |rt, _| {
                threads::run_resolve(rt, globals, targets, false).await
            })
        }
        Cmd::UpdateBranch(a) => {
            in_runtime(globals, emit, async |rt, _| update::run(rt, globals, a).await)
        }
        Cmd::Pin(a) => {
            in_runtime(globals, emit, async |rt, out| pin::run_pin(rt, globals, a, out).await)
        }
        Cmd::Unpin(a) => {
            in_runtime(globals, emit, async |rt, out| pin::run_unpin(rt, globals, a, out).await)
        }
        Cmd::Backport(a) => {
            backport::check(a)?;
            in_runtime(globals, emit, async |rt, out| backport::run(rt, globals, a, out).await)
        }
        Cmd::Clean(a) => in_runtime(globals, emit, async |rt, _| clean::run(rt, globals, a).await),
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, out| delete::run(rt, globals, a, out).await)
        }
        Cmd::Attachment(a) => in_runtime(globals, emit, async |rt, out| {
            state::run_attachment(rt, globals, a, out).await
        }),
    }
}

#[cfg(test)]
mod editor_help {
    use clap::CommandFactory;

    use crate::cli::Cli;

    fn editor_help(leaf: &str) -> String {
        let root = Cli::command();
        let pr = root.find_subcommand("pr").expect("pr");
        let cmd = pr.find_subcommand(leaf).unwrap_or_else(|| panic!("pr {leaf}"));
        let arg = cmd.get_arguments().find(|a| a.get_id() == "editor").expect("-e");
        arg.get_help().map(ToString::to_string).unwrap_or_default()
    }

    /// Bug this prevents: `pr comment -e` (and `review -e`, `reply -e`) saying the editor's first
    /// line becomes a title these commands do not have; the whole buffer is their body.
    #[test]
    fn e_says_what_the_buffer_becomes() {
        for leaf in ["comment", "review", "reply"] {
            assert_eq!(editor_help(leaf), crate::cmd::support::WHOLE_BUFFER_HELP, "pr {leaf}");
        }
        for leaf in ["create", "edit"] {
            assert!(editor_help(leaf).contains("first line becomes the title"), "pr {leaf}");
        }
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const PR: &str = r#"{"id":50,"number":5,"title":"Add the thing","body":"Why it matters.","state":"open","merged":false,"mergeable":true,"comments":2,"review_comments":1,"changed_files":2,"additions":3,"deletions":1,"user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}}}"#;
    const PINNED: &str = r#"{"number":5,"title":"Add the thing","pin_order":2}"#;
    const EMPTY_PR: &str = r#"{"id":60,"number":6,"title":"Nothing yet","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/6","head":{"ref":"empty","label":"empty","sha":"abd"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const STATUS: &str = r#"{"state":"success","sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed","total_count":1,"statuses":[{"id":1,"context":"ci/build","status":"success","description":"passed","target_url":"https://ci.test/1"}]}"#;
    const FILES: &str = r#"[{"filename":"src/a.rs","status":"modified","additions":2,"deletions":1},{"filename":"README.md","status":"added","additions":1,"deletions":0}]"#;
    const REVIEWS: &str = r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#;
    const REVIEW_COMMENTS: &str = r#"[{"id":123,"pull_request_review_id":9,"path":"src/a.rs","position":1,"original_position":0,"body":"Rename this?","user":{"login":"bob"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-123"}]"#;
    const COMMENT: &str = r#"{"id":77,"body":"hi","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-77"}"#;
    const REVIEW: &str = r#"{"id":10,"state":"APPROVED","body":"","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#pullrequestreview-10"}"#;
    const REPLY: &str = r#"{"id":124,"pull_request_review_id":9,"path":"src/a.rs","body":"done","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-124"}"#;
    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n";

    fn fake() -> Arc<forgejo_core::http::FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls", t::one_page(&format!("[{PR}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/pulls", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6", Canned::json(200, EMPTY_PR));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/5", Canned::json(201, PR));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/5/comments",
            t::one_page(&format!("[{COMMENT}]")),
        );
        let fake =
            t::on(fake, "POST", "/api/v1/repos/o/r/issues/5/comments", Canned::json(201, COMMENT));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed/status",
            Canned::json(200, STATUS),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/files", t::one_page(FILES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6/files", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/reviews", t::one_page(REVIEWS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6/reviews", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/5/reviews/9/comments",
            Canned::json(200, REVIEW_COMMENTS),
        );
        let fake = t::on_fn(fake, "POST", "/api/v1/repos/o/r/pulls/5/reviews", |call| {
            let sent: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
            let event = sent["event"].as_str().expect("an event");
            Canned::json(200, REVIEW.replace("APPROVED", event))
        });
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/pulls/5/reviews/9/comments",
            Canned::json(201, REPLY),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5.diff", Canned::text(200, DIFF));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls", Canned::json(201, PR));
        let fake = t::on(fake, "POST", "/o/r/issues/resolve_conversation", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls/5/update", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/5", Canned::json(200, PINNED));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/5", t::empty());
        reviewed(fake)
    }

    /// The reviews of #5, one for each thing that can be done to one, and a pending one on #7.
    fn reviewed(fake: forgejo_core::http::FakeTransport) -> Arc<forgejo_core::http::FakeTransport> {
        const OF_5: &str = "/api/v1/repos/o/r/pulls/5/reviews";
        const OF_7: &str = "/api/v1/repos/o/r/pulls/7/reviews";
        let dismissed = REVIEW.replace(r#""body":"","#, r#""dismissed":true,"#).replace("10", "11");
        let draft = r#"{"id":12,"state":"PENDING","body":"nits","user":{"login":"alice"}}"#;
        let sent = draft.replace("PENDING", "COMMENT");
        let ok = |json: &str| Canned::json(200, json.to_owned());
        let fake = t::on(fake, "GET", "/api/v1/user", ok(r#"{"login":"alice"}"#));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", ok(&PR.replace(":5,", ":7,")));
        let fake = t::on(fake, "GET", &format!("{OF_7}/12"), ok(draft));
        let fake = t::on(fake, "GET", OF_7, t::one_page(&format!("[{draft}]")));
        let fake = t::on(fake, "POST", &format!("{OF_7}/12"), ok(&sent));
        let fake = t::on(fake, "GET", &format!("{OF_5}/9"), ok(r#"{"id":9,"state":"COMMENT"}"#));
        let fake = t::on(fake, "DELETE", &format!("{OF_5}/9"), t::empty());
        let fake = t::on(fake, "GET", &format!("{OF_5}/10"), ok(REVIEW));
        let fake = t::on(fake, "POST", &format!("{OF_5}/10/dismissals"), ok(&dismissed));
        let fake = t::on(fake, "GET", &format!("{OF_5}/11"), ok(&dismissed));
        Arc::new(t::on(fake, "POST", &format!("{OF_5}/11/undismissals"), ok(REVIEW)))
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf
    /// that prints on stdout; and that the leaves which print nothing there still print nothing.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let runs: &[&[&str]] = &[
            &["pr", "list"],
            &["pr", "list", "--json", "number,title"],
            &["pr", "list", "--jq", ".[].number"],
            &["pr", "list", "--json"],
            &["pr", "list", "--local"],
            &["pr", "list", "--local", "--json", "branch,number"],
            &["pr", "list", "--local", "--json"],
            &["pr", "list", "-R", "o/empty"],
            &["pr", "list", "-R", "o/empty", "--json", "number"],
            &["pr", "view", "5"],
            &["pr", "view", "5", "-c"],
            &["pr", "view", "5", "--json", "number,state"],
            &["pr", "view", "5", "--jq", ".title"],
            &["pr", "view", "5", "--json"],
            &["pr", "status", "5"],
            &["pr", "status", "5", "--json", "state"],
            &["pr", "status", "5", "--jq", ".mergeable"],
            &["pr", "status", "5", "--json"],
            &["pr", "checks", "5"],
            &["pr", "checks", "5", "--json", "state,sha"],
            &["pr", "checks", "5", "--jq", ".statuses[].context"],
            &["pr", "checks", "5", "--json"],
            &["pr", "files", "5"],
            &["pr", "files", "5", "--json", "filename,additions"],
            &["pr", "files", "5", "--jq", ".[].filename"],
            &["pr", "files", "5", "--json"],
            &["pr", "files", "6"],
            &["pr", "files", "6", "--json", "filename"],
            &["pr", "threads", "5"],
            &["pr", "threads", "5", "--json", "id,body"],
            &["pr", "threads", "5", "--jq", ".[].path"],
            &["pr", "threads", "5", "--json"],
            &["pr", "threads", "6"],
            &["pr", "threads", "6", "--json", "id"],
            &["pr", "diff", "5"],
            &["pr", "diff", "5", "--name-only"],
            &["pr", "diff", "5", "--json"],
            &["pr", "comment", "5", "-b", "hi"],
            &["pr", "comment", "5", "-b", "hi", "--json", "id"],
            &["pr", "comment", "5", "-b", "hi", "--jq", ".html_url"],
            &["pr", "comment", "5", "--json"],
            &["pr", "edit", "5", "--title", "Add the thing"],
            &["pr", "edit", "5", "--title", "Add the thing", "--json", "number"],
            &["pr", "edit", "5", "--title", "Add the thing", "--jq", ".state"],
            &["pr", "edit", "5", "--json"],
            &["pr", "review", "5", "--approve"],
            &["pr", "review", "5", "--approve", "--json", "id,state"],
            &["pr", "review", "5", "--approve", "--jq", ".state"],
            &["pr", "review", "5", "--json"],
            &["pr", "review", "list", "5"],
            &["pr", "review", "list", "5", "--json", "id,state"],
            &["pr", "review", "list", "6"],
            &["pr", "review", "view", "5", "--review", "9"],
            &["pr", "review", "view", "5", "--review", "9", "--jq", ".state"],
            &["pr", "review", "submit", "7", "-c"],
            &["pr", "review", "submit", "7", "-c", "--json", "id"],
            &["pr", "review", "dismiss", "5", "--review", "10", "-b", "stale"],
            &["pr", "review", "dismiss", "5", "--review", "10", "-b", "stale", "--json", "id"],
            &["pr", "review", "undismiss", "5", "--review", "11"],
            &["pr", "review", "undismiss", "5", "--review", "11", "--json", "id"],
            &["pr", "review", "delete", "5", "--review", "9", "--yes"],
            &["pr", "review", "delete", "5", "--review", "9", "--yes", "--json", "id"],
            &["pr", "reply", "5", "--to", "123", "-b", "done"],
            &["pr", "reply", "5", "--to", "123", "-b", "done", "--json", "id"],
            &["pr", "reply", "5", "--to", "123", "-b", "done", "--jq", ".body"],
            &["pr", "reply", "5", "--json"],
            &["pr", "create", "--title", "Add the thing", "-b", "Why.", "-B", "main"],
            &["pr", "create", "--title", "t", "-b", "b", "-B", "main", "--json", "number"],
            &["pr", "create", "--title", "t", "-b", "b", "-B", "main", "--jq", ".html_url"],
            &["pr", "create", "--json"],
            &["pr", "close", "5"],
            &["pr", "close", "5", "--json"],
            &["pr", "ready", "5"],
            &["pr", "resolve", "5", "--comment", "123"],
            &["pr", "update-branch", "5"],
            &["pr", "pin", "5"],
            &["pr", "pin", "5", "--json", "number,pin_order"],
            &["pr", "unpin", "5"],
            &["pr", "unpin", "5", "--jq", ".pin_order"],
            &["pr", "delete", "5", "--yes"],
            &["pr", "delete", "5", "--yes", "--json", "number"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }

    /// Bug this prevents: `fjo pr diff --name-only` for a pull request that changes no file
    /// leaving an earlier run's names in `--output`'s file, read by a script as this one's.
    #[test]
    fn diff_name_only_with_no_files_replaces_an_old_output_file() {
        let argv = ["pr", "diff", "6", "--name-only"];
        assert_eq!(t::saved_over_stale(&argv, &fake(), t::checkout), "");
    }

    /// Bug this prevents: `--output`'s file emptied by a run that failed: `pr diff --name-only` with
    /// a request that was refused, or a `--jq` or `--template` that compiles and then fails on the
    /// document. Nothing was printed, so what the file held stays.
    #[test]
    fn a_failure_before_printing_leaves_the_output_file_alone() {
        let refused =
            t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let refused = Arc::new(t::on(
            refused,
            "GET",
            "/api/v1/repos/o/r/pulls/5/files",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let fake = fake();
        let web = t::on(t::transport(), "GET", "/o/r/pulls/5/data", Canned::json(200, PR));
        let boom = Canned::json(500, r#"{"message":"boom"}"#);
        let web = Arc::new(t::on(web, "GET", "/o/r/pulls/5/refused", boom));
        let runs: &[(&[&str], &Arc<forgejo_core::http::FakeTransport>)] = &[
            (&["pr", "diff", "5", "--name-only"], &refused),
            (&["pr", "view", "5", "--jq", ".title.nope"], &fake),
            (&["pr", "list", "--jq", ".[].title.nope"], &fake),
            (&["pr", "list", "--template", "{{range .}}{{index .title 3 4}}{{end}}"], &fake),
            (&["api", "repos/o/r/pulls/5", "--jq", ".title.nope"], &fake),
            (&["api", "repos/o/r/pulls", "--paginate", "--jq", ".[].title.nope"], &fake),
            (&["raw", "repo", "get-pull-request", "o", "r", "5", "--jq", ".title.nope"], &fake),
            (&["raw", "repo", "get-pull-request-files", "o", "r", "5", "--paginate"], &refused),
            (&["web", "o/r/pulls/5/data", "--jq", ".title.nope"], &web),
            (&["web", "o/r/pulls/5/data", "--template", "{{index .title 3 4}}"], &web),
            (&["web", "o/r/pulls/5/refused"], &web),
        ];
        for (argv, fake) in runs {
            let (e, left) = t::stale_after_failure(argv, fake, t::checkout);
            assert_eq!(left, t::STALE, "{argv:?}: {e}");
        }
    }

    /// Bug this prevents: `pr diff --name-only --output F` replacing F with the names it had read
    /// when a later page was refused. On stdout the names still appear as they are read.
    #[test]
    fn a_list_of_names_cut_short_leaves_the_output_file_alone() {
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let files = "/api/v1/repos/o/r/pulls/5/files";
        let fake = Arc::new(t::on_fn(fake, "GET", files, |call| match call.query_param("page") {
            None | Some("1") => Canned::json(200, FILES).with_header(
                "link",
                "<https://forge.test/api/v1/repos/o/r/pulls/5/files?page=2>; rel=\"next\"",
            ),
            Some(_) => Canned::json(500, r#"{"message":"boom"}"#),
        }));
        let argv = ["pr", "diff", "5", "--name-only"];
        let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        assert!(result.is_err());
        assert_ne!(printed, "", "the first page is printed before the second is asked for");
        let (e, left) = t::stale_after_failure(&argv, &fake, t::checkout);
        assert_eq!(left, t::STALE, "{e}");
    }

    /// Bug this prevents: `pr comment -e` (and `review -e`, `reply -e`, `issue comment -e`) sending
    /// the editor buffer without its first line, which was split off as a title none of them has,
    /// or with the byte order mark, carriage returns and final newline the editor saved.
    #[test]
    fn a_body_only_editor_buffer_is_sent_whole() {
        let written = "# First line\nsecond line";
        for (argv, method, path, field) in [
            (
                &["issue", "comment", "5", "-e"][..],
                "POST",
                "/api/v1/repos/o/r/issues/5/comments",
                "body",
            ),
            (
                &["pr", "comment", "5", "-e"][..],
                "POST",
                "/api/v1/repos/o/r/issues/5/comments",
                "body",
            ),
            (
                &["pr", "review", "5", "--comment", "-e"],
                "POST",
                "/api/v1/repos/o/r/pulls/5/reviews",
                "body",
            ),
            (
                &["pr", "reply", "5", "--to", "123", "-e"],
                "POST",
                "/api/v1/repos/o/r/pulls/5/reviews/9/comments",
                "body",
            ),
        ] {
            let fake = fake();
            crate::runtime::testing::configure(
                "editor",
                r"printf '\357\273\277# First line\r\nsecond line\r\n' >",
            );
            t::run_argv(argv, Arc::clone(&fake), t::checkout)
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(t::body(&fake, method, path)[field], written, "{argv:?}");
        }
    }

    /// Bug this prevents: `pr edit -e` opening on the body alone and then taking the body's first
    /// line for the new title. The buffer holds the title and the body, as `issue edit -e`'s does.
    #[test]
    fn pr_edit_opens_the_editor_on_the_title_and_the_body() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
        t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout).unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "edited Add the thing");
        assert_eq!(sent["body"], "Why it matters.");
    }

    /// Bug this prevents: `pr edit -e --title X` dropping the title edited in the editor for the
    /// flag's. The flag only seeds the buffer's first line; what the editor leaves there is the
    /// title.
    #[test]
    fn pr_edit_takes_the_title_edited_in_the_editor_over_the_flag() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
        t::run_argv(
            &["pr", "edit", "5", "-e", "--title", "Seeded"],
            Arc::clone(&fake),
            t::checkout,
        )
        .unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "edited Seeded");
        assert_eq!(sent["body"], "Why it matters.");
    }

    /// Bug this prevents: `pr edit -e` keeping the description the editor buffer no longer
    /// holds. Deleting the body in the editor clears it, as `issue edit -e` does.
    #[test]
    fn pr_edit_clears_the_body_deleted_in_the_editor() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '2,$d'");
        t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout).unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "Add the thing");
        assert_eq!(sent["body"], "");
    }

    /// Bug this prevents: `pr edit -e` with the buffer emptied, or its title line blanked,
    /// renaming the pull request to `""` or sending an edit nobody wrote. It is refused as a usage
    /// error, in `issue edit -e`'s words, and nothing is sent.
    #[test]
    fn pr_edit_refuses_an_editor_buffer_without_a_title() {
        for (editor, what) in
            [(": >", "an empty buffer"), ("sed -i -e '1s/.*//'", "an empty title line")]
        {
            let fake = fake();
            crate::runtime::testing::configure("editor", editor);
            let e = t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout)
                .expect_err(what);
            assert_eq!(e.exit_code(), 2, "{what}: {e}");
            assert!(
                e.to_string().contains("the first line of the editor buffer is the title"),
                "{what}: {e}"
            );
            let sent: Vec<_> =
                t::requests(&fake).into_iter().filter(|r| !r.starts_with("GET ")).collect();
            assert!(sent.is_empty(), "{what}: {sent:?}");
        }
    }

    /// Bug this prevents: the human view landing on stdout when `--output` named a file, so
    /// `--output` worked only for `--json`. Each leaf writes the file exactly what it would
    /// have printed.
    #[test]
    fn the_human_view_honours_output() {
        let fake = fake();
        let runs: &[&[&str]] = &[
            &["pr", "list"],
            &["pr", "view", "5", "-c"],
            &["pr", "status", "5"],
            &["pr", "checks", "5"],
            &["pr", "files", "5"],
            &["pr", "threads", "5"],
            &["pr", "diff", "5"],
            // One line per file, each its own write: all of them must survive.
            &["pr", "diff", "5", "--name-only"],
            &["pr", "comment", "5", "-b", "hi"],
            &["pr", "edit", "5", "--title", "Add the thing"],
            &["pr", "reply", "5", "--to", "123", "-b", "done"],
            &["pr", "create", "--title", "Add the thing", "-b", "Why.", "-B", "main"],
        ];
        for argv in runs {
            let (printed, saved) = t::printed_and_saved(argv, &fake, t::checkout);
            assert!(!printed.is_empty(), "{argv:?} printed nothing to compare");
            assert_eq!(saved, printed, "{argv:?}");
        }
    }
}
