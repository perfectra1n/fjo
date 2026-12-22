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
//! mistake. Each is held against the diff before anything is sent ([`super::place`]).
//!
//! # Which commit
//!
//! A review always names the commit it is of. An approval or a change request is refused when the
//! head has moved on from it by the time it goes out: Forgejo keeps it, and unless the branch is
//! protected with `ignore_stale_approvals` it counts for merging commits nobody looked at
//! (`GetGrantedApprovalsCount` in `models/issues/pull.go`). For the same reason one of an older
//! commit, named with `--commit`, is asked about.
//!
//! # A pending review
//!
//! `--pending` goes another way, [`super::pending`]: the route used here sends to everybody at
//! once whatever it is given, a pending review included.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::Command;
use forgejo_core::types::{AbbrevSha, CommitSha};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{CreatePullReviewOptions, PullRequest, PullReview, ReviewStateType};
use futures::TryStreamExt;

use super::super::{common, threads};
use super::last_look::{Goes, Heads, has_draft, look};
use super::place::{self, Diffed, Shown};
use super::{Verdict, comments_file, diff_review, pending};
use crate::args::{MatchHead, PrSelector, PrState, Refusal, YesArg};
use crate::cmd::support::interact::{self, Action, Holds, Needed};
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

    /// Review only if this commit is the head
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<MatchHead>,
        conflicts_with = "commit")]
    pub match_head_commit: Option<MatchHead>,

    #[command(flatten)]
    pub body: BodyOpts,

    #[command(flatten)]
    pub yes: YesArg,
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
    shown: Shown,
    /// Whether it is meant for its commit although that is not the head.
    older: bool,
}

pub async fn run(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &Args,
    checked: Checked,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let draft = super::mine(&api, &found).await?.into_iter().next();
    common::check_head(
        found.pr.number,
        args.match_head_commit.as_ref(),
        common::head_sha(&found.pr).as_deref(),
    )?;
    if args.pending {
        return pending::run(rt, &api, &found, args, draft, checked.comments, emit).await;
    }
    if let Some(draft) = &draft {
        return Err(has_draft(&found, draft));
    }
    let written = if args.in_editor {
        let diffed = place::head_diff(&api, &found).await?;
        // Before the editor opens: no text is written for a verdict that cannot be sent.
        if checked.event.as_ref().is_some_and(is_verdict) {
            diffed.heads.for_a_verdict(found.pr.number)?;
        }
        let editor = Interact::of(rt);
        let (comments, shown) = comments_on_diff(&api, &found, diffed, &editor).await?;
        if comments.is_empty() && checked.event.is_none() && !args.body.given() {
            return Err(interact::cancelled());
        }
        let event = checked.event.map_or_else(ask_verdict, Ok)?;
        // A second attempt has to be the review this one was.
        keep(&event, &comments, shown.commit.as_deref());
        if event == ReviewStateType::Pending {
            return pending::start(rt, &api, &found, args, &shown, &comments, emit).await;
        }
        Written { event, comments, shown, older: false }
    } else {
        let event = checked.event.map_or_else(|| Verdict::default().required(), Ok)?;
        let shown = shown(&api, &found, args, &event, &checked.comments).await?;
        let older = is_verdict(&event) && meant_for_older(&api, &found, args, &shown).await?;
        Written { event, comments: checked.comments, shown, older }
    };
    send(rt, args, &api, &found, written, emit).await
}

/// Whether an approval or a change request is for a commit that is not the head, having asked: it
/// can count for the head all the same.
async fn meant_for_older(
    api: &Api,
    found: &common::Found,
    args: &Args,
    shown: &Shown,
) -> Result<bool> {
    let Some(commit) = shown.commit.as_deref().filter(|_| args.commit.is_some()) else {
        return Ok(false);
    };
    let Some(head) = counts_for(api, found, &found.pr, commit).await? else { return Ok(false) };
    if head == commit {
        return Ok(false);
    }
    let n = found.pr.number;
    interact::confirm(
        args.yes,
        Action::Question(&format!(
            "{} is not the head of #{n}, which is {}. Unless its base branch ignores stale \
             approvals, Forgejo counts a verdict on an older commit for the head too. Send it?",
            super::short(commit),
            super::short(&head)
        )),
    )?;
    Ok(true)
}

