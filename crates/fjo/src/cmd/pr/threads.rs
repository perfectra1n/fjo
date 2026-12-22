//! `fjo pr threads`, `reply`, `resolve` and `unresolve` — the inline half of a review.
//!
//! # What a thread is
//!
//! Forgejo has no thread object. Its web UI groups the code comments on a pull request into
//! "conversations" by **review, path and line**: two reviews commenting on the same line are two
//! conversations, and a comment added to a review on a line that review already commented on joins
//! that conversation (measured on 16.0.5, by reading the `conversation-holder`s the files page
//! renders). [`group`] rebuilds exactly that grouping from the per-review comment lists, so a
//! thread here is a conversation there.
//!
//! # Two routes Forgejo does not have
//!
//! Forgejo 16 has neither a reply route nor a resolve route in its API. Both are still possible,
//! because each is really something else:
//!
//! * **A reply is a comment added to the thread's review, on the thread's line.**
//!   `POST /pulls/{n}/reviews/{id}/comments` accepts one from any account that can comment — the
//!   pull request's author adding to the reviewer's review included — and the UI renders it inside
//!   the existing conversation. That is what the web UI's own reply form does too: it posts the
//!   review's id as `reply`.
//! * **Resolving is a web route**, `POST /{owner}/{repo}/issues/resolve_conversation`, the one the
//!   "Resolve conversation" button posts to. It needs a signed-in web session rather than a token
//!   (`fjo auth login --with-password`), and goes through [`crate::web`] as `fjo project` does.
//!   Forgejo 16 has no CSRF token there: its cross-origin protection allows a request with no
//!   `Origin`, which is what a CLI sends.
//!
//! # Resolving is a property of the first comment
//!
//! The resolve route accepts *any* code comment, and resolving a reply records a resolver on that
//! reply and nothing else — the conversation stays open, because the UI only reads the first
//! comment's resolver (its button always posts the first comment's id). `resolve` and
//! `reply --resolve` therefore map the id they were given to its thread's first comment, so any
//! comment in a thread names the thread.
//!
//! # Why the pull request is needed at all
//!
//! Finding a thread's first comment, its review and its line needs the pull request's comments.
//!
//! # Shaped like every other `fjo pr` command
//!
//! The positional is the pull request — `[<number> | <url> | <branch>]`, inferred from the branch
//! you are on when left out — because that is `gh`'s rule for every targeted `pr` command, and a
//! command that breaks it is one whose muscle memory does not transfer. The comment is a flag:
//! `--to` on `reply`, a repeatable `--comment` on `resolve` and `unresolve`. A comment URL pasted
//! from the web UI (`…/pulls/42#issuecomment-7`) names both, so it works in either place.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::config::Instance;
use forgejo_core::error::Resource;
use forgejo_core::error::render::Carried;
use forgejo_core::http::{Method, redact};
use forgejo_core::types::ids::{CommentId, IssueIndex, ReviewId};
use forgejo_core::types::{OnInstance, RepoSlug, written_as_url};
use forgejo_core::web::WebBody;
use forgejo_core::{Error, Result};
use forgejo_model::{CreatePullReviewComment, PullReviewComment, ReviewStateType, User};
use futures::StreamExt;

use super::common;
use super::review::create::Side;
use crate::args::{PrRef, PrSelector};
use crate::cmd::diff_view::Look;
use crate::cmd::support::render::Blank;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, BodyOpts, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::runtime::Runtime;

// ---------------------------------------------------------------------------------------- threads

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the inline review threads on a pull request.

Each thread is headed by its location and the id of its first comment. Pass that id,
or the id of any comment in the thread, to `fjo pr reply` and `fjo pr resolve`.

  fjo pr threads
  fjo pr threads 42 --unresolved
  fjo pr threads 42 --review 9
  fjo pr threads --json id,path,position,body,resolver")]
pub struct ThreadsArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Only threads nobody has resolved
    #[arg(long, conflicts_with = "resolved")]
    pub unresolved: bool,

    /// Only resolved threads
    #[arg(long)]
    pub resolved: bool,

    /// Only the threads of this review, from `fjo pr review list` (your pending one included)
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: Option<ReviewId>,
}

pub async fn run_threads(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ThreadsArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let all = match args.review {
        // One request, which also answers with a pending review's comments to its author.
        Some(id) => group(
            api.repo()
                .get_pull_review_comments(
                    &found.slug.owner,
                    &found.slug.name,
                    found.index(),
                    id.get(),
                )
                .await
                .map_err(|e| super::review::read::missing_review(e, &found, id))?,
        ),
        None => load(&api, &found.slug, found.index()).await?,
    };
    let threads: Vec<Thread> = all.into_iter().filter(|t| keep(t, args)).collect();

    // The API's own comment objects, thread by thread: a script groups them by
    // `pull_request_review_id`, `path` and `position` the same way this file does, and
    // invented thread fields would be the one shape `--json` promises never to produce.
    if emit.machine() {
        let flat: Vec<&PullReviewComment> = threads.iter().flat_map(|t| &t.comments).collect();
        return emit.json(&flat);
    }
    if threads.is_empty() {
        support::empty_note(rt.term(), "review threads");
    }
    let drawn = *emit.term();
    emit.text(&render(&threads, &drawn))
}

fn keep(thread: &Thread, args: &ThreadsArgs) -> bool {
    let resolved = thread.resolver().is_some();
    !(args.unresolved && resolved || args.resolved && !resolved)
}

// ------------------------------------------------------------------------------------------ reply

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reply to an inline review comment.

Name the comment with --to: an id from `fjo pr threads`, or a comment URL copied from
the web UI. A comment URL may also be given in place of the pull request, since it names
both. The reply joins that comment's thread. With --resolve, the thread is resolved afterwards,
which needs a web session: see `fjo auth login --with-password`.

  fjo pr reply --to 123 -b 'fixed in 4f2e1c9'
  fjo pr reply 42 --to 123 --resolve -b 'renamed, as suggested'
  fjo pr reply https://git.example.org/o/r/pulls/42#issuecomment-123 -F reply.md")]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct ReplyArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    // As typed: a comment URL is read from the text itself, and only the masked form is kept.
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// The comment to reply to: an id from `fjo pr threads`, or a comment URL
    #[arg(long, value_name = "COMMENT")]
    pub to: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Resolve the thread after replying
    #[arg(long)]
    pub resolve: bool,
}

/// The one comment `pr reply` answers, and the pull request named with it, read from the flags
/// before the runtime exists.
pub(crate) fn reply_target(globals: &GlobalOpts, args: &ReplyArgs) -> Result<Named> {
    let named = targets(globals, args.pr.as_deref(), args.to.as_slice(), "--to")?;
    if named.refs.len() != 1 {
        return Err(support::usage("a reply answers one comment; pass --to once"));
    }
    Ok(named)
}

