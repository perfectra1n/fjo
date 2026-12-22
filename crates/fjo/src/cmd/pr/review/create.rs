//! `fjo pr review [PR]` — approve, comment, request changes, or start a pending review.
//!
//! Forgejo takes the verdict as one `event` value (`APPROVED`, `COMMENT`, `REQUEST_CHANGES`,
//! `PENDING`), so the `gh`-shaped flags are aliases for it and are mutually exclusive by
//! declaration rather than by a runtime check.
//!
//! One rule the API enforces and nothing in the flags suggests: **every review but an approval
//! requires a body.** An empty one is a 422 whose message is not obvious, so it is caught here with
//! a prompt on a terminal and an error naming the flag without one. Inline comments stand in for
//! the words of a `COMMENT` review alone (`preparePullReviewType` in
//! `routers/api/v1/repo/pull_review.go`).
//!
//! # Inline comments
//!
//! Three sources, one shape ([`LineComment`]):
//!
//! * `--line PATH:LINE=TEXT` (and `--old-line` for a removed line);
//! * `--comments-file FILE`, a JSON array ([`super::comments_file`]);
//! * `--in-editor`: the diff opens in your editor and you write comments under its lines
//!   ([`super::diff_review`]).
//!
//! They travel in the review's own `comments` array, so the review and its comments arrive
//! together. With no verdict flag they make a `COMMENT` review, the one verdict that cannot be a
//! mistake.
//!
//! Each is held against the diff before anything is sent. Forgejo answers 200 to a comment on a
//! path or a line that does not exist, and files it where no view will ever show it; and a 500 to
//! one on a line the old version does not have, having filed the comments before it.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::types::{AbbrevSha, CommitSha};
use forgejo_core::{Error, Result};
use forgejo_model::{
    CreatePullReviewComment, CreatePullReviewOptions, PullReview, ReviewStateType,
};
use futures::TryStreamExt;

use super::super::{common, threads};
use super::{Verdict, comments_file, diff_review};
use crate::args::{PrSelector, Refusal};
use crate::cmd::diff_view::{self, Change, FileDiff};
use crate::cmd::support::interact::{self, Holds, Needed};
use crate::cmd::support::value_file::{self, FileArg, Shape};
use crate::cmd::support::{self, BodyOpts, Emit, Ext, Interact, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// No doc comment on the struct on purpose: `pr review` flattens it, and clap would make it the
// group's `about`. Its implicit argument group is skipped: it would share the name `Args` with
// the group's own.
#[derive(Debug, ClapArgs)]
#[group(skip)]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub verdict: Verdict,

    /// Start a pending review, finished later with `fjo pr review submit`
    #[arg(long, conflicts_with_all = ["approve", "comment", "request_changes"])]
    pub pending: bool,

    /// Comment on a line of the new version: PATH:LINE=TEXT. Repeatable
    #[arg(long = "line", value_name = "PATH:LINE=TEXT", value_parser = parse_new_line)]
    pub lines: Vec<LineComment>,

    /// Comment on a line of the old version, for a removed line: PATH:LINE=TEXT. Repeatable
    #[arg(long = "old-line", value_name = "PATH:LINE=TEXT", value_parser = parse_old_line)]
    pub old_lines: Vec<LineComment>,

    /// Inline comments from a JSON file (or - for stdin):
    /// [{"path","body","new_position"|"old_position"}]
    #[arg(long, value_name = "FILE")]
    pub comments_file: Option<FileArg>,

    /// Write inline comments in your editor, on the diff itself
    #[arg(long, conflicts_with_all = ["editor", "lines", "old_lines", "comments_file", "commit"])]
    pub in_editor: bool,

    /// Review this commit of the pull request instead of its head
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<AbbrevSha>)]
    pub commit: Option<AbbrevSha>,

    #[command(flatten)]
    pub body: BodyOpts,
}

/// Which version of the file a comment is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The new version: an added or unchanged line, numbered as the pull request leaves it.
    New,
    /// The old version: a removed line, numbered as the base had it.
    Old,
}

/// One inline comment, however it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineComment {
    pub path: String,
    pub line: i64,
    pub body: String,
    pub side: Side,
}

fn parse_new_line(raw: &str) -> std::result::Result<LineComment, Refusal> {
    parse_line_comment(raw, Side::New)
}

fn parse_old_line(raw: &str) -> std::result::Result<LineComment, Refusal> {
    parse_line_comment(raw, Side::Old)
}

/// `PATH:LINE=TEXT`, split at the first `=` and then at the last `:` before it.
///
/// That order is what lets the text contain both characters freely, which review prose does; the
/// cost is a path containing `=`, which nobody has.
fn parse_line_comment(raw: &str, side: Side) -> std::result::Result<LineComment, Refusal> {
    let shape = || Refusal::new(format!("{raw:?} is not PATH:LINE=TEXT"));
    let (spec, body) = raw.split_once('=').ok_or_else(shape)?;
    let (path, line) = spec.rsplit_once(':').ok_or_else(shape)?;
    let line: i64 = line.trim().parse().map_err(|_| shape())?;
    if path.is_empty() || line < 1 {
        return Err(Refusal::new(format!(
            "{raw:?}: the path must be non-empty and the line at least 1"
        )));
    }
    if body.trim().is_empty() {
        return Err(Refusal::new(format!(
            "{raw:?}: an inline comment needs some text after the ="
        )));
    }
    Ok(LineComment { path: path.to_owned(), line, body: body.to_owned(), side })
}