/// The commit of `pr`, as just read, that a verdict on `seen` counts for: the head. A pull request
/// that is closed or merged has two, and either will do.
async fn counts_for(
    api: &Api,
    found: &common::Found,
    pr: &PullRequest,
    seen: &str,
) -> Result<Option<String>> {
    let head = common::head_sha(pr);
    if PrState::from(pr).is_open() || head.as_deref() == Some(seen) {
        return Ok(head);
    }
    Ok(Heads::of(api, &found.slug, pr).await?.own)
}

fn is_verdict(event: &ReviewStateType) -> bool {
    matches!(event, ReviewStateType::Approved | ReviewStateType::RequestChanges)
}

/// What the diff of the commit the review is of shows: `--commit`'s, or the head's.
pub(super) async fn shown(
    api: &Api,
    found: &common::Found,
    args: &Args,
    event: &ReviewStateType,
    comments: &[LineComment],
) -> Result<Shown> {
    if let Some(short) = &args.commit {
        let commit = commit_of(api, found, short).await?;
        return Shown::of_commit(api, found, commit.as_str(), comments).await;
    }
    if comments.is_empty() {
        return Ok(Shown::of_diff(common::head_sha(&found.pr), ""));
    }
    let diffed = place::head_diff(api, found).await?;
    if is_verdict(event) {
        diffed.heads.for_a_verdict(found.pr.number)?;
    }
    Ok(diffed.shown())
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
            "{short} is not a commit of #{}; `{}` lists them. If a force push replaced it, the \
             lines may be others now: look at them again, and leave --commit out",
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
    Written { event, comments, shown, older }: Written,
    emit: &mut Emit,
) -> Result<()> {
    let placed = shown.place(found, &comments)?;
    let body = body(rt, args, &event, !comments.is_empty())?;
    let written = Unsent { args, event: &event, comments: &comments, body: &body };
    still_so(api, found, &written, shown.commit.as_deref(), older).await?;
    let options = CreatePullReviewOptions {
        body: Some(body),
        event: Some(event.clone()),
        comments: (!placed.is_empty()).then_some(placed),
        commit_id: shown.commit,
    };
    let (review, ended) = post(api, found, &options, &comments).await?;
    as_asked(found, &options, &review, older);
    if emit.machine() {
        return support::print_and_end(ended, || emit.json(&review));
    }
    ended?;
    support::note(
        rt.term(),
        &format!("{} review submitted on #{}", event.as_str(), found.pr.number),
    );
    Ok(())
}

/// A review that has not gone out, for the command that sends it again.
struct Unsent<'a> {
    args: &'a Args,
    event: &'a ReviewStateType,
    comments: &'a [LineComment],
    body: &'a str,
}

impl Unsent<'_> {
    /// That command, as `event` and with `about`, the commit it is for. What was not typed on the command line is
    /// saved first.
    fn again(
        &self,
        found: &common::Found,
        event: &ReviewStateType,
        about: (&str, &str),
    ) -> Command {
        let mut cmd = found.command("pr review").operand(&found.pr.number.to_string());
        if !flag_of(event).is_empty() {
            cmd = cmd.flag(flag_of(event));
        } else if self.comments.is_empty() {
            cmd = cmd.flag("--comment");
        }
        cmd = cmd.flag_value(about.0, about.1);
        if !self.comments.is_empty() {
            cmd = comments_again(cmd, self.comments);
        }
        if !self.body.is_empty() {
            let given = &self.args.body;
            cmd = interact::body_again(
                cmd,
                self.body,
                given.body_file.as_deref(),
                given.body.is_some(),
            );
        }
        cmd
    }
}

/// `cmd` with `comments`, saved in a new file.
pub(super) fn comments_again(cmd: Command, comments: &[LineComment]) -> Command {
    let text = comments_file::write(comments);
    match interact::save_body(&text, Ext::Json) {
        Some(saved) => {
            interact::delivered();
            cmd.flag_value("--comments-file", &saved)
        }
        None => comments.iter().fold(cmd, |cmd, c| {
            let flag = if c.side == Side::New { "--line" } else { "--old-line" };
            cmd.flag_value(flag, &format!("{}:{}={}", c.path, c.line, c.body))
        }),
    }
}