/// Reply to the comment [`reply_target`] read from the flags before the runtime existed, once
/// its URLs are checked against the instance `rt` talks to.
pub(crate) async fn run_reply(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &ReplyArgs,
    named: Named,
    emit: &mut Emit,
) -> Result<()> {
    let mut checked = named.on(rt.host())?;
    let Ok([target]) = <[CommentRef; 1]>::try_from(std::mem::take(&mut checked.refs)) else {
        return Err(support::usage("a reply answers one comment; pass --to once"));
    };
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, checked.selector.as_ref()).await?;

    // Found before anything is asked for, so a mistyped comment id costs no reply to type again.
    let threads = load(&api, &found.slug, found.index()).await?;
    let thread = thread_of(&threads, target.id).ok_or_else(|| not_a_thread(target.id, &found))?;

    if args.resolve && thread.resolver().is_none() {
        crate::web::require_session(rt)?;
    }

    // The whole buffer: a reply has no title for an editor's first line to become.
    let body = match args.body.read(rt, "", support::Ext::Markdown)? {
        Some(b) if !b.trim().is_empty() => b,
        _ if support::can_prompt(rt) => {
            support::interact::ask(support::interact::Needed::Flag("--body"), "Reply", None)?
        }
        _ => return Err(support::missing("-b/--body or -F/--body-file", "a reply body")),
    };
    if body.trim().is_empty() {
        return Err(support::interact::cancelled());
    }

    let root = thread.root();
    let reply = api
        .repo()
        .create_pull_review_comment(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            root.pull_request_review_id,
            &reply_to(root, body),
        )
        .await?;
    support::interact::delivered();

    let ended = if args.resolve {
        set_resolved(rt, &found.slug, thread, true).await.map_err(|e| {
            let mut steps = Steps::default();
            steps.done(format!("the reply was added ({})", reply.html_url));
            let retry = resolving(globals, &found, true, &[thread]);
            steps.failed(format!("resolve the thread of comment {}", root.id), e, [retry])
        })
    } else {
        Ok(())
    };
    // A script needs the reply's id either way, and an output that cannot be written does not keep
    // the thread from being resolved.
    support::print_and_end(ended, || {
        if emit.machine() { emit.json(&reply) } else { emit.line(&reply.html_url) }
    })
}

// ------------------------------------------------------------------------------ resolve/unresolve

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Resolve inline review threads.

Name each thread with --comment: the id of any comment in it, from `fjo pr threads`, or
a comment URL. A comment URL may also be given in place of the pull request. Forgejo has no API route for this, so it needs a web
session: see `fjo auth login --with-password`.

  fjo pr resolve --comment 123
  fjo pr resolve 42 --comment 123 --comment 130
  fjo pr resolve https://git.example.org/o/r/pulls/42#issuecomment-123")]
pub struct ResolveArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    // As typed: a comment URL is read from the text itself, and only the masked form is kept.
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// A comment in the thread: an id from `fjo pr threads`, or a comment URL. Repeatable
    #[arg(long = "comment", value_name = "COMMENT")]
    pub comments: Vec<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen resolved inline review threads.

  fjo pr unresolve --comment 123
  fjo pr unresolve 42 --comment 123")]
pub struct UnresolveArgs {
    #[command(flatten)]
    pub inner: ResolveArgs,
}

/// Resolve (or, with `resolve` false, reopen) the threads [`targets`] named, which it read from
/// the flags before the runtime existed.
pub(crate) async fn run_resolve(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    named: Named,
    resolve: bool,
) -> Result<()> {
    let checked = named.on(rt.host())?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, checked.selector.as_ref()).await?;
    let targets = checked.refs;
    let threads = load(&api, &found.slug, found.index()).await?;

    // Every id is checked before anything is written, so a typo in the third id does not leave
    // the first two resolved and the user unsure which were.
    let mut chosen: Vec<&Thread> = Vec::new();
    for target in &targets {
        let thread =
            thread_of(&threads, target.id).ok_or_else(|| not_a_thread(target.id, &found))?;
        if !chosen.iter().any(|t| t.root().id == thread.root().id) {
            chosen.push(thread);
        }
    }
    // The threads are independent, so a dry run previews every one of them.
    let mut withheld = None;
    let mut steps = Steps::default();
    let (verb, done) = if resolve { ("resolve", "resolved") } else { ("reopen", "reopened") };
    for (i, thread) in chosen.iter().enumerate() {
        let id = thread.root().id;
        match set_resolved(rt, &found.slug, thread, resolve).await {
            Ok(()) => steps.done(format!("the thread of comment {id} is {done}")),
            Err(e) if forgejo_core::dry_run::withheld(&e) => withheld = withheld.or(Some(e)),
            Err(e) => {
                let retry = resolving(globals, &found, resolve, &chosen[i..]);
                return Err(steps.failed(format!("{verb} the thread of comment {id}"), e, [retry]));
            }
        }
    }
    withheld.map_or(Ok(()), Err)
}

/// The command that resolves (or reopens) `threads` of the pull request `found`.
fn resolving(
    globals: &GlobalOpts,
    found: &common::Found,
    resolve: bool,
    threads: &[&Thread],
) -> Carried {
    let words = if resolve { "pr resolve" } else { "pr unresolve" };
    let cmd = support::Reach::of(globals)
        .in_repo(words, &found.slug)
        .operand(&found.pr.number.to_string());
    let ids = threads.iter().map(|t| t.root().id.to_string());
    ids.fold(cmd, |cmd, id| cmd.flag_value("--comment", &id)).into()
}

/// A reply: a comment in the thread's review, on the thread's line and side.
pub(crate) fn reply_to(root: &PullReviewComment, body: String) -> CreatePullReviewComment {
    let new_side = root.position > 0;
    let line = |n: u64| i64::try_from(n).ok();
    CreatePullReviewComment {
        path: Some(root.path.clone()),
        body: Some(body),
        new_position: if new_side { line(root.position) } else { None },
        old_position: if new_side { None } else { line(root.original_position) },
        // Forgejo shows a comment under the last line of its range, so without this a reply to a
        // comment on several lines is a conversation of its own.
        extra_lines_count: (root.extra_lines_count > 0).then_some(root.extra_lines_count),
    }
}