/// What the command line alone decides, before the runtime exists: the verdict (unless it is asked
/// for once the editor is closed) and the inline comments from flags and the JSON file.
#[derive(Debug)]
pub struct Checked {
    event: Option<ReviewStateType>,
    comments: Vec<LineComment>,
}

impl Checked {
    pub fn of(args: &Args) -> Result<Self> {
        let body_file = args.body.body_file.as_deref().and_then(|p| p.parse::<FileArg>().ok());
        value_file::one_stdin(&[
            ("-F/--body-file", body_file.as_ref()),
            ("--comments-file", args.comments_file.as_ref()),
        ])?;
        let mut comments: Vec<LineComment> =
            args.lines.iter().chain(&args.old_lines).cloned().collect();
        if let Some(file) = &args.comments_file {
            let text = value_file::read_value("--comments-file", file, Shape::Verbatim)?;
            comments.extend(comments_file::parse(&text)?);
        }
        let event = match args.verdict.chosen() {
            _ if args.pending => Some(ReviewStateType::Pending),
            None if !comments.is_empty() => Some(ReviewStateType::Comment),
            None if args.in_editor => None,
            None => Some(args.verdict.required()?),
            chosen => chosen,
        };
        Ok(Self { event, comments })
    }
}

/// A review about to be sent: its verdict, its comments, and the commit they are on.
struct Written {
    event: ReviewStateType,
    comments: Vec<LineComment>,
    commit: Option<String>,
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    checked: Checked,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let mine = super::mine(&api, &found).await?;
    let draft = to_join(&found, mine, args, !checked.comments.is_empty())?;
    let commit = match &args.commit {
        Some(short) => Some(commit_of(&api, &found, short).await?.to_string()),
        // The head whose lines the comments are checked against: one pushed meanwhile has others.
        None if !checked.comments.is_empty() => head_sha(&found.pr),
        None => None,
    };
    let written = if args.in_editor {
        let (comments, commit) = comments_on_diff(&api, &found, &Interact::of(rt)).await?;
        if comments.is_empty() && checked.event.is_none() && !args.body.given() {
            return Err(interact::cancelled());
        }
        let event = checked.event.map_or_else(ask_verdict, Ok)?;
        // A second attempt has to be the review this one was.
        keep(&event, &comments, commit.as_deref());
        Written { event, comments, commit }
    } else {
        let event = checked.event.map_or_else(|| Verdict::default().required(), Ok)?;
        Written { event, comments: checked.comments, commit }
    };
    send(rt, args, &api, &found, draft.as_ref(), written, emit).await
}

/// The pending review this one becomes part of: one of `mine`, under `--pending` alone.
///
/// Forgejo makes any review part of its author's pending one. A verdict would publish what was
/// left for later, and a second text replaces the first, so both are refused.
fn to_join(
    found: &common::Found,
    mine: Vec<PullReview>,
    args: &Args,
    comments: bool,
) -> Result<Option<PullReview>> {
    let Some(draft) = mine.into_iter().next() else { return Ok(None) };
    let (id, n) = (draft.id, found.pr.number.to_string());
    let submit = found.command("pr review submit").operand(&n);
    if !args.pending {
        let delete = found.command("pr review delete").operand(&n);
        return Err(super::conflict(
            format!("review {id} on #{n}"),
            "pending",
            format!(
                "you have a pending review on #{n} already ({}), and Forgejo would publish it as \
                 part of this one",
                super::inline(draft.comments_count),
            ),
        )
        .with_hint(format!(
            "finish it with `{submit}`, drop it with `{}`, or add to it with --pending",
            delete.flag_value("--review", &id.to_string()),
        )));
    }
    let texts = args.body.given() && !draft.body.trim().is_empty();
    if texts || !comments && !args.in_editor && !args.body.given() {
        let why = if texts { "has a text, which this one would replace" } else { "exists" };
        return Err(usage(format!(
            "your pending review {id} on #{n} {why}. Add inline comments to it with --line or \
             --in-editor, or give the final text to `{submit}`",
        )));
    }
    Ok(Some(draft))
}

