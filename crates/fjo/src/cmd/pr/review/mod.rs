//! `fjo pr review` — review a pull request, and what becomes of a review afterwards.
//!
//! **A group that still reviews when given no verb.** `fjo pr review 42 -a` approves;
//! `fjo pr review list|view|submit|delete|dismiss|undismiss` act on reviews that exist. clap's
//! `args_conflicts_with_subcommands` keeps the two apart, as in `fjo ci`, so a branch named like a
//! verb is reviewed with `fjo pr review -a -- list`.
//!
//! * [`create`]: write a review: a verdict, with inline comments from flags, a JSON file or the
//!   diff in your editor ([`diff_review`]), each held against the diff ([`place`]).
//! * [`pending`]: start a pending review to finish later, or add to it.
//! * [`read`]: `list` and `view`.
//! * [`lifecycle`]: `submit` a pending review, `delete`, `dismiss` and `undismiss`.
//!
//! # One pending review for each person
//!
//! Forgejo keeps at most one pending review of a person on a pull request, and **every** review
//! that person sends afterwards becomes part of it (`GetCurrentReview` in `services/pull/review.go`):
//! an approval publishes the draft's comments and replaces its text. A comment that Forgejo fails
//! to file leaves the ones before it in a pending review as well. So [`mine`] looks for one before
//! anything is asked for, and [`last_look::look`] again right before anything is sent.

pub mod comments_file;
pub mod create;
pub mod diff_review;
pub mod last_look;
pub mod lifecycle;
pub mod mentions;
pub mod pending;
pub mod place;
pub mod read;
#[cfg(test)]
mod testing;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{PullReview, ReviewStateType};
use futures::TryStreamExt;