/// Resolve or reopen `thread` through its first comment, the only one the server's state reads.
async fn set_resolved(
    rt: &mut Runtime,
    slug: &RepoSlug,
    thread: &Thread,
    resolve: bool,
) -> Result<()> {
    let root = thread.root();
    let place = location(root);
    if thread.resolver().is_some() == resolve {
        let already = if resolve { "already resolved" } else { "not resolved" };
        support::note(rt.term(), &format!("{place} (comment {}) is {already}", root.id));
        return Ok(());
    }
    let path = format!("{}/{}/issues/resolve_conversation", slug.owner, slug.name);
    let form = WebBody::Form(resolve_form(root.id, resolve));
    // Success is the re-rendered conversation, as HTML; a refusal is a 400 or 500 page. A lapsed
    // session has already been renewed, or reported, by the time this returns.
    crate::web::submit(rt, Method::POST, &path, form)
        .await
        .map_err(|e| e.with_hint(format!("this was about comment {}", root.id)))?;
    let done = if resolve { "Resolved" } else { "Reopened" };
    support::note(rt.term(), &format!("{done} {place} (comment {})", root.id));
    Ok(())
}

/// The form the "Resolve conversation" button posts.
///
/// `origin` only chooses which partial the server renders back; `diff` is what the files page
/// sends. `action` is case-sensitive: anything but `Resolve` or `UnResolve` is a 400.
pub(crate) fn resolve_form(comment: i64, resolve: bool) -> Vec<(String, String)> {
    let action = if resolve { "Resolve" } else { "UnResolve" };
    [("origin", "diff"), ("action", action), ("comment_id", &comment.to_string())]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// The id is the comment's alone, a name the headline can show as one; the pull request it was
/// looked for on is the hint.
fn not_a_thread(id: CommentId, found: &common::Found) -> Error {
    support::not_found(Resource::ReviewComment, id, &found.slug)
        .with_hint(format!("no review thread on #{} holds comment {id}", found.pr.number))
}

// ---------------------------------------------------------------------------------- the grouping

/// One conversation: comments on one line, in one review, oldest first.
#[derive(Debug)]
pub(crate) struct Thread {
    pub comments: Vec<PullReviewComment>,
}

impl Thread {
    /// The first comment, which carries the thread's resolved state.
    pub fn root(&self) -> &PullReviewComment {
        &self.comments[0]
    }

    pub fn resolver(&self) -> Option<&User> {
        self.root().resolver.as_ref()
    }
}

/// Every inline thread on the pull request, oldest first.
///
/// `PENDING` reviews are skipped: they are the caller's own unsubmitted draft, nobody else can
/// see them, and a thread in one cannot be replied to or resolved. A review with no comments costs
/// no request.
pub(crate) async fn load(api: &Api, slug: &RepoSlug, index: i64) -> Result<Vec<Thread>> {
    let query = forgejo_client::query::RepoListPullReviewsQuery::default();
    let mut stream = api.repo().list_pull_reviews(&slug.owner, &slug.name, index, &query);
    let mut comments = Vec::new();
    while let Some(review) = stream.next().await {
        let review = review?;
        if review.state == ReviewStateType::Pending || review.comments_count == 0 {
            continue;
        }
        comments.extend(
            api.repo()
                .get_pull_review_comments(&slug.owner, &slug.name, index, review.id.get())
                .await?,
        );
    }
    Ok(group(comments))
}

/// The lines a comment is on, in the diff it was written on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lines {
    pub side: Side,
    pub first: i64,
    pub last: i64,
}

/// The lines `comment` is on; `None` for one without any.
///
/// Its `position` is not the line of the diff. Forgejo looks up the commit that last changed the
/// line, and records the number the line had there (`CreateCodeCommentKnownReviewID` in
/// `services/pull/review.go`), which is another once a commit after it added lines above. The
/// `diff_hunk` is cut from the diff itself to end at the comment's last line, so its header gives
/// the number. A comment stored without one leaves only the position.
pub(crate) fn lines_of(comment: &PullReviewComment) -> Option<Lines> {
    let (side, recorded) = match (comment.position, comment.original_position) {
        (0, 0) => return None,
        (0, old) => (Side::Old, old),
        (new, _) => (Side::New, new),
    };
    let more = comment.extra_lines_count.max(0);
    let recorded = || i64::try_from(recorded).ok()?.checked_add(more);
    let last = hunk_end(&comment.diff_hunk, side).or_else(recorded)?;
    Some(Lines { side, first: (last - more).max(1), last })
}

/// The number, on `side`, of the last line in `hunk`.
fn hunk_end(hunk: &str, side: Side) -> Option<i64> {
    let (header, lines) = hunk.split_once('\n')?;
    let (old, rest) = header.strip_prefix("@@ -")?.split_once(" +")?;
    let range = if side == Side::New { rest.split_once(' ')?.0 } else { old };
    let (first, count) = range.split_once(',').unwrap_or((range, "1"));
    let (first, count): (i64, i64) = (first.parse().ok()?, count.parse().ok()?);
    let other = if side == Side::New { '-' } else { '+' };
    let (mut here, mut marks) = (0, 0);
    for line in lines.lines() {
        if line.starts_with('\\') {
            marks += 1;
        } else if !line.starts_with(other) {
            here += 1;
        }
    }
    // Where Forgejo shortens a hunk it counts a `\ No newline at end of file` as a line, and
    // starts the hunk one too early for it.
    let here = if count == here + marks { count } else { here };
    (here > 0).then_some(first + here - 1)
}

/// Group comments the way Forgejo's UI does: by review, path and the last line of the range.
///
/// `position` and `original_position` together are the line: Forgejo reports a comment on the new
/// side in the first and one on the old side in the second, so the pair distinguishes line 7 of
/// the new file from line 7 of the old.
pub(crate) fn group(mut comments: Vec<PullReviewComment>) -> Vec<Thread> {
    comments.sort_by_key(|c| c.id);
    let last = |c: &PullReviewComment| {
        let line = c.position.max(c.original_position);
        line.saturating_add(c.extra_lines_count.try_into().unwrap_or(0))
    };
    let mut threads: Vec<Thread> = Vec::new();
    for comment in comments {
        let same = |t: &&mut Thread| {
            let r = t.root();
            r.pull_request_review_id == comment.pull_request_review_id
                && r.path == comment.path
                && (r.position == 0) == (comment.position == 0)
                && last(r) == last(&comment)
        };
        match threads.iter_mut().find(same) {
            Some(thread) => thread.comments.push(comment),
            None => threads.push(Thread { comments: vec![comment] }),
        }
    }
    threads
}

/// The thread that comment `id` belongs to.
pub(crate) fn thread_of(threads: &[Thread], id: CommentId) -> Option<&Thread> {
    threads.iter().find(|t| t.comments.iter().any(|c| c.id == id.get()))
}

