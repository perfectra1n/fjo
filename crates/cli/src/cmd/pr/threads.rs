//! `fjo pr threads`, `reply`, `resolve` and `unresolve` — the inline half of a review.
//!
//! # What a thread is
//!
//! Forgejo has no thread object. Its web UI groups the code comments on a pull request into
//! "conversations" by **review, path and line**: two reviews commenting on the same line are two
//! conversations, and a comment added to a review on a line that review already commented on joins
//! that conversation (measured on Forgejo 16.0.5, by reading the `conversation-holder`s the files
//! page renders; on Gitea 28.1 a reply by the pull request's author lands in the *reviewer's*
//! review). [`group`] rebuilds exactly that grouping from the per-review comment lists, so a
//! thread here is a conversation there.
//!
//! # Two routes Gitea has and Forgejo does not
//!
//! Gitea's API has a reply route (`POST /pulls/{n}/comments/{id}/replies`) and a resolve route
//! (`POST /pulls/comments/{id}/resolve`, and `…/unresolve`), and the Gitea build calls them.
//! Forgejo 16 has neither. Both are still possible there, because each is really something else:
//!
//! * **A reply is a comment added to the thread's review, on the thread's line.**
//!   `POST /pulls/{n}/reviews/{id}/comments` accepts one from any account that can comment — the
//!   pull request's author adding to the reviewer's review included — and the UI renders it inside
//!   the existing conversation. That is what the web UI's own reply form does too: it posts the
//!   review's id as `reply`.
//! * **Resolving is a web route**, `POST /{owner}/{repo}/issues/resolve_conversation`, the one the
//!   "Resolve conversation" button posts to. It needs a signed-in web session rather than a token
//!   (`fjo auth login --with-password`), and goes through `crate::web` as `fjo project` does.
//!   Forgejo 16 has no CSRF token there: its cross-origin protection allows a request with no
//!   `Origin`, which is what a CLI sends.
//!
//! # Resolving is a property of the first comment
//!
//! Either forge's resolve route accepts *any* code comment, and resolving a reply records a
//! resolver on that reply and nothing else — the conversation stays open, because the UI only reads
//! the first comment's resolver (its button always posts the first comment's id). Measured on
//! Forgejo 16.0.5 and Gitea 28.1, and it is the bug these commands exist to prevent: `resolve` and
//! `reply --resolve` always map the id they were given to its thread's first comment, so any
//! comment in a thread names the thread.
//!
//! # Why the pull request is needed at all
//!
//! Finding a thread's first comment, its review and its line needs the pull request's comments.
//! That holds on Gitea too, whose resolve routes take no pull request: `GET /issues/comments/{id}`
//! answers an empty 204 for a code comment.
//!
//! # Shaped like every other `fjo pr` command
//!
//! The positional is the pull request — `[<number> | <url> | <branch>]`, inferred from the branch
//! you are on when left out — because that is `gh`'s rule for every targeted `pr` command, and a
//! command that breaks it is one whose muscle memory does not transfer. The comment is a flag:
//! `--to` on `reply`, a repeatable `--comment` on `resolve` and `unresolve`. A comment URL pasted
//! from the web UI (`…/pulls/42#issuecomment-7`) names both, so it works in either place.

use std::io::Write;

use clap::Args as ClapArgs;
use forge_client::Api;
#[cfg(feature = "forgejo")]
use forge_core::http::Method;
use forge_core::identity::TOOL;
use forge_core::types::RepoSlug;
use forge_core::types::ids::{CommentId, IssueIndex};
#[cfg(feature = "forgejo")]
use forge_core::web::WebBody;
use forge_core::{Error, ErrorKind, Result};
#[cfg(feature = "forgejo")]
use forge_model::CreatePullReviewComment;
#[cfg(feature = "gitea")]
use forge_model::CreatePullReviewCommentReplyOptions;
use forge_model::{PullReviewComment, ReviewStateType, User};
use futures::StreamExt;

use super::common;
use super::diff::sanitize;
use crate::cmd::support::{self, BodyOpts};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::runtime::Runtime;

// ---------------------------------------------------------------------------------------- threads

#[derive(Debug, ClapArgs)]
#[command(long_about = concat!("\
List the inline review threads on a pull request.

Each thread is headed by its location and the id of its first comment. Pass that id,
or the id of any comment in the thread, to `", forge_core::tool!(), " pr reply` and `", forge_core::tool!(), " pr resolve`.

  ", forge_core::tool!(), " pr threads
  ", forge_core::tool!(), " pr threads 42 --unresolved
  ", forge_core::tool!(), " pr threads --json id,path,position,body,resolver"))]