use super::common::Found;
use crate::cmd::support::interact::{self, Needed, Whence};
use crate::cmd::support::{self, BodyOpts, Emit, Ext, FieldTable, in_runtime, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// `fjo pr review --help`: set on the `pr` group's variant, where clap reads it.
pub const LONG_ABOUT: &str = "\
Review a pull request, or work with its reviews.

With no verb, reviews it: choose one of --approve, --comment, or --request-changes. A
change request requires a body; a comment requires a body or at least one inline
comment. Supply a body with -b, -F, or the interactive prompt.

Add inline comments with --line PATH:LINE=TEXT, or --old-line for a removed line, from a
JSON file with --comments-file, or by writing them on the diff with --in-editor. With
inline comments and no verdict, the review is a comment.

An approval or a change request is refused if somebody pushes before it is sent.
--match-head-commit SHA reviews only the commit you looked at.

--commit SHA reviews an older commit. An approval of one counts for the head too,
unless the base branch ignores stale approvals, so fjo asks before it sends a verdict.

--pending keeps inline comments to yourself until fjo pr review submit, which also
takes the text. The first one needs a web session (fjo auth login --with-password):
Forgejo's API cannot start a pending review without sending it to everybody who
watches the pull request. It does that with a pending review that has a body, and it
shows a comment that mentions an issue (#12, owner/repo#12, or its URL) on that issue
at once, so fjo asks before either. --yes answers for a script.

To review a branch named like a verb, put -- before it: fjo pr review -a -- list

  fjo pr review --approve
  fjo pr review 42 --request-changes -b 'the lexer still mishandles CRLF'
  fjo pr review --comment -F notes.md
  fjo pr review --line src/lex.rs:42='CRLF is dropped here' --line src/lex.rs:57='and here'
  fjo pr review -r -b 'see inline' --old-line README.md:3='why remove this?'
  fjo pr review --in-editor
  fjo pr review --pending --line src/lex.rs:42='check this'
  fjo pr review list 42
  fjo pr review submit 42 --approve";

#[derive(Debug, ClapArgs)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Cmd>,

    // Bare `fjo pr review [PR] …` writes a review.
    #[command(flatten)]
    pub create: create::Args,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    // Not doc comments: those hide the long help of the arguments.
    #[command(about = "List the reviews of a pull request")]
    List(read::ListArgs),
    #[command(about = "Show one review and its inline comments")]
    View(read::ViewArgs),
    #[command(about = "Submit your pending review")]
    Submit(lifecycle::SubmitArgs),
    #[command(about = "Delete reviews")]
    Delete(lifecycle::DeleteArgs),
    #[command(about = "Dismiss a review, with a reason")]
    Dismiss(lifecycle::DismissArgs),
    #[command(about = "Restore a dismissed review")]
    Undismiss(lifecycle::UndismissArgs),
}

/// What the `--json` of every verb selects from.
pub fn fields() -> FieldTable {
    FieldTable::Model(forgejo_client::fields::FIELDS_PULL_REVIEW)
}

/// Run the review verb, or write a review when there is none.
pub fn run(globals: &GlobalOpts, args: &Args, emit: Emit) -> Result<()> {
    match &args.command {
        None => {
            let a = &args.create;
            let checked = create::Checked::of(a)?;
            in_runtime(globals, emit, async |rt, out| {
                create::run(rt, globals, a, checked, out).await
            })
        }
        Some(Cmd::List(a)) => {
            in_runtime(globals, emit, async |rt, out| read::run_list(rt, globals, a, out).await)
        }
        Some(Cmd::View(a)) => {
            in_runtime(globals, emit, async |rt, out| read::run_view(rt, globals, a, out).await)
        }
        Some(Cmd::Submit(a)) => {
            let event = a.verdict.required()?;
            in_runtime(globals, emit, async |rt, out| {
                lifecycle::run_submit(rt, globals, a, event, out).await
            })
        }
        Some(Cmd::Delete(a)) => in_runtime(globals, emit, async |rt, out| {
            lifecycle::run_delete(rt, globals, a, out).await
        }),
        Some(Cmd::Dismiss(a)) => in_runtime(globals, emit, async |rt, out| {
            lifecycle::run_dismiss(rt, globals, a, out).await
        }),
        Some(Cmd::Undismiss(a)) => in_runtime(globals, emit, async |rt, out| {
            lifecycle::run_undismiss(rt, globals, a, out).await
        }),
    }
}

// The verdict, shared by writing a review and submitting a pending one. No doc comment on the
// struct on purpose: clap would make it the `about` of every command that flattens it.
#[derive(Debug, Clone, Copy, Default, ClapArgs)]
pub struct Verdict {
    /// Approve it
    #[arg(short = 'a', long, conflicts_with_all = ["comment", "request_changes"])]
    pub approve: bool,

    /// Leave a review comment without a verdict
    #[arg(short = 'c', long, conflicts_with = "request_changes")]
    pub comment: bool,

    /// Request changes
    #[arg(short = 'r', long)]
    pub request_changes: bool,
}

impl Verdict {
    /// The verdict the flags name, if any.
    pub fn chosen(self) -> Option<ReviewStateType> {
        match (self.approve, self.comment, self.request_changes) {
            (true, _, _) => Some(ReviewStateType::Approved),
            (_, true, _) => Some(ReviewStateType::Comment),
            (_, _, true) => Some(ReviewStateType::RequestChanges),
            (false, false, false) => None,
        }
    }

    /// The verdict, which must have been given.
    ///
    /// No default. A `fjo pr review` that quietly approved would be the worst possible default,
    /// and one that quietly commented would be a review nobody meant to leave.
    pub fn required(self) -> Result<ReviewStateType> {
        self.chosen().ok_or_else(|| {
            usage("say what the review is: -a/--approve, -c/--comment, or -r/--request-changes")
        })
    }
}

/// Text that has to have words (a review's body, a dismissal's reason): from the flags or the
/// editor, or asked for. Empty from `-b` or `-F` is a usage error; emptied in the editor or at the
/// prompt it is "never mind". `why` is the sentence when nobody can be asked.
fn words(rt: &Runtime, body: &BodyOpts, prompt: &str, why: &str) -> Result<String> {
    let ask = || -> Result<String> {
        let typed = interact::ask(Needed::Flag("--body"), prompt, None)?;
        interact::hold(&typed, Whence::Prompt);
        Ok(typed)
    };
    let ways = "-b/--body, -F/--body-file, or -e/--editor";
    let text = match given(rt, body, "")? {
        Some(text) if text.trim().is_empty() && !body.editor => {
            return Err(usage(format!("{why}, and it is empty; give it with {ways}")));
        }
        Some(text) => text,
        None if support::can_prompt(rt) => ask()?,
        None => return Err(usage(format!("{why}; pass {ways}"))),
    };
    if text.trim().is_empty() { Err(interact::cancelled()) } else { Ok(text) }
}

/// The text that `body` names, or `None`, with `seed` to start an editor session. Forgejo is asked
/// again before it is sent, so what no file has is kept for a command that fails by then.
fn given(rt: &Runtime, body: &BodyOpts, seed: &str) -> Result<Option<String>> {
    let text = body.read(rt, seed, Ext::Markdown)?;
    if let (Some(text), Some("-")) = (&text, body.body_file.as_deref()) {
        interact::hold(text, Whence::Stdin);
    }
    Ok(text)
}

/// The pending reviews of the account fjo acts as, on this pull request.
///
/// Forgejo lists a pending review to its author, and to an administrator, so whose it is has to be
/// asked only when there is one.
async fn mine(api: &Api, found: &Found) -> Result<Vec<PullReview>> {
    let query = forgejo_client::query::RepoListPullReviewsQuery::default();
    let mut pending: Vec<PullReview> = api
        .repo()
        .list_pull_reviews(&found.slug.owner, &found.slug.name, found.index(), &query)
        .try_filter(|r| std::future::ready(r.state == ReviewStateType::Pending))
        .try_collect()
        .await?;
    if !pending.is_empty() {
        let me = crate::args::user::me(api).await?;
        pending.retain(|r| r.user.as_ref().is_some_and(|u| u.login.eq_ignore_ascii_case(&me)));
    }
    Ok(pending)
}

/// `n inline comments`, or `one inline comment`.
fn inline(n: impl TryInto<u64>) -> String {
    match n.try_into() {
        Ok(1) => "one inline comment".to_owned(),
        Ok(n) => format!("{n} inline comments"),
        Err(_) => "inline comments".to_owned(),
    }
}

/// What the state of a pull request or a review does not allow.
fn conflict(resource: String, state: &str, why: String) -> Error {
    Error::new(ErrorKind::StateConflict {
        resource: Some(resource),
        state: Some(state.to_owned()),
        server_message: why,
    })
}

/// Why a verdict on `old` is not sent now that #`n` has another head: it would count for `new`.
fn moved(n: impl std::fmt::Display, old: &str, new: &str) -> Error {
    conflict(
        format!("pull request #{n}"),
        "changed",
        format!(
            "the head of #{n} is {} now, and your review is of {}; nothing was sent",
            short(new),
            short(old)
        ),
    )
}

/// Say when `review`, a verdict just given, is not for `asked`, the commit it was meant for, or is
/// stale without being `older` than the head on purpose.
fn recorded(found: &Found, review: &PullReview, asked: Option<&str>, older: bool) {
    let of = Some(review.commit_id.as_str()).filter(|sha| !sha.is_empty());
    let as_it_is = match (of, asked) {
        (Some(of), Some(asked)) if of != asked => {
            format!("for {}, not {}", short(of), short(asked))
        }
        _ if review.stale && !older => "as stale: the head has other changes by now".to_owned(),
        _ => return,
    };
    let (id, n) = (review.id, found.pr.number);
    let back = found
        .command("pr review delete")
        .operand(&n.to_string())
        .flag_value("--review", &id.to_string());
    support::warn(&format!(
        "Forgejo recorded review {id} on #{n} {as_it_is}; `{back}` takes it back"
    ));
}

/// The first characters of a commit id, as Forgejo shows it.
fn short(sha: &str) -> &str {
    forgejo_core::types::sha::abbreviate(sha, 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;

    #[test]
    fn each_flag_maps_to_the_apis_event_value() {
        let v = |a, c, r| Verdict { approve: a, comment: c, request_changes: r };
        assert_eq!(v(true, false, false).chosen().unwrap().as_str(), "APPROVED");
        assert_eq!(v(false, true, false).chosen().unwrap().as_str(), "COMMENT");
        assert_eq!(v(false, false, true).chosen().unwrap().as_str(), "REQUEST_CHANGES");
        assert_eq!(v(false, false, false).chosen(), None);
    }

    /// Bug this prevents: defaulting the verdict. Approving a pull request nobody meant to approve
    /// is not a recoverable mistake — a merge may follow automatically.
    #[test]
    fn a_review_with_no_verdict_is_a_usage_error() {
        let e = Verdict::default().required().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
    }

    /// The bare form still reviews, a verb is a verb, and `--` makes a verb-named branch the pull
    /// request again, which the server is asked for.
    #[test]
    fn a_verb_is_a_subcommand_and_dash_dash_makes_it_a_branch() {
        let leaf = |words: &[&str]| {
            let mut argv = vec!["fjo", "pr", "review"];
            argv.extend_from_slice(words);
            let argv: Vec<_> = argv.iter().map(std::ffi::OsString::from).collect();
            let parsed = crate::cli::Parsed::from_argv(&argv);
            parsed.unwrap_or_else(|_| panic!("{argv:?} parses")).leaf_path()
        };
        assert_eq!(leaf(&["42", "-a"]), "pr review");
        assert_eq!(leaf(&["list", "42"]), "pr review list");
        assert_eq!(leaf(&["-a", "--", "list"]), "pr review");

        let pulls = "/api/v1/repos/o/r/pulls";
        let fake = testing::on(testing::transport(), "GET", pulls, testing::one_page("[]"));
        let argv = ["pr", "review", "-R", "o/r", "-a", "--", "list"];
        let e = testing::run_argv(&argv, std::sync::Arc::new(fake), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(e.to_string().contains("list"), "{e}");
    }
}