/// `src/lib.rs:12`, `src/lib.rs:12-14` for a comment on several lines, or `src/lib.rs:7 (old)` for
/// one on a removed line.
pub(crate) fn location(comment: &PullReviewComment) -> String {
    let path = &comment.path;
    let Some(Lines { side, first, last }) = lines_of(comment) else {
        return path.clone();
    };
    let lines = if first < last { format!("{first}-{last}") } else { last.to_string() };
    match side {
        Side::New => format!("{path}:{lines}"),
        Side::Old => format!("{path}:{lines} (old)"),
    }
}

// --------------------------------------------------------------------------------- the selectors

/// A comment as the user named it: a bare id, or a URL that also names the pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentRef {
    pub id: CommentId,
    /// The pull request URL the comment URL was under, without its fragment.
    pub pr_url: Option<PrSelector>,
}

impl CommentRef {
    /// `123`, or `https://host/o/r/pulls/42#issuecomment-123` (or scheme-relative,
    /// `//host/…`).
    pub fn parse(raw: &str) -> Result<Self> {
        if written_as_url(raw) {
            let (pr_url, fragment) = raw.split_once('#').unwrap_or((raw, ""));
            let id = fragment.strip_prefix("issuecomment-").and_then(|n| n.parse().ok());
            let pr = pr_url.parse::<PrSelector>().ok();
            return match (id, pr) {
                (Some(id), Some(pr)) if matches!(pr.named(), PrRef::Url(_)) => {
                    Ok(Self { id, pr_url: Some(pr) })
                }
                _ => Err(support::usage(format!(
                    "{:?} is not a review comment URL; expected one ending in \
                     /pulls/<n>#issuecomment-<id>",
                    redact::typed(raw)
                ))),
            };
        }
        raw.parse().map(|id| Self { id, pr_url: None }).map_err(|_| {
            support::usage(format!("{:?} is not a comment id or a comment URL", redact::typed(raw)))
        })
    }
}

/// The instance, repository and number a pull request URL names, once its instance is checked
/// against `host`; `None` for a selector that is not a URL.
fn url_of(selector: &PrSelector, host: &Instance) -> Result<Option<OnInstance<IssueIndex>>> {
    match selector.named() {
        PrRef::Url(url) => url.clone().on(host).map(Some),
        PrRef::Number(_) | PrRef::Branch(_) => Ok(None),
    }
}

/// The pull request and the comments a command was given, read but not yet checked against the
/// instance the command talks to: [`Named::on`] does that.
#[derive(Debug)]
pub(crate) struct Named {
    selector: Option<PrSelector>,
    refs: Vec<CommentRef>,
}

/// The pull request selector and the comments from the positional and the comment flags, as
/// written: [`Named::on`] then checks that they are on this instance and name one pull request.
///
/// A comment URL in the pull request's slot is taken apart into both, because it is what people
/// paste. It is read from `positional` as typed, not from a selector's masked text: masking a
/// `?token=…` in the query takes the `#issuecomment-` anchor after it along with the value. Read
/// before the command connects anywhere, so a malformed comment is a usage error whatever the
/// configuration.
pub(crate) fn targets(
    globals: &GlobalOpts,
    positional: Option<&str>,
    flagged: &[String],
    flag: &str,
) -> Result<Named> {
    let mut refs = flagged.iter().map(|c| CommentRef::parse(c)).collect::<Result<Vec<_>>>()?;
    let mut selector = positional.map(str::parse::<PrSelector>).transpose()?;
    if let Some(raw) = positional.filter(|p| written_as_url(p) && p.contains("#issuecomment-")) {
        let named = CommentRef::parse(raw)?;
        selector.clone_from(&named.pr_url);
        refs.insert(0, named);
    }
    if refs.is_empty() {
        let list = support::Reach::of(globals).typed("pr threads");
        let list = match &selector {
            Some(pr) => list.operand(pr.as_str()),
            None => list,
        };
        return Err(support::usage(format!(
            "name the comment with {flag}, or pass a comment URL; `{list}` lists the ids"
        )));
    }
    Ok(Named { selector, refs })
}

/// The pull request and the comments, checked against the instance: what [`Named::on`] answers.
#[derive(Debug)]
pub(crate) struct Checked {
    /// The pull request selector for `common::find`.
    pub selector: Option<PrSelector>,
    /// The comments, in the order given.
    pub refs: Vec<CommentRef>,
}

impl Named {
    /// The pull request selector for `common::find`, and the comments, once every URL among
    /// them is checked against `host` and they all name one pull request.
    ///
    /// Every URL, the selector's and each comment's, must be on `host`: a comment URL on another
    /// instance is refused as a pull request URL there is, rather than its id looked up on this
    /// one. Everything that names the pull request must agree. Two comment URLs on different
    /// pull requests, or a URL against a different number, are refused rather than letting one
    /// silently win. A *branch* next to a comment URL is refused outright: telling whether they
    /// agree would take a lookup, and passing both is never needed.
    ///
    /// A number next to a comment URL is that URL's pull request, in the URL's repository: the
    /// comment ids mean nothing in the one a checkout suggests. `-R` naming another is refused
    /// where the URL's repository is resolved
    /// ([`Runtime::repo_of_url`](crate::runtime::Runtime::repo_of_url)).
    pub(crate) fn on(self, host: &Instance) -> Result<Checked> {
        let Self { selector, refs } = self;
        let mut urls = Vec::new();
        for url in refs.iter().filter_map(|r| r.pr_url.as_ref()) {
            urls.push(url_of(url, host)?);
        }
        let chosen = match selector.as_ref() {
            Some(chosen) => Some((chosen, url_of(chosen, host)?)),
            None => None,
        };

        // One pull request: the same instance, compared as host keys, and the same repository,
        // compared as Forgejo compares them (`Them/Proj` is `them/proj`).
        let same =
            |a: &Option<OnInstance<IssueIndex>>, b: &Option<OnInstance<IssueIndex>>| match (a, b) {
                (Some(a), Some(b)) => {
                    a.host == b.host && a.slug.same_repo(&b.slug) && a.page == b.page
                }
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            };
        let Some((first, rest)) = urls.split_first() else {
            return Ok(Checked { selector, refs });
        };
        if rest.iter().any(|u| !same(u, first)) {
            return Err(support::usage("the comment URLs are on different pull requests"));
        }
        let url = || refs.iter().find_map(|r| r.pr_url.clone());
        let Some((chosen, checked)) = chosen else {
            return Ok(Checked { selector: url(), refs });
        };
        let (agrees, selector) = match chosen.named() {
            PrRef::Url(_) => (same(&checked, first), selector.clone()),
            PrRef::Number(index) => (first.as_ref().is_some_and(|u| u.page == *index), url()),
            PrRef::Branch(_) => (false, None),
        };
        if !agrees {
            return Err(support::usage(format!(
                "{chosen} and the comment URL name different pull requests; pass one of them"
            )));
        }
        Ok(Checked { selector, refs })
    }
}