/// Look once more, right before the review goes out, at what it depends on: that its author has no
/// pending review Forgejo would make it part of, and, for an approval or a change request, that the
/// head is still `seen`, the commit it was written about. `older` is one meant for a commit that is
/// not the head.
async fn still_so(
    api: &Api,
    found: &common::Found,
    written: &Unsent<'_>,
    seen: Option<&str>,
    older: bool,
) -> Result<()> {
    let n = found.pr.number;
    let about = seen.unwrap_or_default();
    look(api, found, Goes::Alone).await.map_err(|e| {
        if !matches!(e.kind(), ErrorKind::StateConflict { .. }) {
            return e;
        }
        let which = written.args.commit.is_some() || !written.comments.is_empty();
        let flag = if which { "--commit" } else { "--match-head-commit" };
        let again = written.again(found, written.event, (flag, about));
        let hint = e.ctx.hint.clone().unwrap_or_default();
        e.with_hint(format!("{hint}. Then `{again}` sends this review"))
    })?;
    if older || !is_verdict(written.event) {
        return Ok(());
    }
    let Some(old) = seen else { return Ok(()) };
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let pr = api.repo().get_pull_request(owner, name, found.index()).await?;
    let Some(new) = counts_for(api, found, &pr, old).await? else { return Ok(()) };
    if old == new {
        return Ok(());
    }
    let look = found.command("pr diff").operand(&n.to_string());
    let hint = if written.comments.is_empty() {
        let again = written.again(found, written.event, ("--match-head-commit", &new));
        format!("`{look}` shows what it is now; `{again}` sends it for that")
    } else {
        // Not the verdict: one on the old commit can count for the new one.
        let again = written.again(found, &ReviewStateType::Comment, ("--commit", old));
        format!(
            "`{again}` sends the comments for the commit they are about, without a verdict. Look at \
             what is new with `{look}` before you give one"
        )
    };
    Err(super::moved(n, old, &new).with_hint(hint))
}

/// Say when an approval or a change request was not recorded for the commit it was given to, or
/// not as one that is up to date, with the command that takes it back. `older` is one meant for a
/// commit that is not the head, which is stale as a rule.
fn as_asked(
    found: &common::Found,
    options: &CreatePullReviewOptions,
    review: &PullReview,
    older: bool,
) {
    if options.event.as_ref().is_some_and(is_verdict) {
        super::recorded(found, review, options.commit_id.as_deref(), older);
    }
}

/// Send a review that is not part of another. The answer is what Forgejo made of it, and the error
/// where that is not all that was asked for.
pub(super) async fn post(
    api: &Api,
    found: &common::Found,
    options: &CreatePullReviewOptions,
    comments: &[LineComment],
) -> Result<(PullReview, Result<()>)> {
    let sent = comments.len();
    let (owner, name, n) = (&found.slug.owner, &found.slug.name, found.pr.number);
    let review = match api.repo().create_pull_review(owner, name, found.index(), options).await {
        Ok(review) => review,
        Err(e) if sent > 0 => return Err(with_what_is_left(api, found, comments, e).await),
        Err(e) => return Err(e),
    };
    interact::delivered();
    let (id, mut missing) = (review.id, Vec::new());
    if let Some(event) = options.event.as_ref().filter(|event| **event != review.state) {
        let (is, asked) = (review.state.as_str(), event.as_str());
        missing.push(format!("Forgejo recorded review {id} on #{n} as {is}, not {asked}"));
    }
    let filed = count(review.comments_count);
    if filed < sent {
        let sent = super::inline(sent);
        missing.push(format!("Forgejo filed {filed} of the {sent} sent in review {id}"));
    }
    let ended = if missing.is_empty() {
        Ok(())
    } else {
        Err(support::not_made(missing.join("; ")).look_with(super::read::view(found, id)))
    };
    Ok((review, ended))
}

fn count(n: impl TryInto<usize>) -> usize {
    n.try_into().unwrap_or_default()
}