pub struct ThreadsArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// Only threads nobody has resolved
    #[arg(long, conflicts_with = "resolved")]
    pub unresolved: bool,

    /// Only resolved threads
    #[arg(long)]
    pub resolved: bool,
}

pub fn run_threads(globals: &GlobalOpts, args: &ThreadsArgs) -> Result<()> {
    let wanted = support::machine::plan(globals, forge_client::fields::FIELDS_PULL_REVIEW_COMMENT)?;
    if matches!(wanted, support::machine::Wanted::Listed) {
        return Ok(());
    }
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let found = common::find(&rt, globals, &api, args.pr.as_deref()).await?;
        let threads: Vec<Thread> = load(&api, &found.slug, found.index())
            .await?
            .into_iter()
            .filter(|t| keep(t, args))
            .collect();

        match &wanted {
            // The API's own comment objects, thread by thread: a script groups them by
            // `pull_request_review_id`, `path` and `position` the same way this file does, and
            // invented thread fields would be the one shape `--json` promises never to produce.
            support::machine::Wanted::Machine(m) => {
                let flat: Vec<&PullReviewComment> =
                    threads.iter().flat_map(|t| &t.comments).collect();
                support::machine::emit(&rt, globals, m, support::to_value(&flat)?)
            }
            _ => {
                if threads.is_empty() {
                    support::empty_note(rt.term(), "review threads");
                }
                let mut out = std::io::stdout().lock();
                out.write_all(render(&threads, rt.term()).as_bytes())?;
                out.flush()?;
                Ok(())
            }
        }
    })
}

fn keep(thread: &Thread, args: &ThreadsArgs) -> bool {
    let resolved = thread.resolver().is_some();
    !(args.unresolved && resolved || args.resolved && !resolved)
}

// ------------------------------------------------------------------------------------------ reply

/// How `reply --help` ends its sentence on `--resolve`: on Forgejo resolving is a web route.
#[cfg(feature = "forgejo")]
macro_rules! reply_resolve_note {
    () => {
        ",
which needs a web session: see `fjo auth login --with-password`."
    };
}

/// How `reply --help` ends its sentence on `--resolve`: on Gitea there is nothing to add.
#[cfg(feature = "gitea")]
macro_rules! reply_resolve_note {
    () => {
        "."
    };
}

/// What `resolve --help` adds about how it is done: on Forgejo resolving is a web route.
#[cfg(feature = "forgejo")]
macro_rules! resolve_note {
    () => {
        " Forgejo has no API route for this, so it needs a web
session: see `fjo auth login --with-password`."
    };
}

/// What `resolve --help` adds about how it is done: on Gitea, nothing.
#[cfg(feature = "gitea")]
macro_rules! resolve_note {
    () => {
        ""
    };
}

#[derive(Debug, ClapArgs)]
#[command(long_about = concat!("\
Reply to an inline review comment.

Name the comment with --to: an id from `", forge_core::tool!(), " pr threads`, or a comment URL copied from
the web UI. A comment URL may also be given in place of the pull request, since it names
both. The reply joins that comment's thread. With --resolve, the thread is resolved afterwards", reply_resolve_note!(), "

  ", forge_core::tool!(), " pr reply --to 123 -b 'fixed in 4f2e1c9'
  ", forge_core::tool!(), " pr reply 42 --to 123 --resolve -b 'renamed, as suggested'
  ", forge_core::tool!(), " pr reply https://git.example.org/o/r/pulls/42#issuecomment-123 -F reply.md"))]
pub struct ReplyArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    #[arg(
        long,
        value_name = "COMMENT",
        help = concat!("The comment to reply to: an id from `", forge_core::tool!(), " pr threads`, or a comment URL")
    )]
    pub to: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Resolve the thread after replying
    #[arg(long)]
    pub resolve: bool,
}