// ------------------------------------------------------------------------------------- rendering

/// Threads, each headed by its location, its first comment's id and its state.
///
/// Not a `Table`, for the reason `pr view --comments` gives: the bodies are prose, and a table
/// would truncate the text the command is run to read. Bodies and paths are sanitised the way
/// `pr diff` sanitises a diff — both are text somebody else chose.
pub(crate) fn render(threads: &[Thread], term: &Term) -> String {
    let dim = style_by_name("gray").unwrap_or_default();
    let bold = style_by_name("bold").unwrap_or_default();
    let green = style_by_name("green").unwrap_or_default();
    let yellow = style_by_name("yellow").unwrap_or_default();
    let look = Look::new(term, false);
    let mut out = String::new();
    for (n, thread) in threads.iter().enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let root = thread.root();
        out.push_str(&paint(term, bold, &look.text(&location(root))));
        out.push_str(&paint(term, dim, &format!(" · comment {} · ", root.id)));
        out.push_str(&match thread.resolver() {
            Some(who) => paint(term, green, &look.text(&format!("resolved by {}", who.login))),
            None => paint(term, yellow, "unresolved"),
        });
        out.push('\n');
        for line in hunk_tail(&root.diff_hunk) {
            out.push_str(&paint(term, dim, &format!("  │ {}\n", look.text(line))));
        }
        for comment in &thread.comments {
            let who = comment.user.as_ref().map(|u| u.login.as_str()).unwrap_or_default();
            let when = support::render::ago(comment.created_at.as_ref(), Blank::Empty);
            let meta = if when.is_empty() {
                format!(" • comment {}\n", comment.id)
            } else {
                format!(" • {when} • comment {}\n", comment.id)
            };
            out.push_str(&format!("  {}", paint(term, bold, &look.text(who))));
            out.push_str(&paint(term, dim, &meta));
            for line in look.text(&comment.body).lines() {
                out.push_str(&format!("    {line}\n"));
            }
        }
    }
    out
}