/// `e`, the failure of a review with inline `comments` sent when there was no pending one, saying
/// what it left behind. Forgejo starts a pending review for the first comment and files them there
/// one by one before it sends that, so one it fails on leaves the review, with the comments before
/// it, and sending all of them again would file those twice.
///
/// One with other comments was started elsewhere at that moment, and is only named.
pub(super) async fn with_what_is_left(
    api: &Api,
    found: &common::Found,
    comments: &[LineComment],
    e: Error,
) -> Error {
    if forgejo_core::dry_run::withheld(&e) || e.ctx.unsent {
        return e;
    }
    let Ok(now) = super::mine(api, found).await else { return e };
    let Some(left) = now.into_iter().next() else { return e };
    let (id, n) = (left.id, found.pr.number.to_string());
    let its = api
        .repo()
        .get_pull_review_comments(&found.slug.owner, &found.slug.name, found.index(), id.get())
        .await;
    let ours = its.is_ok_and(|its| {
        its.iter().all(|c| comments.iter().any(|sent| sent.body == c.body))
            && its.len() == count(left.comments_count)
    });
    let said = if ours {
        let delete =
            found.command("pr review delete").operand(&n).flag_value("--review", &id.to_string());
        let kept = match count(left.comments_count) {
            0 => format!("Forgejo left an empty pending review of yours, {id}"),
            n => format!(
                "Forgejo kept {} of this review in your pending review {id}",
                super::inline(n)
            ),
        };
        format!("{kept}; delete it with `{delete}` before you try again")
    } else {
        let view = super::read::view(found, id);
        format!(
            "you have a pending review on #{n} now, {id}, and not all in it is of this one: \
             `{view}` shows it"
        )
    };
    let hint = match e.ctx.hint.as_deref() {
        Some(hint) => format!("{said}. {hint}"),
        None => said,
    };
    e.with_hint(hint)
}

/// The review's body: given, asked for, or empty where Forgejo allows that.
fn body(rt: &Runtime, args: &Args, event: &ReviewStateType, inline: bool) -> Result<String> {
    if needs_body(event, inline) {
        let why = format!("Forgejo requires a body for a {} review", event.as_str());
        return super::words(rt, &args.body, "Review body", &why);
    }
    // The whole buffer: a review has no title for an editor's first line to become.
    Ok(super::given(rt, &args.body, "")?.unwrap_or_default())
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

/// `--in-editor`: open `diffed`, annotated, and read back the comments written on it, with the
/// diff they were written on.
///
/// The review is sent for the head the diff was of, so a push while the editor is open does not
/// move the comments.
pub(super) async fn comments_on_diff(
    api: &Api,
    found: &common::Found,
    diffed: Diffed,
    editor: &Interact,
) -> Result<(Vec<LineComment>, Shown)> {
    let diff = &diffed.diff;
    let threads = threads::load(api, &found.slug, found.index()).await?;
    let existing: Vec<_> = threads.into_iter().flat_map(|t| t.comments).collect();
    let seed = diff_review::annotate(found.index(), &found.slug, diff, &existing);
    let edited = editor.edit(&seed, Ext::Diff, Holds::Diff)?;
    let comments = diff_review::parse(diff, &seed, &edited)
        .map_err(|refused| usage(format!("{refused}. Nothing was sent")))?;
    keep(&ReviewStateType::Comment, &comments, diffed.heads.own.as_deref());
    Ok((comments, diffed.shown()))
}

/// The flag of a review's verdict; a comment has none, where it has inline comments.
fn flag_of(event: &ReviewStateType) -> &'static str {
    match event {
        ReviewStateType::Approved => "--approve",
        ReviewStateType::RequestChanges => "--request-changes",
        ReviewStateType::Pending => "--pending",
        _ => "",
    }
}