pub fn run_reply(globals: &GlobalOpts, args: &ReplyArgs) -> Result<()> {
    let wanted = support::machine::plan(globals, forge_client::fields::FIELDS_PULL_REVIEW_COMMENT)?;
    if matches!(wanted, support::machine::Wanted::Listed) {
        return Ok(());
    }
    crate::runtime::block_on(async move {
        let (selector, targets) = targets(args.pr.as_deref(), args.to.as_slice(), "--to")?;
        let [target] = targets.as_slice() else {
            return Err(support::usage("a reply answers one comment; pass --to once"));
        };
        // Forgejo resolves through the web session, which the runtime renews in place.
        #[cfg(feature = "forgejo")]
        let mut rt = Runtime::new(globals)?;
        #[cfg(feature = "gitea")]
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let found = common::find(&rt, globals, &api, selector.as_deref()).await?;
        // Forgejo places a reply by its thread, so the thread is found first. Gitea's reply route
        // takes the comment id, and the thread is only needed to resolve it.
        #[cfg(feature = "forgejo")]
        let threads = load(&api, &found.slug, found.index()).await?;
        #[cfg(feature = "forgejo")]
        let thread =
            thread_of(&threads, target.id).ok_or_else(|| not_a_thread(target.id, &found))?;

        let supplied = args.body.resolve(&rt, "")?;
        let body = match supplied.into_text() {
            Some(b) if !b.trim().is_empty() => b,
            _ if support::can_prompt(&rt) => support::interact::ask("Reply", None)?,
            _ => return Err(support::missing("-b/--body or -F/--body-file", "a reply body")),
        };
        if body.trim().is_empty() {
            return Err(Error::new(ErrorKind::Cancelled));
        }

        #[cfg(feature = "forgejo")]
        let reply = {
            let root = thread.root();
            api.repo()
                .create_pull_review_comment(
                    &found.slug.owner,
                    &found.slug.name,
                    found.index(),
                    root.pull_request_review_id,
                    &reply_to(root, body),
                )
                .await?
        };
        #[cfg(feature = "gitea")]
        let reply = {
            let option = CreatePullReviewCommentReplyOptions { body: Some(body) };
            api.repo()
                .create_pull_review_comment_reply(
                    &found.slug.owner,
                    &found.slug.name,
                    found.index(),
                    target.id.get(),
                    &option,
                )
                .await?
        };

        if args.resolve {
            #[cfg(feature = "forgejo")]
            set_resolved(&mut rt, &found.slug, thread, true).await?;
            #[cfg(feature = "gitea")]
            {
                let threads = load(&api, &found.slug, found.index()).await?;
                let thread = thread_of(&threads, target.id)
                    .ok_or_else(|| not_a_thread(target.id, &found))?;
                set_resolved(&rt, &api, &found.slug, thread, true).await?;
            }
        }

        match &wanted {
            support::machine::Wanted::Machine(m) => {
                support::machine::emit(&rt, globals, m, support::to_value(&reply)?)
            }
            _ => {
                println!("{}", reply.html_url);
                Ok(())
            }
        }
    })
}

// ------------------------------------------------------------------------------ resolve/unresolve

#[derive(Debug, ClapArgs)]
#[command(long_about = concat!("\
Resolve inline review threads.

Name each thread with --comment: the id of any comment in it, from `", forge_core::tool!(), " pr threads`, or
a comment URL. A comment URL may also be given in place of the pull request.", resolve_note!(), "

  ", forge_core::tool!(), " pr resolve --comment 123
  ", forge_core::tool!(), " pr resolve 42 --comment 123 --comment 130
  ", forge_core::tool!(), " pr resolve https://git.example.org/o/r/pulls/42#issuecomment-123"))]