/// The last three lines of a hunk — the line commented on, and two of context above it.
///
/// Forgejo's hunk ends at the commented line, so the tail is the part worth showing; the whole hunk
/// can run to dozens of lines.
fn hunk_tail(hunk: &str) -> Vec<&str> {
    let lines: Vec<&str> = hunk.lines().filter(|l| !l.starts_with("@@")).collect();
    lines[lines.len().saturating_sub(3)..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::transport::Canned;

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no review
    /// comment "7 on #12"`. The id is the comment's; the pull request is the hint.
    #[test]
    fn a_comment_that_starts_no_thread_is_named_by_its_id() {
        let found = common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: forgejo_model::PullRequest { number: IssueIndex::new(12), ..Default::default() },
        };
        let e = not_a_thread(CommentId::new(7), &found);
        let forgejo_core::ErrorKind::ResourceNotFound { id, .. } = e.kind() else {
            panic!("{e:?}")
        };
        assert_eq!(id, "7");
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(!text.contains('"'), "{text}");
        assert!(text.contains("no review thread on #12 holds comment 7"), "{text}");
    }

    fn comment(
        id: i64,
        review: i64,
        path: &str,
        new: u64,
        old: u64,
        who: &str,
    ) -> PullReviewComment {
        PullReviewComment {
            id,
            pull_request_review_id: review,
            path: path.to_owned(),
            position: new,
            original_position: old,
            body: format!("comment {id}"),
            user: Some(User { login: who.to_owned(), ..User::default() }),
            ..PullReviewComment::default()
        }
    }

    fn resolved(mut c: PullReviewComment, by: &str) -> PullReviewComment {
        c.resolver = Some(User { login: by.to_owned(), ..User::default() });
        c
    }

    /// Bug this prevents: a reply by the pull request's author shown as a thread of its own. It
    /// lands in the reviewer's review on the same line, and that is what makes it one conversation.
    #[test]
    fn a_reply_joins_its_thread_and_a_second_review_starts_another() {
        let threads = group(vec![
            comment(6, 1, "f.txt", 2, 0, "bob"),
            comment(2, 1, "f.txt", 2, 0, "bob"),
            comment(4, 1, "f.txt", 2, 0, "alice"),
            comment(8, 2, "f.txt", 2, 0, "carol"),
            comment(9, 1, "f.txt", 3, 0, "bob"),
        ]);
        let ids: Vec<Vec<i64>> =
            threads.iter().map(|t| t.comments.iter().map(|c| c.id).collect()).collect();
        assert_eq!(ids, vec![vec![2, 4, 6], vec![8], vec![9]]);
    }

    /// Line 7 of the old file and line 7 of the new one are different lines.
    #[test]
    fn the_old_and_new_side_of_the_same_number_are_different_threads() {
        let threads =
            group(vec![comment(1, 1, "f.txt", 7, 0, "bob"), comment(2, 1, "f.txt", 0, 7, "bob")]);
        assert_eq!(threads.len(), 2);
        assert_eq!(location(threads[0].root()), "f.txt:7");
        assert_eq!(location(threads[1].root()), "f.txt:7 (old)");
    }

    /// Bug this prevents: the line a comment had in the commit that wrote it given as its line in
    /// the diff.
    #[test]
    fn a_comments_line_is_the_one_its_hunk_ends_at() {
        let at = |new: u64, old: u64, more: i64, hunk: &str| {
            let mut c = comment(1, 1, "f", new, old, "bob");
            (c.extra_lines_count, c.diff_hunk) = (more, hunk.to_owned());
            location(&c)
        };
        assert_eq!(at(3, 0, 0, "@@ -8,3 +10,4 @@ fn x\n a\n-b\n+c\n+d"), "f:12");
        assert_eq!(at(3, 0, 1, "@@ -8,3 +10,4 @@\n a\n-b\n+c\n+d"), "f:11-12");
        assert_eq!(at(0, 3, 0, "@@ -8,3 +10,4 @@\n a\n+x\n-b"), "f:9 (old)");
        assert_eq!(at(3, 0, 0, "@@ -0,0 +1 @@\n+c"), "f:1");
        // Shortened after a mark, which Forgejo counts: lines 10 to 12 are `b`, `c` and `d`.
        let marked = "@@ -8,2 +9,4 @@\n-a\n\\ No newline at end of file\n+b\n+c\n+d";
        assert_eq!(at(3, 0, 0, marked), "f:12");
        // Without a hunk, or with one that says nothing, there is only what was recorded.
        for hunk in ["", "@@", "@@ -1 +1", "nonsense\n+x"] {
            assert_eq!(at(3, 0, 2, hunk), "f:3-5", "{hunk:?}");
        }
        assert_eq!(at(0, 0, 0, ""), "f");
    }

    /// A reply to a comment on several lines is one of its thread only with the same last line.
    #[test]
    fn a_reply_to_a_range_is_on_the_range() {
        let mut root = comment(1, 1, "f", 3, 0, "bob");
        root.extra_lines_count = 2;
        let reply = reply_to(&root, "ok".into());
        assert_eq!((reply.new_position, reply.extra_lines_count), (Some(3), Some(2)));
        let elsewhere = comment(2, 1, "f", 3, 0, "ann");
        assert_eq!(group(vec![root.clone(), elsewhere]).len(), 2);
        let mut same = comment(3, 1, "f", 3, 0, "ann");
        same.extra_lines_count = 2;
        assert_eq!(group(vec![root.clone(), same]).len(), 1);
        root.extra_lines_count = 0;
        assert_eq!(reply_to(&root, "ok".into()).extra_lines_count, None);
    }

    /// Bug this prevents: resolving a reply sets a resolver on the reply and leaves the
    /// conversation open, because the UI reads the first comment only (measured on 16.0.5). Any id in a
    /// thread must find the thread, and the thread's state must be its first comment's.
    #[test]
    fn any_comment_names_the_thread_and_only_the_first_carries_its_state() {
        let threads = group(vec![
            comment(2, 1, "f.txt", 2, 0, "bob"),
            resolved(comment(4, 1, "f.txt", 2, 0, "alice"), "alice"),
        ]);
        let thread = thread_of(&threads, CommentId::new(4)).expect("the reply's thread");
        assert_eq!(thread.root().id, 2);
        assert!(thread.resolver().is_none(), "a resolved reply does not resolve the thread");
        assert!(thread_of(&threads, CommentId::new(99)).is_none());
    }

    #[test]
    fn a_comment_is_named_by_id_or_by_the_url_the_web_ui_gives_it() {
        assert_eq!(
            CommentRef::parse("123").unwrap(),
            CommentRef { id: CommentId::new(123), pr_url: None }
        );
        let url = CommentRef::parse("https://git.example.org/o/r/pulls/42#issuecomment-7").unwrap();
        assert_eq!(url.id, CommentId::new(7));
        assert_eq!(
            url.pr_url.as_ref().map(PrSelector::as_str),
            Some("https://git.example.org/o/r/pulls/42")
        );
        for bad in
            ["abc", "#123", "https://git.example.org/o/r/pulls/42", "https://x/o/r#issuecomment-1"]
        {
            assert_eq!(CommentRef::parse(bad).unwrap_err().exit_code(), 2, "{bad}");
        }
    }

    /// A scheme-relative comment URL is a comment URL, as it is a pull request URL everywhere
    /// else, in either slot.
    #[test]
    fn a_scheme_relative_comment_url_is_a_comment_url() {
        let url = "//h/o/r/pulls/42#issuecomment-7";
        let parsed = CommentRef::parse(url).unwrap();
        assert_eq!(parsed.id, CommentId::new(7));
        assert_eq!(parsed.pr_url.as_ref().map(PrSelector::as_str), Some("//h/o/r/pulls/42"));
        let (pr, refs) = on(Some(url), &[], "--to").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("//h/o/r/pulls/42"), vec![7]));
    }

    /// Bug this prevents: a comment URL whose query carries a secret (`?token=…`) not read as a
    /// comment URL in the pull request's slot. The slot was read from the masked text, where
    /// masking the query's value had swallowed the `#issuecomment-` anchor after it.
    #[test]
    fn a_comment_url_with_a_secret_query_is_read_from_what_was_typed() {
        use std::sync::Arc;

        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":1,"html_url":"https://forge.test/o/r/pulls/1"}"#;
        let comments = "/api/v1/repos/o/r/pulls/1/reviews/9/comments";
        let fake = [
            ("GET", "/api/v1/repos/o/r/pulls/1", pr),
            (
                "GET",
                comments,
                r#"[{"id":2,"pull_request_review_id":9,"path":"f.txt","position":1}]"#,
            ),
            ("POST", comments, r#"{"id":3,"html_url":"https://forge.test/o/r/pulls/1"}"#),
        ]
        .into_iter()
        .fold(FakeTransport::new(), |fake, (method, path, body)| {
            testing::on(fake, method, path, Canned::json(200, body))
        });
        let reviews = r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#;
        let fake =
            Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls/1/reviews", |call| {
                testing::paged(call, reviews)
            }));
        let url = "https://forge.test/o/r/pulls/1?token=abc#issuecomment-2";
        testing::run_argv(&["pr", "reply", url, "-b", "hi"], fake.clone(), testing::checkout)
            .expect("a reply to comment 2");
        let posted = testing::calls(&fake, "POST", comments);
        assert_eq!(posted.len(), 1, "{:?}", fake.calls());
    }

    /// Bug this prevents: a refused comment echoing the password of the URL it was typed as.
    #[test]
    fn a_refused_comment_is_quoted_masked() {
        for bad in [
            "https://user:pass@h/o/r/pulls/42",
            "https://user:pass@h/o/r/issues/1#issuecomment-2",
            "user:pass@h/o/r/pulls/1#issuecomment-2",
            " //user:pass@h/o/r/pulls/1#issuecomment-x",
        ] {
            let e = CommentRef::parse(bad).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad}: {e}");
            assert!(!e.to_string().contains("pass"), "{bad}: {e}");
            assert!(e.to_string().contains("<redacted>@h/o/r"), "{bad}: {e}");
        }
    }

    fn ids(refs: &[CommentRef]) -> Vec<i64> {
        refs.iter().map(|r| r.id.get()).collect()
    }

    fn typed(pr: Option<&PrSelector>) -> Option<&str> {
        pr.map(PrSelector::as_str)
    }

    /// [`targets`], checked against `h`, the instance the tests' URLs are on.
    fn on(
        positional: Option<&str>,
        flagged: &[String],
        flag: &str,
    ) -> Result<(Option<PrSelector>, Vec<CommentRef>)> {
        let checked = targets(&GlobalOpts::default(), positional, flagged, flag)?
            .on(&Instance::alone("h").expect("a host"))?;
        Ok((checked.selector, checked.refs))
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    /// `gh`'s shape: the pull request is the positional, inferred when absent, and the comment is
    /// a flag.
    #[test]
    fn the_pull_request_is_the_positional_and_the_comment_a_flag() {
        let (pr, refs) = on(Some("42"), &strings(&["123", "130"]), "--comment").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("42"), vec![123, 130]));
        let (pr, refs) = on(None, &strings(&["123"]), "--to").unwrap();
        assert_eq!((pr, ids(&refs)), (None, vec![123]));
        let e = on(Some("42"), &[], "--to").unwrap_err();
        assert!(e.to_string().contains("--to"), "{e}");
    }

    /// Bug this prevents: `fjo pr reply` telling its user to run `gea pr threads`, the
    /// command of a different tool.
    #[test]
    fn the_missing_comment_hint_names_the_running_tool() {
        let hint =
            targets(&GlobalOpts::default(), Some("42"), &[], "--to").unwrap_err().to_string();
        assert!(hint.contains("`fjo pr threads 42`"), "{hint}");
        assert!(!hint.contains("gea pr threads"), "{hint}");
    }

    /// A pasted comment URL is both arguments at once, in either slot.
    #[test]
    fn a_comment_url_names_the_pull_request_and_the_comment() {
        let url = "https://h/o/r/pulls/1#issuecomment-2";
        let (pr, refs) = on(Some(url), &[], "--to").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2]));
        let (pr, refs) = on(None, &strings(&[url, "5"]), "--comment").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2, 5]));
        let (pr, _) = on(Some("1"), &strings(&[url]), "--comment").unwrap();
        assert_eq!(typed(pr.as_ref()), Some("https://h/o/r/pulls/1"), "in the URL's repository");
    }

    /// Two names for the pull request that disagree must not quietly pick one.
    #[test]
    fn disagreeing_names_for_the_pull_request_are_refused() {
        let one = "https://h/o/r/pulls/1#issuecomment-2";
        let three = "https://h/o/r/pulls/3#issuecomment-4";
        assert!(on(None, &strings(&[one, three]), "--comment").is_err());
        assert!(on(Some("9"), &strings(&[one]), "--comment").is_err());
        assert!(on(Some(one), &strings(&[three]), "--comment").is_err());
        assert!(on(Some("my-branch"), &strings(&[one]), "--comment").is_err());
    }

    /// Bug this prevents: one pull request refused as two because its URLs spelled the owner or
    /// the repository in different case, which Forgejo ignores.
    #[test]
    fn urls_naming_one_pull_request_in_different_case_agree() {
        let lower = "https://h/them/proj/pulls/1#issuecomment-2";
        let upper = "https://h/Them/PROJ/pulls/1#issuecomment-3";
        let (_, refs) = on(None, &strings(&[lower, upper]), "--comment").unwrap();
        assert_eq!(ids(&refs), vec![2, 3]);
        let (pr, _) = on(Some("https://h/THEM/proj/pulls/1"), &strings(&[lower]), "--to").unwrap();
        assert_eq!(typed(pr.as_ref()), Some("https://h/THEM/proj/pulls/1"));
    }

    /// Bug this prevents: a comment URL on another instance taken for a comment on this one. The
    /// selector's instance was checked and the comments' were not, so a comment id from
    /// `other.example` was resolved, or replied to, on this instance's same-named pull request.
    #[test]
    fn a_comment_url_on_another_instance_is_refused_wherever_it_is() {
        let here = "https://h/o/r/pulls/1#issuecomment-2";
        for other in [
            "https://other.example/o/r/pulls/1#issuecomment-3",
            "https://h:3000/o/r/pulls/1#issuecomment-3",
            "https://h/sub/o/r/pulls/1#issuecomment-3",
        ] {
            for (pr, flagged) in [
                (None, vec![other]),
                (Some("1"), vec![other]),
                (None, vec![here, other]),
                (Some(here), vec![other]),
                (Some(other), vec![]),
                (Some(other), vec!["5"]),
            ] {
                let e = on(pr, &strings(&flagged), "--comment").unwrap_err();
                assert_eq!(e.exit_code(), 2, "{other}: {e}");
                assert!(e.to_string().contains("add --host"), "{other} {flagged:?}: {e}");
            }
        }
        // The same instance, spelled with its default port and another letter case, is this one.
        let same = "https://H:443/o/r/pulls/1#issuecomment-3";
        let (_, refs) = on(None, &strings(&[here, same]), "--comment").unwrap();
        assert_eq!(ids(&refs), vec![2, 3]);
    }

    /// Bug this prevents: `pr resolve 1 --comment <URL>` with the URL on `them/proj` and the
    /// checkout on `o/r`. The numbers agree, so the pair passed, and the comment id was looked
    /// up, and resolved, on `o/r`'s pull request 1. The URL's repository is the one used, inside
    /// that checkout and outside any; `-R` naming another is refused before any request.
    #[test]
    fn a_number_next_to_a_comment_url_is_looked_up_in_the_urls_repository() {
        use std::sync::Arc;

        use forgejo_core::context::git::FakeGit;
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let url = "https://forge.test/them/proj/pulls/1#issuecomment-2";
        for argv in [
            &["pr", "resolve", "1", "--comment", url][..],
            &["pr", "resolve", url][..],
            &["pr", "reply", "1", "--to", url, "-b", "hi"][..],
        ] {
            for git in [testing::checkout, FakeGit::not_a_repo] {
                let fake = Arc::new(FakeTransport::new().fallback(Canned::json(500, "{}")));
                let _ = testing::run_argv(argv, fake.clone(), git);
                let asked: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
                assert_eq!(asked, ["/api/v1/repos/them/proj/pulls/1"], "{argv:?}");
            }
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(500, "{}")));
            let argv = [argv, &["-R", "o/r"]].concat();
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("-R names o/r"), "{argv:?}: {e}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// A reply is placed by the thread's first comment: same path, same line, same side. On the
    /// wrong side it would start a new conversation instead of joining this one.
    #[test]
    fn a_reply_lands_on_its_threads_line_and_side() {
        let new = reply_to(&comment(2, 1, "f.txt", 7, 0, "bob"), "ok".to_owned());
        assert_eq!(
            serde_json::to_value(&new).unwrap(),
            serde_json::json!({"path": "f.txt", "body": "ok", "new_position": 7})
        );
        let old = reply_to(&comment(3, 1, "f.txt", 0, 4, "bob"), "ok".to_owned());
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::json!({"path": "f.txt", "body": "ok", "old_position": 4})
        );
    }

    #[test]
    fn the_resolve_form_is_the_one_the_button_posts() {
        let pairs = |v: Vec<(String, String)>| -> Vec<String> {
            v.into_iter().map(|(k, v)| format!("{k}={v}")).collect()
        };
        assert_eq!(pairs(resolve_form(2, true)), ["origin=diff", "action=Resolve", "comment_id=2"]);
        assert_eq!(pairs(resolve_form(2, false))[1], "action=UnResolve");
    }

    #[test]
    fn the_filters_read_the_threads_state() {
        let open = Thread { comments: vec![comment(1, 1, "f", 1, 0, "bob")] };
        let done = Thread { comments: vec![resolved(comment(2, 1, "f", 2, 0, "bob"), "al")] };
        let args =
            |unresolved, resolved| ThreadsArgs { pr: None, unresolved, resolved, review: None };
        assert!(keep(&open, &args(false, false)) && keep(&done, &args(false, false)));
        assert!(keep(&open, &args(true, false)) && !keep(&done, &args(true, false)));
        assert!(!keep(&open, &args(false, true)) && keep(&done, &args(false, true)));
    }

    /// Skips the draft and the comment-less reviews without a request, and asks for the rest.
    #[tokio::test]
    async fn only_submitted_reviews_with_comments_are_fetched() {
        let reviews = r#"[
            {"id":1,"state":"COMMENT","comments_count":2},
            {"id":2,"state":"PENDING","comments_count":1},
            {"id":3,"state":"APPROVED","comments_count":0}]"#;
        let comments = r#"[
            {"id":11,"pull_request_review_id":1,"path":"a.rs","position":3,"body":"why"},
            {"id":12,"pull_request_review_id":1,"path":"a.rs","position":3,"body":"because"}]"#;
        let fake = testing::on(
            testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/42/reviews",
                testing::one_page(reviews),
            ),
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/1/comments",
            Canned::json(200, comments),
        );
        let fake = std::sync::Arc::new(fake);
        let threads =
            load(&testing::api(fake.clone()), &RepoSlug::new("o", "r"), 42).await.unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].comments.len(), 2);
        let asked: Vec<String> =
            fake.calls().into_iter().map(|c| c.path).filter(|p| p.contains("/reviews")).collect();
        assert_eq!(
            asked,
            ["/api/v1/repos/o/r/pulls/42/reviews", "/api/v1/repos/o/r/pulls/42/reviews/1/comments"]
        );
    }

    #[test]
    fn threads_snapshot_for_a_terminal() {
        let mut root = comment(2, 1, "src/lib.rs", 12, 0, "bob");
        root.body = "this unwrap panics on an empty input".to_owned();
        root.diff_hunk =
            "@@ -10,2 +10,3 @@\n fn parse(s: &str) {\n     let x = 1;\n+    s.parse().unwrap()\n"
                .to_owned();
        let mut reply = comment(4, 1, "src/lib.rs", 12, 0, "alice");
        reply.body = "fixed in 4f2e1c9".to_owned();
        let mut old = resolved(comment(8, 2, "README.md", 0, 3, "carol"), "alice");
        old.body = "why remove this?".to_owned();
        let threads = group(vec![root, reply, old]);
        insta::assert_snapshot!(render(&threads, &Term::tty(80)));
    }

    /// Review text is somebody else's, and this prints it to a terminal.
    #[test]
    fn bodies_and_paths_are_sanitised() {
        let mut hostile = comment(1, 1, "a\x1b]0;x\x07.rs", 1, 0, "eve");
        hostile.body = "\x1b[2Jgotcha".to_owned();
        let out = render(&group(vec![hostile]), &Term::tty(80));
        assert!(!out.contains('\x1b'), "{out:?}");
    }

    const PULL: &str = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const PULLS: &str = "/api/v1/repos/o/r/pulls/5";

    /// Bug this prevents: `--review` reading every submitted review, which leaves out the pending
    /// one it is most useful for.
    #[test]
    fn one_reviews_threads_are_read_from_that_review_alone() {
        let mine = r#"[{"id":31,"pull_request_review_id":12,"path":"a.rs","position":2,"original_position":0,"body":"mine","user":{"login":"me"}}]"#;
        let of_12 = format!("{PULLS}/reviews/12/comments");
        let fake = testing::on(testing::transport(), "GET", PULLS, Canned::json(200, PULL));
        let fake = testing::on(fake, "GET", &of_12, Canned::json(200, mine));
        let of_13 = format!("{PULLS}/reviews/13/comments");
        let missing = Canned::json(404, r#"{"message":"not found"}"#);
        let fake = testing::on(fake, "GET", &of_13, missing);
        let repo = Canned::json(200, r#"{"full_name":"o/r"}"#);
        let fake = std::sync::Arc::new(testing::on(fake, "GET", "/api/v1/repos/o/r", repo));
        let read = |id: &str| {
            crate::runtime::testing::probe_404();
            let argv = ["pr", "threads", "5", "-R", "o/r", "--review", id, "--json", "id,body"];
            testing::run_captured(&argv, fake.clone(), testing::checkout)
        };
        let (result, out) = read("12");
        result.unwrap();
        assert!(out.contains("\"mine\"") && out.contains("31"), "{out}");
        assert!(testing::calls(&fake, "GET", &format!("{PULLS}/reviews")).is_empty());

        // A review of another pull request is named as missing, not as having no threads.
        let (result, _) = read("13");
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e:?}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("fjo pr review list 5 --host forge.test -R o/r"), "{hint}");
    }

    /// Bug this prevents: a reply that was written and never printed, because resolving its
    /// thread failed afterwards.
    #[test]
    fn a_reply_is_printed_although_its_thread_could_not_be_resolved() {
        let reply = r#"{"id":124,"pull_request_review_id":9,"path":"a.rs","position":2,"body":"ok","html_url":"https://forge.test/o/r/pulls/5#issuecomment-124"}"#;
        let threads =
            r#"[{"id":123,"pull_request_review_id":9,"path":"a.rs","position":2,"body":"why?"}]"#;
        let reviews = r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#;
        let of_9 = format!("{PULLS}/reviews/9/comments");
        let fake = testing::on(testing::transport(), "GET", PULLS, Canned::json(200, PULL));
        let fake =
            testing::on(fake, "GET", &format!("{PULLS}/reviews"), testing::one_page(reviews));
        let fake = testing::on(fake, "GET", &of_9, Canned::json(200, threads));
        let fake = testing::on(fake, "POST", &of_9, Canned::json(201, reply));
        let resolve = "/o/r/issues/resolve_conversation";
        let fake = testing::on(fake, "POST", resolve, Canned::new(500).with_body("<p>no</p>"));
        let argv = ["pr", "reply", "5", "-R", "o/r", "--to", "123", "-b", "ok", "--resolve"];
        let (result, out) =
            testing::run_captured(&argv, std::sync::Arc::new(fake), testing::checkout);
        assert!(result.is_err());
        assert_eq!(out, "https://forge.test/o/r/pulls/5#issuecomment-124\n", "{result:?}");
    }
}