/// Keep `comments`, just written in an editor, in the form that sends them again.
pub(super) fn keep(event: &ReviewStateType, comments: &[LineComment], commit: Option<&str>) {
    let commit = commit.map_or_else(String::new, |sha| format!(" --commit {sha}"));
    let flags = format!("{commit} {}", flag_of(event));
    let flags = flags.trim_end().to_owned();
    interact::instead(comments_file::write(comments), Ext::Json, Holds::Comments { flags });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::{Canned, RecordedCall};

    use super::super::testing::{
        DIFF, DRAFT, HEAD, OWN_REF, PR, PULL, REVIEWS, own_ref, review, taken,
    };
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

    fn fake() -> Arc<FakeTransport> {
        fake_with("[]")
    }

    /// Pull request 42 with `reviews`, where one that is sent is [`taken`].
    fn fake_with(reviews: &str) -> Arc<FakeTransport> {
        fake_over(testing::transport(), reviews)
    }

    /// [`fake`], where sending a review gets `answer`.
    fn fake_answering(answer: Canned) -> Arc<FakeTransport> {
        fake_over(testing::on(testing::transport(), "POST", REVIEWS, answer), "[]")
    }

    /// [`fake_with`], after the routes of `first`.
    fn fake_over(first: FakeTransport, reviews: &str) -> Arc<FakeTransport> {
        let f = testing::on(first, "GET", PULL, Canned::json(200, PR));
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", OWN_REF, own_ref(HEAD));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on(f, "GET", REVIEWS, testing::one_page(reviews));
        let f = testing::on_fn(f, "POST", REVIEWS, taken);
        let commits = r#"[{"sha":"abc1234000000000000000000000000000000000"},{"sha":"fff1111000000000000000000000000000000000"}]"#;
        let f = testing::on(f, "GET", &format!("{PULL}/commits"), testing::one_page(commits));
        Arc::new(f)
    }

    fn posts(fake: &Arc<FakeTransport>) -> usize {
        testing::calls(fake, "POST", REVIEWS).len()
    }

    fn sent(fake: &Arc<FakeTransport>) -> serde_json::Value {
        testing::body(fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews")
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

    /// Inline comments are enough words for a comment and for nothing else.
    #[test]
    fn only_a_comment_is_excused_from_a_body_by_its_inline_comments() {
        assert!(!needs_body(&ReviewStateType::Approved, false));
        assert!(needs_body(&ReviewStateType::Comment, false));
        assert!(!needs_body(&ReviewStateType::Comment, true));
        assert!(needs_body(&ReviewStateType::RequestChanges, true));
        assert!(needs_body(&ReviewStateType::Pending, true));
    }

    /// Bug this prevents: a draft published by an unrelated approval. Forgejo makes every review
    /// part of its author's pending one, comments and all.
    #[test]
    fn a_verdict_never_publishes_the_draft_you_have() {
        let fake = fake_with(DRAFT);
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
        let fake = fake_with(&theirs);
        review(&["-a"], &fake).result.unwrap();
        assert_eq!(posts(&fake), 1);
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
        let f = testing::on(f, "GET", OWN_REF, own_ref(HEAD));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on_fn(f, "GET", REVIEWS, move |_| {
            let left = seen.load(std::sync::atomic::Ordering::SeqCst);
            testing::one_page(if left { DRAFT } else { "[]" })
        });
        let kept = Canned::json(200, r#"[{"id":1,"body":"a"},{"id":2,"body":"b"}]"#);
        let f = testing::on(f, "GET", OF_9, kept);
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

    /// Bug this prevents: an empty pending review nobody was told about, which then stands in the way
    /// of every other review. Forgejo starts it before it looks at the first comment.
    #[test]
    fn a_failure_on_the_first_comment_names_the_review_it_left() {
        const EMPTY: &str =
            r#"[{"id":9,"state":"PENDING","comments_count":0,"user":{"login":"me"}}]"#;
        let blame = Canned::json(500, r#"{"message":"blame"}"#);
        let fake = answering(&[HEAD], &["[]", "[]", EMPTY], move |_| blame.clone());
        let fake = Arc::into_inner(fake).expect("one owner");
        let fake = Arc::new(testing::on(fake, "GET", OF_9, Canned::json(200, "[]")));
        let e = review(&["-c", "--line", "README.md:2=x", "-b", "y"], &fake).result.unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("left an empty pending review of yours, 9"), "{hint}");
        assert!(hint.contains("fjo pr review delete 42"), "{hint}");
    }

    /// Bug this prevents: an answer that is not what was asked for, taken for success.
    #[test]
    fn an_answer_that_is_not_what_was_asked_is_said() {
        let odd = Canned::json(200, r#"{"id":10,"state":"PENDING","comments_count":0}"#);
        for more in [&[][..], &["--json=id"]] {
            let words = [&["--line", "README.md:2=x"], more].concat();
            let said = review(&words, &fake_answering(odd.clone()));
            let e = said.result.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let text = rendered(&e);
            assert!(text.contains("as PENDING, not COMMENT"), "{text}");
            assert!(text.contains("filed 0 of the one inline comment sent"), "{text}");
            assert!(!said.err.contains("submitted"), "{}", said.err);
            // The review is there, and a script needs its id.
            assert_eq!(said.out.contains("10"), !more.is_empty(), "{}", said.out);
        }
    }

    /// Bug this prevents: a review of a commit the pull request does not have, which Forgejo takes
    /// and whose comments nobody sees.
    #[test]
    fn commit_is_one_of_the_pull_requests_and_sent_whole() {
        let fake = fake();
        review(&["-c", "-b", "x", "--commit", "fff1111"], &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], OLDER);
        let e = review(&["-a", "--commit", "deadbee"], &fake).result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not a commit of #42"), "{e}");
        assert_eq!(posts(&fake), 1);
    }

    /// Pull request 42, whose head is `heads[n]` the n-th time it is read, and then the last of them.
    /// `drafts` are the caller's pending reviews, likewise.
    fn moving(
        heads: &'static [&'static str],
        drafts: &'static [&'static str],
    ) -> Arc<FakeTransport> {
        answering(heads, drafts, taken)
    }

    /// [`moving`], where a review sent gets `answer`.
    fn answering(
        heads: &'static [&'static str],
        drafts: &'static [&'static str],
        answer: impl Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
    ) -> Arc<FakeTransport> {
        let nth = |all: &'static [&'static str]| {
            let reads = std::sync::atomic::AtomicUsize::new(0);
            move || {
                let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                all[read.min(all.len() - 1)]
            }
        };
        let (head, draft) = (nth(heads), nth(drafts));
        let f = testing::on_fn(testing::transport(), "GET", PULL, move |_| {
            Canned::json(200, PR.replace(HEAD, head()))
        });
        let f = testing::on(f, "GET", &format!("{PULL}.diff"), Canned::text(200, DIFF));
        let f = testing::on(f, "GET", OWN_REF, own_ref(HEAD));
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on_fn(f, "GET", REVIEWS, move |_| testing::one_page(draft()));
        Arc::new(testing::on_fn(f, "POST", REVIEWS, answer))
    }

    fn rendered(e: &Error) -> String {
        forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
    }

    const NEXT: &str = "def5678000000000000000000000000000000000";

    /// Bug this prevents: an approval of commits pushed after the pull request was read. A review
    /// names the commit it is of, and a verdict is refused when that is the head no more; what was
    /// written, and how to send it, is said.
    #[test]
    fn a_verdict_is_refused_when_the_head_moved() {
        for verdict in ["-a", "-r"] {
            let fake = moving(&[HEAD, NEXT], &["[]"]);
            let e = review(&[verdict, "-b", "fine"], &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let said = rendered(&e);
            assert!(said.contains("is def5678000 now, and your review is of abc1234000"), "{said}");
            assert!(said.contains(&format!("--match-head-commit {NEXT}")), "{said}");
            assert!(said.contains("--body fine"), "{said}");
            assert_eq!(posts(&fake), 0);
        }
        // Inline comments stay with the commit whose lines they are on.
        let fake = moving(&[HEAD, HEAD, NEXT], &["[]"]);
        let e = review(&["-a", "--line", "README.md:2=x"], &fake).result.unwrap_err();
        let said = rendered(&e);
        // Not with the verdict, which could count for the new head.
        assert!(said.contains(&format!("-R o/r --commit {HEAD} --comments-file")), "{said}");
        assert!(!said.contains("--approve") && said.contains("before you give one"), "{said}");
        assert_eq!(posts(&fake), 0);
        // A comment is no verdict, and one on a commit named is of that commit.
        let fake = moving(&[HEAD, NEXT], &["[]"]);
        review(&["-c", "-b", "x"], &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], HEAD);
    }

    /// The head that was looked at can be named, and `current` is the one there is.
    #[test]
    fn match_head_commit_reviews_that_head_and_no_other() {
        for head in ["abc1234", "current"] {
            let fake = moving(&[HEAD], &["[]"]);
            review(&["-a", "--match-head-commit", head], &fake).result.unwrap();
            assert_eq!(sent(&fake)["commit_id"], HEAD);
        }
        let fake = moving(&[HEAD], &["[]"]);
        let e = review(&["-a", "--match-head-commit", "def5678"], &fake).result.unwrap_err();
        assert!(rendered(&e).contains("the head of #42 is abc1234"), "{}", rendered(&e));
        assert_eq!(posts(&fake), 0);
    }

    /// Bug this prevents: a pending review started elsewhere while the text was asked for, published
    /// by an approval that found none when it began.
    #[test]
    fn a_draft_started_while_the_review_was_written_is_met() {
        // A text that is given can take a while as well: standard input is read after the start.
        for words in [&["-a"][..], &["-a", "-b", "fine"], &["-c", "-b", "fine"]] {
            let fake = moving(&[HEAD], &["[]", DRAFT]);
            let e = review(words, &fake).result.unwrap_err();
            let said = rendered(&e);
            assert!(said.contains("you have a pending review on #42 already"), "{said}");
            assert!(said.contains(&format!("--match-head-commit {HEAD}")), "{said}");
            assert_eq!(posts(&fake), 0);
        }
    }

    const OLDER: &str = "fff1111000000000000000000000000000000000";

    /// Bug this prevents: an approval of an older commit that lets the head be merged unread.
    /// Forgejo counts one unless the branch ignores stale approvals.
    #[test]
    fn a_verdict_on_an_older_commit_is_asked_about() {
        for verdict in ["-a", "-r"] {
            let words = [verdict, "-b", "x", "--commit", "fff1111"];
            let fake = fake();
            let e = review(&words, &fake).result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            let said = e.to_string();
            assert!(said.contains("is not the head of #42") && said.contains("--yes"), "{said}");
            assert_eq!(posts(&fake), 0);
            review(&[&words[..], &["--yes"]].concat(), &fake).result.unwrap();
            assert_eq!(sent(&fake)["commit_id"], OLDER);
        }
        // The head by its name is none, until it is not the head any more.
        let named = ["-a", "--commit", &HEAD[..10]];
        review(&named, &fake()).result.unwrap();
        let commits = testing::one_page(&format!(r#"[{{"sha":"{HEAD}"}}]"#));
        let fake = Arc::into_inner(moving(&[HEAD, NEXT], &["[]"])).expect("one owner");
        let fake = Arc::new(testing::on(fake, "GET", &format!("{PULL}/commits"), commits));
        assert_eq!(review(&named, &fake).result.unwrap_err().exit_code(), 1);
        assert_eq!(posts(&fake), 0);
    }

    /// [`fake`], where the pull request's own ref is at each of `refs` in turn.
    fn behind(pr: &str, refs: &[&str]) -> Arc<FakeTransport> {
        let first = testing::on(testing::transport(), "GET", PULL, Canned::json(200, pr));
        let refs = refs.iter().map(|sha| own_ref(sha)).collect();
        let first = first.on_sequence(testing::method("GET"), OWN_REF, refs);
        fake_over(first, "[]")
    }

    /// Bug this prevents: an approval of a head whose diff was never shown. The diff is of the pull
    /// request's own ref, which Forgejo moves a while after a push.
    #[test]
    fn a_verdict_is_for_the_commit_whose_diff_was_read() {
        let line = ["--line", "README.md:2=x"];
        let approve = ["-a", "--line", "README.md:2=x"];
        let fake = behind(PR, &[OLDER]);
        let said = review(&approve, &fake);
        assert!(said.err.contains("waiting a few seconds"), "{}", said.err);
        let e = said.result.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        assert!(rendered(&e).contains("Forgejo still has fff1111000 for its diff"), "{e}");
        assert_eq!(posts(&fake), 0);
        // A comment is on the lines of the commit it was held against.
        review(&line, &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], OLDER);
        // It catches up.
        let fake = behind(PR, &[OLDER, OLDER, HEAD]);
        review(&approve, &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], HEAD);
        // Of a closed pull request it never does, and its own ref is what there is.
        let fake = behind(&PR.replace(r#""open""#, r#""closed""#), &[OLDER]);
        let said = review(&approve, &fake);
        said.result.unwrap();
        assert!(!said.err.contains("waiting"), "{}", said.err);
        assert_eq!(sent(&fake)["commit_id"], OLDER);
    }

    /// Bug this prevents: a verdict on another commit than the one asked for, or one that is stale from
    /// the start, taken for what was asked.
    #[test]
    fn a_verdict_recorded_for_another_commit_is_said() {
        for (more, why) in [
            (format!(r#""commit_id":"{OLDER}""#), "for fff1111000, not abc1234000"),
            (format!(r#""commit_id":"{HEAD}","stale":true"#), "as stale"),
        ] {
            let answer = format!(r#"{{"id":10,"state":"APPROVED",{more}}}"#);
            let said = review(&["-a"], &fake_answering(Canned::json(200, answer)));
            said.result.unwrap();
            assert!(said.err.contains(why), "{}", said.err);
            let back = "fjo pr review delete 42 --host forge.test -R o/r --review 10";
            assert!(said.err.contains(back), "{}", said.err);
        }
    }

    /// Bug this prevents: advice to delete a draft that was started elsewhere at that very moment.
    #[test]
    fn a_draft_with_other_comments_is_not_advised_to_be_deleted() {
        let blame = Canned::json(500, r#"{"message":"blame"}"#);
        let fake = answering(&[HEAD], &["[]", "[]", DRAFT], move |_| blame.clone());
        let theirs = Canned::json(200, r#"[{"id":1,"body":"a"},{"id":2,"body":"from the web"}]"#);
        let fake = Arc::into_inner(fake).expect("one owner");
        let fake = Arc::new(testing::on(fake, "GET", OF_9, theirs));
        let e = review(&["--line", "README.md:2=a"], &fake).result.unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("pr review view 42") && !hint.contains("delete"), "{hint}");
    }

    const OF_9: &str = "/api/v1/repos/o/r/pulls/42/reviews/9/comments";

    /// Bug this prevents: a push while the diff was read, so that the lines are one commit's and the
    /// review another's.
    #[test]
    fn a_head_that_moved_while_the_diff_was_read_is_refused() {
        let fake = moving(&[HEAD, NEXT], &["[]"]);
        let e = review(&["--line", "README.md:2=x"], &fake).result.unwrap_err();
        assert!(rendered(&e).contains("a push moved the head of #42"), "{}", rendered(&e));
        assert_eq!(posts(&fake), 0);
    }

    /// Bug this prevents: comments checked against one head and filed on the lines of the next,
    /// pushed in between.
    #[test]
    fn inline_comments_name_the_head_they_were_checked_against() {
        let fake = fake();
        review(&["--line", "README.md:2=x"], &fake).result.unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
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
    ) -> Result<(Vec<LineComment>, Shown)> {
        let mut pr: forgejo_model::PullRequest = serde_json::from_str(PR).unwrap();
        pr.head.as_mut().unwrap().sha = head.to_owned();
        let found = common::Found { slug: forgejo_core::types::RepoSlug::new("o", "r"), pr };
        let editor = Interact::for_test(&format!("sed -i '{script}'"));
        let api = testing::api(Arc::clone(fake));
        let diffed = place::head_diff(&api, &found).await?;
        comments_on_diff(&api, &found, diffed, &editor).await
    }

    /// Bug this prevents: a push while the editor is open moving the comments to other lines. They
    /// are sent for the commit whose diff was shown.
    #[tokio::test]
    async fn a_comment_written_in_the_editor_is_on_the_line_above_it_and_that_commit() {
        let (comments, shown) = edited("s/^+new$/&\\n# nit/", &fake(), HEAD).await.unwrap();
        let nit =
            LineComment { path: "README.md".into(), line: 2, body: "nit".into(), side: Side::New };
        assert_eq!(comments, [nit]);
        assert_eq!(shown.commit.as_deref(), Some(HEAD));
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

        let (comments, shown) = edited("s/^+new$/&\\n# nit/", &fake(), HEAD).await.unwrap();
        keep(&ReviewStateType::Approved, &comments, shown.commit.as_deref());
        let (said, text) = rescued(usage("no"));
        assert!(
            said.contains(&format!("--commit {HEAD} --approve` in place of --in-editor")),
            "{said}"
        );
        assert_eq!(comments_file::parse(&text).unwrap(), comments);

        interact::hold("typed", interact::Whence::Prompt);
        let (said, text) = rescued(usage("no"));
        assert!(
            said.contains("what you typed was not sent") && !said.contains("in place"),
            "{said}"
        );
        assert_eq!(text, "typed");
    }
}