/// The commit of the pull request `short` abbreviates. Forgejo takes any commit here, and files
/// comments on one the pull request never had where nobody sees them.
async fn commit_of(api: &Api, found: &common::Found, short: &AbbrevSha) -> Result<CommitSha> {
    let query = forgejo_client::query::RepoGetPullRequestCommitsQuery::default()
        .with_verification(false)
        .with_files(false);
    let mut of_it: Vec<CommitSha> = api
        .repo()
        .get_pull_request_commits(&found.slug.owner, &found.slug.name, found.index(), &query)
        .try_filter_map(|c| {
            let sha = c.sha.parse::<CommitSha>().ok().filter(|sha| short.is_prefix_of(sha));
            std::future::ready(Ok(sha))
        })
        .try_collect()
        .await?;
    match of_it.len() {
        1 => Ok(of_it.remove(0)),
        0 => Err(usage(format!(
            "{short} is not a commit of #{}; `{}` lists them",
            found.pr.number,
            found.command("pr view").operand(&found.pr.number.to_string()).flag("--web"),
        ))),
        n => Err(usage(format!(
            "{n} commits of #{} start with {short}; give more of the id",
            found.pr.number
        ))),
    }
}

async fn send(
    rt: &Runtime,
    args: &Args,
    api: &Api,
    found: &common::Found,
    draft: Option<&PullReview>,
    Written { event, comments, commit }: Written,
    emit: &mut Emit,
) -> Result<()> {
    let comments = place(api, found, comments, args.commit.is_none()).await?;
    let body = body(rt, args, &event, !comments.is_empty(), draft)?;
    let sent = comments.len();
    let options = CreatePullReviewOptions {
        body: Some(body),
        event: Some(event.clone()),
        comments: (!comments.is_empty()).then_some(comments),
        commit_id: commit,
    };
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let made = api.repo().create_pull_review(owner, name, found.index(), &options).await;
    let review = match made {
        Ok(review) => review,
        Err(e) if sent > 0 => return Err(with_what_is_left(api, found, draft, e).await),
        Err(e) => return Err(e),
    };
    interact::delivered();

    let n = found.pr.number;
    if review.state != event {
        support::warn(&format!(
            "Forgejo recorded review {} on #{n} as {}, not {}",
            review.id,
            review.state.as_str(),
            event.as_str()
        ));
    }
    let before = draft.map_or(0, |d| count(d.comments_count));
    let filed = count(review.comments_count).saturating_sub(before);
    if filed < sent {
        support::warn(&format!("Forgejo filed {filed} of the {} sent", super::inline(sent)));
    }
    if emit.machine() {
        return emit.json(&review);
    }
    support::note(
        rt.term(),
        &if event == ReviewStateType::Pending {
            format!(
                "{} pending review {} on #{n}; finish it with `{}`",
                if draft.is_some() { "added to" } else { "started" },
                review.id,
                found.command("pr review submit").operand(&n.to_string())
            )
        } else {
            format!("{} review submitted on #{n}", event.as_str())
        },
    );
    Ok(())
}

fn count(n: impl TryInto<usize>) -> usize {
    n.try_into().unwrap_or_default()
}

/// `e`, the failure of a review with inline comments, saying what it left behind. Forgejo files
/// the comments one by one in a pending review before it sends that, so one it fails on leaves the
/// ones before it there, and sending all of them again would file those twice.
async fn with_what_is_left(
    api: &Api,
    found: &common::Found,
    draft: Option<&PullReview>,
    e: Error,
) -> Error {
    if forgejo_core::dry_run::withheld(&e) || e.ctx.unsent {
        return e;
    }
    let before = draft.map_or(0, |d| count(d.comments_count));
    let Ok(now) = super::mine(api, found).await else { return e };
    let Some(left) = now.into_iter().next().filter(|r| count(r.comments_count) > before) else {
        return e;
    };
    let n = found.pr.number.to_string();
    let kept = super::inline(count(left.comments_count) - before);
    let id = left.id.to_string();
    let next = if draft.is_some() {
        "leave those out when you try again".to_owned()
    } else {
        let delete = found.command("pr review delete").operand(&n).flag_value("--review", &id);
        format!("delete it with `{delete}` before you try again")
    };
    let said = format!("Forgejo kept {kept} of this review in your pending review {id}; {next}");
    let hint = match e.ctx.hint.as_deref() {
        Some(hint) => format!("{said}. {hint}"),
        None => said,
    };
    e.with_hint(hint)
}

/// The review's body: given, asked for, the draft's own, or empty where Forgejo allows that.
fn body(
    rt: &Runtime,
    args: &Args,
    event: &ReviewStateType,
    inline: bool,
    draft: Option<&PullReview>,
) -> Result<String> {
    if let Some(draft) = draft
        && !draft.body.trim().is_empty()
    {
        return Ok(draft.body.clone());
    }
    if needs_body(event, inline) {
        let why = format!("Forgejo requires a body for a {} review", event.as_str());
        return super::words(rt, &args.body, "Review body", &why);
    }
    // The whole buffer: a review has no title for an editor's first line to become.
    Ok(args.body.read(rt, "", Ext::Markdown)?.unwrap_or_default())
}

/// Whether Forgejo will reject this review without a body.
///
/// Inline comments are enough for a `COMMENT` review alone: `review event PENDING requires a body`
/// is the answer to a pending one that has them, and to a change request likewise.
pub(super) fn needs_body(event: &ReviewStateType, inline: bool) -> bool {
    match event {
        ReviewStateType::Comment => !inline,
        ReviewStateType::RequestChanges | ReviewStateType::Pending => true,
        _ => false,
    }
}