pub struct ResolveArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    #[arg(
        long = "comment",
        value_name = "COMMENT",
        help = concat!("A comment in the thread: an id from `", forge_core::tool!(), " pr threads`, or a comment URL. Repeatable")
    )]
    pub comments: Vec<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = concat!("\
Reopen resolved inline review threads.

  ", forge_core::tool!(), " pr unresolve --comment 123
  ", forge_core::tool!(), " pr unresolve 42 --comment 123"))]
pub struct UnresolveArgs {
    #[command(flatten)]
    pub inner: ResolveArgs,
}

pub fn run_resolve(globals: &GlobalOpts, args: &ResolveArgs) -> Result<()> {
    resolve_all(globals, args, true)
}

pub fn run_unresolve(globals: &GlobalOpts, args: &UnresolveArgs) -> Result<()> {
    resolve_all(globals, &args.inner, false)
}

fn resolve_all(globals: &GlobalOpts, args: &ResolveArgs, resolve: bool) -> Result<()> {
    crate::runtime::block_on(async move {
        let (selector, targets) = targets(args.pr.as_deref(), &args.comments, "--comment")?;
        #[cfg(feature = "forgejo")]
        let mut rt = Runtime::new(globals)?;
        #[cfg(feature = "gitea")]
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let found = common::find(&rt, globals, &api, selector.as_deref()).await?;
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
        for thread in chosen {
            #[cfg(feature = "forgejo")]
            set_resolved(&mut rt, &found.slug, thread, resolve).await?;
            #[cfg(feature = "gitea")]
            set_resolved(&rt, &api, &found.slug, thread, resolve).await?;
        }
        Ok(())
    })
}

/// A reply: a comment in the thread's review, on the thread's line and side.
#[cfg(feature = "forgejo")]
pub(crate) fn reply_to(root: &PullReviewComment, body: String) -> CreatePullReviewComment {
    let new_side = root.position > 0;
    let line = |n: u64| i64::try_from(n).ok();
    CreatePullReviewComment {
        path: Some(root.path.clone()),
        body: Some(body),
        new_position: if new_side { line(root.position) } else { None },
        old_position: if new_side { None } else { line(root.original_position) },
        extra_lines_count: None,
    }
}

/// Resolve or reopen `thread` through its first comment, the only one the server's state reads.
///
/// Forgejo's way is the web route the "Resolve conversation" button posts to, which is why it
/// takes the runtime mutably (a lapsed session is renewed in place); Gitea's is an API route.
async fn set_resolved(
    #[cfg(feature = "forgejo")] rt: &mut Runtime,
    #[cfg(feature = "gitea")] rt: &Runtime,
    #[cfg(feature = "gitea")] api: &Api,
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
    #[cfg(feature = "forgejo")]
    {
        let path = format!("{}/{}/issues/resolve_conversation", slug.owner, slug.name);
        let form = WebBody::Form(resolve_form(root.id, resolve));
        let resp = crate::web::request(rt, Method::POST, &path, form).await?;
        // Success is the re-rendered conversation, as HTML; a refusal is a 400 or 500 page. A
        // lapsed session has already been renewed, or reported, by `web::request`.
        if !resp.status.is_success() {
            return Err(Error::new(ErrorKind::Usage(format!(
                "Forgejo answered {} to {path} for comment {}",
                resp.status, root.id
            ))));
        }
    }
    #[cfg(feature = "gitea")]
    if resolve {
        api.repo().resolve_pull_review_comment(&slug.owner, &slug.name, root.id).await?;
    } else {
        api.repo().unresolve_pull_review_comment(&slug.owner, &slug.name, root.id).await?;
    }
    let done = if resolve { "Resolved" } else { "Reopened" };
    support::note(rt.term(), &format!("{done} {place} (comment {})", root.id));
    Ok(())
}

/// The form the "Resolve conversation" button posts.
///
/// `origin` only chooses which partial the server renders back; `diff` is what the files page
/// sends. `action` is case-sensitive: anything but `Resolve` or `UnResolve` is a 400.
#[cfg(feature = "forgejo")]
pub(crate) fn resolve_form(comment: i64, resolve: bool) -> Vec<(String, String)> {
    let action = if resolve { "Resolve" } else { "UnResolve" };
    [("origin", "diff"), ("action", action), ("comment_id", &comment.to_string())]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn not_a_thread(id: CommentId, found: &common::Found) -> Error {
    support::not_found("review comment", format!("{id} on #{}", found.pr.number), &found.slug)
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
    let query = forge_client::query::RepoListPullReviewsQuery::default();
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

/// Group comments the way Forgejo's UI does: by review, path and line.
///
/// `position` and `original_position` together are the line: Forgejo reports a comment on the new
/// side in the first and one on the old side in the second, so the pair distinguishes line 7 of
/// the new file from line 7 of the old.
pub(crate) fn group(mut comments: Vec<PullReviewComment>) -> Vec<Thread> {
    comments.sort_by_key(|c| c.id);
    let mut threads: Vec<Thread> = Vec::new();
    for comment in comments {
        let same = |t: &&mut Thread| {
            let r = t.root();
            r.pull_request_review_id == comment.pull_request_review_id
                && r.path == comment.path
                && r.position == comment.position
                && r.original_position == comment.original_position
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

/// `src/lib.rs:12`, or `src/lib.rs:7 (old)` for a comment on a removed line.
pub(crate) fn location(comment: &PullReviewComment) -> String {
    let path = sanitize(&comment.path, false);
    match (comment.position, comment.original_position) {
        (0, 0) => path,
        (0, old) => format!("{path}:{old} (old)"),
        (new, _) => format!("{path}:{new}"),
    }
}

// --------------------------------------------------------------------------------- the selectors

/// A comment as the user named it: a bare id, or a URL that also names the pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentRef {
    pub id: CommentId,
    /// The pull request URL the comment URL was under, without its fragment.
    pub pr_url: Option<String>,
}

impl CommentRef {
    /// `123`, `#123`, or `https://host/o/r/pulls/42#issuecomment-123`.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.contains("://") {
            let (pr_url, fragment) = raw.split_once('#').unwrap_or((raw, ""));
            let id = fragment.strip_prefix("issuecomment-").and_then(|n| n.parse().ok());
            return match (id, common::parse_url(pr_url)) {
                (Some(id), Some(_)) => Ok(Self { id, pr_url: Some(pr_url.to_owned()) }),
                _ => Err(support::usage(format!(
                    "{raw:?} is not a review comment URL; expected one ending in \
                     /pulls/<n>#issuecomment-<id>"
                ))),
            };
        }
        raw.parse()
            .map(|id| Self { id, pr_url: None })
            .map_err(|_| support::usage(format!("{raw:?} is not a comment id or a comment URL")))
    }
}

/// The pull request selector for `common::find`, and the comments, from the positional and the
/// comment flags.
///
/// A comment URL in the pull request's slot is taken apart into both, because it is what people
/// paste. Everything that names the pull request must agree. Two comment URLs on different pull
/// requests, or a URL against a different number, are refused rather than letting one silently
/// win. A *branch* next to a comment URL is refused outright: telling whether they agree would
/// take a lookup, and passing both is never needed.
pub(crate) fn targets(
    positional: Option<&str>,
    flagged: &[String],
    flag: &str,
) -> Result<(Option<String>, Vec<CommentRef>)> {
    let mut refs = flagged.iter().map(|c| CommentRef::parse(c)).collect::<Result<Vec<_>>>()?;
    let mut selector = positional.map(str::to_owned);
    if let Some(raw) = positional.filter(|p| p.contains("://") && p.contains("#issuecomment-")) {
        let named = CommentRef::parse(raw)?;
        selector.clone_from(&named.pr_url);
        refs.insert(0, named);
    }
    if refs.is_empty() {
        return Err(support::usage(format!(
            "name the comment with {flag}, or pass a comment URL; `{TOOL} pr threads` lists the ids"
        )));
    }

    let mut urls = refs.iter().filter_map(|r| r.pr_url.as_deref()).map(common::parse_url);
    let Some(first) = urls.next() else { return Ok((selector, refs)) };
    if urls.any(|u| u != first) {
        return Err(support::usage("the comment URLs are on different pull requests"));
    }
    let Some(chosen) = selector.as_deref() else {
        let url = refs.iter().find_map(|r| r.pr_url.clone());
        return Ok((url, refs));
    };
    let agrees = match (common::parse_url(chosen), chosen.parse::<IssueIndex>()) {
        (Some(pr), _) => Some(pr) == first,
        (None, Ok(index)) => first.as_ref().is_some_and(|(_, i)| *i == index),
        (None, Err(_)) => false,
    };
    if !agrees {
        return Err(support::usage(format!(
            "{chosen} and the comment URL name different pull requests; pass one of them"
        )));
    }
    Ok((selector, refs))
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
    let mut out = String::new();
    for (n, thread) in threads.iter().enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let root = thread.root();
        out.push_str(&paint(term, bold, &location(root)));
        out.push_str(&paint(term, dim, &format!(" · comment {} · ", root.id)));
        out.push_str(&match thread.resolver() {
            Some(who) => paint(term, green, &format!("resolved by {}", who.login)),
            None => paint(term, yellow, "unresolved"),
        });
        out.push('\n');
        for line in hunk_tail(&root.diff_hunk) {
            out.push_str(&paint(term, dim, &format!("  │ {}\n", sanitize(line, false))));
        }
        for comment in &thread.comments {
            let who = comment.user.as_ref().map(|u| u.login.as_str()).unwrap_or_default();
            let when = comment
                .created_at
                .map(|ts| crate::output::template::funcs::timeago(&ts.to_string()))
                .unwrap_or_default();
            let meta = if when.is_empty() {
                format!(" • comment {}\n", comment.id)
            } else {
                format!(" • {when} • comment {}\n", comment.id)
            };
            out.push_str(&format!("  {}", paint(term, bold, who)));
            out.push_str(&paint(term, dim, &meta));
            for line in sanitize(&comment.body, false).lines() {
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
    use forge_core::http::transport::Canned;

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

    /// Bug this prevents — measured on Forgejo 16.0.5 and Gitea 28.1: resolving a reply sets a
    /// resolver on the reply and leaves the conversation open, because the UI reads the first
    /// comment only. Any id in a thread must find the thread, and the thread's state must be its
    /// first comment's.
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
            CommentRef::parse("#123").unwrap(),
            CommentRef { id: CommentId::new(123), pr_url: None }
        );
        let url = CommentRef::parse("https://git.example.org/o/r/pulls/42#issuecomment-7").unwrap();
        assert_eq!(url.id, CommentId::new(7));
        assert_eq!(url.pr_url.as_deref(), Some("https://git.example.org/o/r/pulls/42"));
        for bad in ["abc", "https://git.example.org/o/r/pulls/42", "https://x/o/r#issuecomment-1"] {
            assert_eq!(CommentRef::parse(bad).unwrap_err().exit_code(), 2, "{bad}");
        }
    }

    fn ids(refs: &[CommentRef]) -> Vec<i64> {
        refs.iter().map(|r| r.id.get()).collect()
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    /// `gh`'s shape: the pull request is the positional, inferred when absent, and the comment is
    /// a flag.
    #[test]
    fn the_pull_request_is_the_positional_and_the_comment_a_flag() {
        let (pr, refs) = targets(Some("42"), &strings(&["123", "130"]), "--comment").unwrap();
        assert_eq!((pr.as_deref(), ids(&refs)), (Some("42"), vec![123, 130]));
        let (pr, refs) = targets(None, &strings(&["123"]), "--to").unwrap();
        assert_eq!((pr, ids(&refs)), (None, vec![123]));
        let e = targets(Some("42"), &[], "--to").unwrap_err();
        assert!(e.to_string().contains("--to"), "{e}");
    }

    /// Bug this prevents: `fjo pr reply` telling its user to run `gea pr threads`. The hint
    /// names the tool that printed it, and the names are spelled out here so the test does not
    /// simply repeat the code.
    #[test]
    fn the_missing_comment_hint_names_the_running_tool() {
        let hint = targets(Some("42"), &[], "--to").unwrap_err().to_string();
        let (own, other) = if cfg!(feature = "forgejo") {
            ("`fjo pr threads`", "gea pr threads")
        } else {
            ("`gea pr threads`", "fjo pr threads")
        };
        assert!(hint.contains(own), "{hint}");
        assert!(!hint.contains(other), "{hint}");
    }

    /// A pasted comment URL is both arguments at once, in either slot.
    #[test]
    fn a_comment_url_names_the_pull_request_and_the_comment() {
        let url = "https://h/o/r/pulls/1#issuecomment-2";
        let (pr, refs) = targets(Some(url), &[], "--to").unwrap();
        assert_eq!((pr.as_deref(), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2]));
        let (pr, refs) = targets(None, &strings(&[url, "5"]), "--comment").unwrap();
        assert_eq!((pr.as_deref(), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2, 5]));
        let (pr, _) = targets(Some("1"), &strings(&[url]), "--comment").unwrap();
        assert_eq!(pr.as_deref(), Some("1"), "a number that agrees with the URL stands");
    }

    /// Two names for the pull request that disagree must not quietly pick one.
    #[test]
    fn disagreeing_names_for_the_pull_request_are_refused() {
        let one = "https://h/o/r/pulls/1#issuecomment-2";
        let three = "https://h/o/r/pulls/3#issuecomment-4";
        assert!(targets(None, &strings(&[one, three]), "--comment").is_err());
        assert!(targets(Some("9"), &strings(&[one]), "--comment").is_err());
        assert!(targets(Some(one), &strings(&[three]), "--comment").is_err());
        assert!(targets(Some("my-branch"), &strings(&[one]), "--comment").is_err());
    }

    /// Bug this prevents: `-e` losing the first line of a reply, which an editor session splits
    /// off as a title that a comment has nowhere to put.
    #[test]
    fn an_editor_reply_keeps_its_first_line() {
        let text = support::editor::split_editor_text("Good catch.\n\nFixed in 4f2e1c9.\n");
        assert_eq!(text.into_text().as_deref(), Some("Good catch.\n\nFixed in 4f2e1c9."));
        let one = support::editor::split_editor_text("thanks\n");
        assert_eq!(one.into_text().as_deref(), Some("thanks"));
    }

    /// A reply is placed by the thread's first comment: same path, same line, same side. On the
    /// wrong side it would start a new conversation instead of joining this one.
    #[cfg(feature = "forgejo")]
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

    #[cfg(feature = "forgejo")]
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
        let args = |unresolved, resolved| ThreadsArgs { pr: None, unresolved, resolved };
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
}