/// The verdict for an editor review given none on the command line, asked for on a terminal.
fn ask_verdict() -> Result<ReviewStateType> {
    let options = ["Comment", "Approve", "Request changes", "Leave it pending"].map(str::to_owned);
    let needed = Needed::Flag("--comment, --approve, --request-changes or --pending");
    Ok(match interact::select(needed, "Submit the review as", &options)? {
        0 => ReviewStateType::Comment,
        1 => ReviewStateType::Approved,
        2 => ReviewStateType::RequestChanges,
        _ => ReviewStateType::Pending,
    })
}

/// `--in-editor`: open the annotated diff, and read back the comments written on it, with the
/// commit they are on.
///
/// The review is sent for the head the diff was of, so a push while the editor is open does not
/// move the comments. A head that moved while the diff was read is refused before the editor
/// opens, as the two could be of different commits.
async fn comments_on_diff(
    api: &Api,
    found: &common::Found,
    editor: &Interact,
) -> Result<(Vec<LineComment>, Option<String>)> {
    let (owner, name, n) = (&found.slug.owner, &found.slug.name, found.pr.number);
    let commit = head_sha(&found.pr);
    let diff = diff_of(api, found).await?;
    let now = head_sha(&api.repo().get_pull_request(owner, name, found.index()).await?);
    if now != commit {
        return Err(super::conflict(
            format!("pull request #{n}"),
            "changed",
            format!("a push moved the head of #{n} while its diff was read; run the review again"),
        ));
    }
    let threads = threads::load(api, &found.slug, found.index()).await?;
    let existing: Vec<_> = threads.into_iter().flat_map(|t| t.comments).collect();
    let seed = diff_review::annotate(found.index(), &found.slug, &diff, &existing);
    let edited = editor.edit(&seed, Ext::Diff, Holds::Diff)?;
    let comments = diff_review::parse(&diff, &seed, &edited)
        .map_err(|refused| usage(format!("{refused}. Nothing was sent")))?;
    keep(&ReviewStateType::Comment, &comments, commit.as_deref());
    Ok((comments, commit))
}

fn head_sha(pr: &forgejo_model::PullRequest) -> Option<String> {
    pr.head.as_ref().map(|h| h.sha.clone()).filter(|sha| !sha.is_empty())
}

/// Keep `comments`, just written in an editor, in the form that sends them again.
fn keep(event: &ReviewStateType, comments: &[LineComment], commit: Option<&str>) {
    let verdict = match event {
        ReviewStateType::Approved => " --approve",
        ReviewStateType::RequestChanges => " --request-changes",
        ReviewStateType::Pending => " --pending",
        _ => "",
    };
    let commit = commit.map_or_else(String::new, |sha| format!(" --commit {sha}"));
    let flags = format!("{commit}{verdict}");
    interact::instead(comments_file::write(comments), Ext::Json, Holds::Comments { flags });
}

async fn diff_of(api: &Api, found: &common::Found) -> Result<String> {
    let query = forgejo_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    api.repo().download_pull_diff_or_patch(owner, name, found.index(), "diff", &query).await
}

/// The inline comments in the API's shape, once each is known to be on a line of the diff.
///
/// `lines` is whether the diff's own line numbers are the ones meant: with `--commit` they are
/// another commit's, and only the path is checked. Reads the diff only when there is a comment.
async fn place(
    api: &Api,
    found: &common::Found,
    comments: Vec<LineComment>,
    lines: bool,
) -> Result<Vec<CreatePullReviewComment>> {
    if comments.is_empty() {
        return Ok(Vec::new());
    }
    let diff = diff_of(api, found).await?;
    let files = diff_view::files(diff.as_bytes());
    comments.into_iter().map(|c| place_one(found, &files, c, lines)).collect()
}

/// One comment of [`place`].
///
/// A renamed file has two names, and Forgejo looks a line up in the version it is of: a comment on
/// a removed line has to carry the old name (the new one is a 500, "no such path"), one on an
/// added line the new.
fn place_one(
    found: &common::Found,
    files: &[FileDiff<'_>],
    LineComment { path, line, body, side }: LineComment,
    lines: bool,
) -> Result<CreatePullReviewComment> {
    let n = found.pr.number;
    let new = files.iter().find(|f| f.new_path == path);
    let old = files.iter().find(|f| f.old_path == path);
    let file = match side {
        Side::New => new.or(old),
        Side::Old => old.or(new),
    };
    let Some(file) = file else {
        let list = found.command("pr files").operand(&n.to_string());
        return Err(usage(format!(
            "{path} is not among the files #{n} changes, and Forgejo would file a comment on it \
             where nobody can see it; `{list}` lists the ones it does"
        )));
    };
    match side {
        Side::New if file.change == Change::Deleted => {
            return Err(usage(format!(
                "#{n} deletes {path}, so its lines are all old ones: use --old-line (old_position)"
            )));
        }
        Side::New if file.new_path != path => {
            return Err(usage(format!(
                "#{n} renames {path} to {0}; comment on a line of the new version as {0}",
                file.new_path
            )));
        }
        Side::Old if file.change == Change::Added => {
            return Err(usage(format!(
                "#{n} adds {path}, so it has no old lines: use --line (new_position)"
            )));
        }
        Side::New | Side::Old => {}
    }
    if lines {
        let shown = diff_review::shown(&String::from_utf8_lossy(file.text), side);
        if !shown.iter().any(|lines| lines.contains(&line)) {
            let ranges: Vec<String> =
                shown.iter().map(|r| format!("{}-{}", r.start(), r.end())).collect();
            let which = if side == Side::New { "new" } else { "old" };
            return Err(usage(format!(
                "line {line} of {path} is not in the diff of #{n}, where the comment would be \
                 looked for; {}",
                if ranges.is_empty() {
                    format!("the diff shows no line of its {which} version")
                } else {
                    format!("of the {which} version it shows lines {}", ranges.join(", "))
                }
            )));
        }
    }
    // The other side is left out rather than sent as 0, which is what the API reads an absent
    // position as.
    let path = if side == Side::New { file.new_path.clone() } else { file.old_path.clone() };
    Ok(CreatePullReviewComment {
        path: Some(path),
        body: Some(body),
        new_position: (side == Side::New).then_some(line),
        old_position: (side == Side::Old).then_some(line),
        extra_lines_count: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    fn event(words: &[&str]) -> Option<String> {
        Checked::of(&args(words)).unwrap().event.map(|e| e.as_str().to_owned())
    }

    #[test]
    fn two_verdicts_at_once_are_refused() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["fjo", "-a", "-c"][..],
            &["fjo", "-a", "-r"][..],
            &["fjo", "-c", "-r"][..],
            &["fjo", "--pending", "-a"][..],
            &["fjo", "--in-editor", "--line", "a:1=x"][..],
            &["fjo", "--in-editor", "-e"][..],
            // The editor shows the head's diff: its line numbers are not the commit's.
            &["fjo", "--in-editor", "--commit", "abc1234"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }

    /// Bug this prevents: defaulting the verdict.
    #[test]
    fn a_review_with_no_verdict_is_a_usage_error() {
        let e = Checked::of(&args(&["fjo"])).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
    }

    #[test]
    fn a_line_comment_splits_at_the_first_equals_and_the_last_colon_before_it() {
        let c = parse_new_line("src/a:b.rs:12=use x == y: it reads better").unwrap();
        assert_eq!(c.path, "src/a:b.rs");
        assert_eq!(c.line, 12);
        assert_eq!(c.body, "use x == y: it reads better");
        assert_eq!(c.side, Side::New);
        assert_eq!(parse_old_line("a.rs:3=x").unwrap().side, Side::Old);
        for bad in ["src/a.rs=no line", "src/a.rs:x=text", "src/a.rs:0=text", ":3=t", "a.rs:3="] {
            assert!(parse_new_line(bad).is_err(), "{bad}");
        }
    }

    /// Inline comments are a comment review on their own, and never turn into an approval; an
    /// explicit verdict still wins. `--in-editor` alone leaves the verdict to after the editor.
    #[test]
    fn inline_comments_imply_a_comment_review_unless_a_verdict_is_given() {
        assert_eq!(event(&["fjo", "--line", "a.rs:1=x"]).as_deref(), Some("COMMENT"));
        assert_eq!(
            event(&["fjo", "--old-line", "a.rs:1=x", "-r"]).as_deref(),
            Some("REQUEST_CHANGES")
        );
        assert_eq!(event(&["fjo", "--line", "a.rs:1=x", "-a"]).as_deref(), Some("APPROVED"));
        assert_eq!(event(&["fjo", "--in-editor"]), None);
    }

    #[test]
    fn two_stdin_sources_are_refused() {
        let e = Checked::of(&args(&["fjo", "-c", "-F", "-", "--comments-file", "-"])).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--comments-file"), "{e}");
    }

    const PR: &str = r#"{"number":42,"title":"t","state":"open","head":{"ref":"feature","label":"feature","sha":"abc1234000000000000000000000000000000000"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const REVIEW: &str = r#"{"id":10,"state":"COMMENT","comments_count":2,"user":{"login":"me"}}"#;
    const REVIEWS: &str = "/api/v1/repos/o/r/pulls/42/reviews";
    /// `README.md` changed, `src/old.rs` renamed and changed, one file added and one deleted.
    const DIFF: &str = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,3 +1,3 @@
 keep
-old
+new
 end
diff --git a/src/old.rs b/src/new.rs
similarity index 90%
rename from src/old.rs
rename to src/new.rs
--- a/src/old.rs
+++ b/src/new.rs
@@ -9,2 +9,3 @@
 a
+b
 c
diff --git a/added.rs b/added.rs
new file mode 100644
--- /dev/null
+++ b/added.rs
@@ -0,0 +1 @@
+x
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1 +0,0 @@
-x
";

    fn fake() -> Arc<FakeTransport> {
        fake_with("[]", Canned::json(200, REVIEW))
    }

    /// Pull request 42 with `reviews`, where sending one gets `answer`.
    fn fake_with(reviews: &str, answer: Canned) -> Arc<FakeTransport> {
        let f = testing::on(testing::transport(), "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on(f, "GET", REVIEWS, testing::one_page(reviews));
        let f = testing::on(f, "POST", REVIEWS, answer);
        let commits = r#"[{"sha":"abc1234000000000000000000000000000000000"},{"sha":"fff1111000000000000000000000000000000000"}]"#;
        let f = testing::on(f, "GET", &format!("{PULL}/commits"), testing::one_page(commits));
        Arc::new(f)
    }

    const PULL: &str = "/api/v1/repos/o/r/pulls/42";

    fn review(words: &[&str], fake: &Arc<FakeTransport>) -> testing::Said {
        let mut argv = vec!["pr", "review", "42", "-R", "o/r"];
        argv.extend_from_slice(words);
        testing::run_both(&argv, fake, testing::checkout)
    }

    fn posts(fake: &Arc<FakeTransport>) -> usize {
        testing::calls(fake, "POST", REVIEWS).len()
    }

    fn sent(fake: &Arc<FakeTransport>) -> serde_json::Value {
        testing::body(fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews")
    }

    /// Bug this prevents — measured on Forgejo 28.4: a pending review with neither a body nor an
    /// inline comment is a 422 (`review requires a body or a comment`). Asked for here instead.
    #[test]
    fn a_pending_review_with_nothing_in_it_asks_for_a_body() {
        let fake = fake();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "--no-input"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--body"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: `-b ''` (or an empty `-F` file) on a review that needs words read as
    /// "never mind" and exiting as cancelled. Only an emptied editor or prompt cancels; an empty
    /// flag is a usage error naming the ways to give the body.
    #[test]
    fn an_empty_body_flag_is_a_usage_error_not_a_cancel() {
        let fake = fake();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-c", "-b", "  "],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        let said = e.to_string();
        assert!(said.contains("-b") && said.contains("-F") && said.contains("-e"), "{said}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    #[test]
    fn comments_file_comments_travel_with_the_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, r#"[{"path":"README.md","body":"hm","old_position":2}]"#).unwrap();
        let fake = fake();
        let p = path.display().to_string();
        testing::run_argv(
            &[
                "pr",
                "review",
                "42",
                "-R",
                "o/r",
                "--comments-file",
                &p,
                "--line",
                "src/new.rs:10=x",
            ],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(
            sent(&fake)["comments"],
            serde_json::json!([
                {"path": "src/new.rs", "body": "x", "new_position": 10},
                {"path": "README.md", "body": "hm", "old_position": 2},
            ])
        );
        assert_eq!(sent(&fake)["event"], "COMMENT");
    }

    #[test]
    fn comments_file_paths_outside_the_diff_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, r#"[{"path":"src/nwe.rs","body":"typo","new_position":2}]"#).unwrap();
        let fake = fake();
        let p = path.display().to_string();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--comments-file", &p],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("src/nwe.rs"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    #[test]
    fn a_pending_review_is_sent_as_one_and_needs_a_body() {
        let pending = Canned::json(200, r#"{"id":10,"state":"PENDING","comments_count":1}"#);
        let fake = fake_with("[]", pending);
        let line = ["--pending", "--line", "README.md:2=later"];
        let e = review(&[&line[..], &["--no-input"]].concat(), &fake).result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--body"), "{e}");
        assert_eq!(posts(&fake), 0);

        let said = review(&[&line[..], &["-b", "first pass"]].concat(), &fake);
        said.result.unwrap();
        assert_eq!(said.err, "", "as asked");
        assert_eq!(sent(&fake)["event"], "PENDING");
        assert_eq!(sent(&fake)["body"], "first pass");
    }

    /// Inline comments are enough words for a comment and for nothing else.
    #[test]
    fn only_a_comment_is_excused_from_a_body_by_its_inline_comments() {
        assert!(!needs_body(&ReviewStateType::Approved, false));
        assert!(needs_body(&ReviewStateType::Comment, false));
        assert!(!needs_body(&ReviewStateType::Comment, true));
        assert!(needs_body(&ReviewStateType::RequestChanges, true));
        assert!(needs_body(&ReviewStateType::Pending, true));
    }

    const DRAFT: &str = r#"[{"id":9,"state":"PENDING","body":"my notes","comments_count":2,"user":{"login":"me"}}]"#;

    /// Bug this prevents: a draft published by an unrelated approval. Forgejo makes every review
    /// part of its author's pending one, comments and all.
    #[test]
    fn a_verdict_never_publishes_the_draft_you_have() {
        let fake = fake_with(DRAFT, Canned::json(200, REVIEW));
        for words in [&["-a"][..], &["-c", "-b", "x"], &["--line", "README.md:2=x"]] {
            let e = review(words, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let said =
                forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
            assert!(said.contains("2 inline comments"), "{said}");
            assert!(said.contains("fjo pr review submit 42 --host forge.test -R o/r"), "{said}");
            assert!(
                said.contains("fjo pr review delete 42 --host forge.test -R o/r --review 9"),
                "{said}"
            );
        }
        assert_eq!(posts(&fake), 0);
        // Somebody else's draft, which an administrator is shown, is in nobody's way.
        let theirs = DRAFT.replace(r#""me""#, r#""alice""#);
        let fake = fake_with(&theirs, Canned::json(200, REVIEW));
        review(&["-a"], &fake).result.unwrap();
        assert_eq!(posts(&fake), 1);
    }

    /// Bug this prevents: the text of a draft lost by adding a comment to it. Forgejo replaces the
    /// text with the one sent, an empty one included.
    #[test]
    fn a_comment_added_to_a_draft_keeps_its_text() {
        let joined = r#"{"id":9,"state":"PENDING","body":"my notes","comments_count":3}"#;
        let fake = fake_with(DRAFT, Canned::json(200, joined));
        let said = review(&["--pending", "--line", "README.md:2=x"], &fake);
        said.result.unwrap();
        assert_eq!(said.err, "");
        assert_eq!(sent(&fake)["body"], "my notes");
        // Another text would replace it, and nothing at all to add is a mistake.
        let fake = fake_with(DRAFT, Canned::json(200, joined));
        for words in [&["--pending", "-b", "new"][..], &["--pending"]] {
            let e = review(words, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("pr review submit"), "{e}");
        }
        assert_eq!(posts(&fake), 0);
    }

    /// Bug this prevents: comments filed twice by a second attempt. Forgejo files them one by one
    /// before it sends the review, so a failure on the third leaves two in a draft.
    #[test]
    fn a_failure_names_the_comments_it_left_behind() {
        let after = std::sync::atomic::AtomicBool::new(false);
        let after = Arc::new(after);
        let seen = Arc::clone(&after);
        let f = testing::on(testing::transport(), "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on_fn(f, "GET", REVIEWS, move |_| {
            let left = seen.load(std::sync::atomic::Ordering::SeqCst);
            testing::one_page(if left { DRAFT } else { "[]" })
        });
        let fake = Arc::new(testing::on_fn(f, "POST", REVIEWS, move |_| {
            after.store(true, std::sync::atomic::Ordering::SeqCst);
            Canned::json(500, r#"{"message":"ReverseLineBlame: exit status 128"}"#)
        }));
        let words =
            ["--line", "README.md:1=a", "--line", "README.md:2=b", "--line", "README.md:3=c"];
        let e = review(&words, &fake).result.unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("2 inline comments"), "{hint}");
        assert!(
            hint.contains("`fjo pr review delete 42 --host forge.test -R o/r --review 9`"),
            "{hint}"
        );
        assert_eq!(posts(&fake), 1, "never sent again by itself");
        assert_eq!(review(&words, &fake).result.unwrap_err().exit_code(), 1, "the draft is met");
        assert_eq!(posts(&fake), 1);
    }

    /// Bug this prevents: an answer that is not what was asked for, taken for success.
    #[test]
    fn an_answer_that_is_not_what_was_asked_is_said() {
        let odd = Canned::json(200, r#"{"id":10,"state":"PENDING","comments_count":0}"#);
        let said = review(&["--line", "README.md:2=x"], &fake_with("[]", odd));
        said.result.unwrap();
        assert!(said.err.contains("as PENDING, not COMMENT"), "{}", said.err);
        assert!(said.err.contains("filed 0 of the one inline comment sent"), "{}", said.err);
    }

    /// Bug this prevents: a review of a commit the pull request does not have, which Forgejo takes
    /// and whose comments nobody sees.
    #[test]
    fn commit_is_one_of_the_pull_requests_and_sent_whole() {
        let fake = fake();
        review(&["-a", "--commit", "fff1111"], &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], "fff1111000000000000000000000000000000000");
        let e = review(&["-a", "--commit", "deadbee"], &fake).result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not a commit of #42"), "{e}");
        assert_eq!(posts(&fake), 1);
    }

    /// Bug this prevents: comments checked against one head and filed on the lines of the next,
    /// pushed in between.
    #[test]
    fn inline_comments_name_the_head_they_were_checked_against() {
        let fake = fake();
        review(&["--line", "README.md:2=x"], &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
    }

    /// Where each comment is sent, or why it is not.
    async fn placed(flag: &str, spec: &str) -> std::result::Result<serde_json::Value, String> {
        let a = args(&["fjo", flag, spec]);
        let comments: Vec<LineComment> = a.lines.iter().chain(&a.old_lines).cloned().collect();
        let pr = serde_json::from_str(PR).unwrap();
        let found = common::Found { slug: forgejo_core::types::RepoSlug::new("o", "r"), pr };
        let sent = place(&testing::api(fake()), &found, comments, true).await;
        sent.map(|c| serde_json::to_value(&c[0]).unwrap()).map_err(|e| {
            assert_eq!(e.exit_code(), 2);
            e.to_string()
        })
    }

    /// Bug this prevents: a comment where nobody sees it. Forgejo files one on a path or a line that
    /// is not in the diff, and answers a 500 to a removed line of a renamed file under its new name.
    #[tokio::test]
    async fn a_comment_is_on_a_line_of_the_diff_under_the_name_of_that_version() {
        let new = |path: &str, line: i64| {
            Ok(serde_json::json!({"path": path, "body": "x", "new_position": line}))
        };
        let old = |path: &str, line: i64| {
            Ok(serde_json::json!({"path": path, "body": "x", "old_position": line}))
        };
        assert_eq!(placed("--line", "README.md:2=x").await, new("README.md", 2));
        assert_eq!(placed("--old-line", "README.md:2=x").await, old("README.md", 2));
        assert_eq!(placed("--line", "src/new.rs:10=x").await, new("src/new.rs", 10));
        assert_eq!(placed("--old-line", "src/new.rs:9=x").await, old("src/old.rs", 9));
        assert_eq!(placed("--old-line", "src/old.rs:9=x").await, old("src/old.rs", 9));
        assert_eq!(placed("--old-line", "gone.rs:1=x").await, old("gone.rs", 1));
        for (flag, spec, why) in [
            ("--line", "src/nwe.rs:3=x", "not among the files #42 changes"),
            ("--line", "src/old.rs:9=x", "renames src/old.rs to src/new.rs"),
            ("--line", "gone.rs:1=x", "use --old-line"),
            ("--old-line", "added.rs:1=x", "use --line"),
            ("--line", "README.md:99=x", "it shows lines 1-3"),
            ("--old-line", "src/old.rs:11=x", "it shows lines 9-10"),
        ] {
            let said = placed(flag, spec).await.unwrap_err();
            assert!(said.contains(why), "{flag} {spec}: {said}");
        }
    }

    #[test]
    fn a_review_without_inline_comments_reads_no_diff() {
        let fake = fake();
        review(&["-a"], &fake).result.unwrap();
        assert!(testing::calls(&fake, "GET", &format!("{PULL}.diff")).is_empty());
    }

    /// `pr review --in-editor` with an editor that runs `sed`.
    async fn edited(
        script: &str,
        fake: &Arc<FakeTransport>,
        head: &str,
    ) -> Result<(Vec<LineComment>, Option<String>)> {
        let mut pr: forgejo_model::PullRequest = serde_json::from_str(PR).unwrap();
        pr.head.as_mut().unwrap().sha = head.to_owned();
        let found = common::Found { slug: forgejo_core::types::RepoSlug::new("o", "r"), pr };
        let editor = Interact::for_test(&format!("sed -i '{script}'"));
        comments_on_diff(&testing::api(Arc::clone(fake)), &found, &editor).await
    }

    const HEAD: &str = "abc1234000000000000000000000000000000000";

    /// Bug this prevents: a push while the editor is open moving the comments to other lines. They
    /// are sent for the commit whose diff was shown.
    #[tokio::test]
    async fn a_comment_written_in_the_editor_is_on_the_line_above_it_and_that_commit() {
        let (comments, commit) = edited("s/^+new$/&\\n# nit/", &fake(), HEAD).await.unwrap();
        let nit =
            LineComment { path: "README.md".into(), line: 2, body: "nit".into(), side: Side::New };
        assert_eq!(comments, [nit]);
        assert_eq!(commit.as_deref(), Some(HEAD));
        interact::delivered();
    }

    /// Bug this prevents: a push between reading the pull request and its diff, so that the lines
    /// are one commit's and the review another's. Refused before the editor opens.
    #[tokio::test]
    async fn a_head_that_moved_before_the_diff_was_read_is_refused() {
        let e = edited("bad script", &fake(), &"b".repeat(40)).await.unwrap_err();
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("a push moved the head of #42"), "{said}");
    }

    /// Bug this prevents: comments lost because the diff around them was changed, the verdict could
    /// not be asked for, or the server said no. What sends them again is said, with the commit and
    /// the verdict they were for.
    #[tokio::test]
    async fn what_was_written_in_the_editor_is_kept_when_it_is_not_sent() {
        let rescued = |e: Error| {
            let ((), said) = crate::output::capture::said_by(|| {
                let _ = interact::rescue(Err(e));
            });
            let path = said.split_whitespace().find(|w| w.contains("fjo-body")).unwrap();
            let text = std::fs::read_to_string(path.trim_matches(['`', '.'])).unwrap();
            (said, text)
        };
        let e = edited("s/^+new$/+newer\\n# nit/", &fake(), HEAD).await.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let (said, text) = rescued(e);
        assert!(said.contains("copy your comments from"), "{said}");
        assert!(text.contains("+newer\n# nit\n"), "{text}");

        let (comments, commit) = edited("s/^+new$/&\\n# nit/", &fake(), HEAD).await.unwrap();
        keep(&ReviewStateType::Approved, &comments, commit.as_deref());
        let (said, text) = rescued(usage("no"));
        assert!(
            said.contains(&format!("--commit {HEAD} --approve` in place of --in-editor")),
            "{said}"
        );
        assert_eq!(comments_file::parse(&text).unwrap(), comments);
    }
}
