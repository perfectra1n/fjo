//! `fjo pr merge` — one style enum, and the server's own reason when it says no.
//!
//! # One enum, not three booleans
//!
//! `gh` has `--merge`, `--squash` and `--rebase` as three independent booleans, and then has to
//! reject two of them together. Forgejo's API takes a single `Do` field whose value is one of
//! `merge`, `rebase`, `rebase-merge`, `squash`, `fast-forward-only`, `manually-merged` — so `-s`
//! takes that value directly and cannot express a contradiction. `--merge`, `--squash` and
//! `--rebase` are kept as aliases because the muscle memory is real, and they are `conflicts_with`
//! each other so the contradiction is still a usage error rather than a coin toss.
//!
//! `fast-forward-only` has no `gh` equivalent at all. It is the option for a repository that wants a
//! linear history with no merge commit and no rewriting, and it is worth knowing exists.
//!
//! # The refusal
//!
//! **Forgejo answers an un-mergeable pull request with HTTP 405** and a body explaining why: the
//! branch is behind, a required check has not passed, a review is missing, the pull request is a
//! draft. `tea`'s single worst bug is printing `failed to merge PR, is it still open?` for every one
//! of those.
//!
//! Nothing in this module is needed to avoid it any more. `forgejo_core`'s classifier splits a 405
//! on its body: an HTML page or an empty body really is a missing route and stays
//! `RouteNotFound`, while a 405 that carries words becomes `ErrorKind::StateConflict`, which names
//! the resource (`pull request 4212`) and prints the server's own reason. So the merge goes
//! through the typed client like every other call, and the reason survives because the taxonomy
//! has somewhere to put it.
//!
//! Two of its answers say too little, and are made out by reading the pull request again: "Please
//! try again later" (it conflicts, or Forgejo has not finished looking), and a failure that came
//! after the merge itself, from the deletion of the head branch.

mod auto;
mod head;
mod message;
mod strategy;
#[cfg(test)]
mod tests;

use std::time::Duration;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::{Carried, Command};
use forgejo_core::types::{AbbrevSha, RepoSlug};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{MergePullRequestOption, MergeStyle, PullRequest};
use futures::TryStreamExt;

use self::head::Head;
use self::message::Message;
pub use self::strategy::style_of;
use self::strategy::{Merge, Strategy, When, full_commit, manual_body};
use super::cleanup::{self, Match, Pruned};
use super::head_branch::{self, HeadBranch, commit_of_own_ref};
use super::{common, record};
use crate::args::{MatchHead, PrSelector, PrState, known_enum};
use crate::cmd::support;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{Tick, Ticker, Timeout, interact};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(mut_arg("editor", |a| a.help(
    "Open the editor on the merge commit's message; its first line is the subject"
)))]
#[command(long_about = "\
Merge a pull request.

Select a merge style with -s, including fast-forward-only. --merge, --rebase,
and --squash are also accepted. If merging is refused, the server's reason is shown.

What is merged is the head as this command read it: if somebody pushes in
between, nothing is merged. --match-head-commit SHA merges only the commit you
looked at.

-d also deletes the branch in your clone, when all of it was merged. A branch
that another pull request needs, or that is protected, is kept.

--auto has Forgejo merge once every check the base branch requires has passed,
whatever the head is by then; --disable-auto takes that back. To merge what you
see now, wait here instead, for the commit you looked at:

  sha=$(git rev-parse HEAD)
  fjo pr checks --watch --match-head-commit $sha && fjo pr merge --match-head-commit $sha

-s manually-merged records a pull request whose change already reached the base
branch outside Forgejo; --commit names the commit that landed it. The repository
must allow it first: fjo repo edit --allow-merge-style manually-merged

  fjo pr merge
  fjo pr merge 42 --squash -d
  fjo pr merge 42 --squash --subject 'Fix the parser (#42)' -F notes.md
  fjo pr merge -s fast-forward-only
  fjo pr merge --auto --squash
  fjo pr merge 42 -s manually-merged --commit \"$(git rev-parse origin/main)\"")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Merge style
    #[arg(short = 's', long, value_name = "STYLE", value_parser = known_enum::<MergeStyle>())]
    pub style: Option<MergeStyle>,

    /// Alias for `-s merge`
    #[arg(long, conflicts_with_all = ["style", "rebase", "squash", "rebase_merge", "fast_forward_only"])]
    pub merge: bool,
    /// Alias for `-s rebase`
    #[arg(long, conflicts_with_all = ["style", "squash", "rebase_merge", "fast_forward_only"])]
    pub rebase: bool,
    /// Alias for `-s squash`
    #[arg(long, conflicts_with_all = ["style", "rebase_merge", "fast_forward_only"])]
    pub squash: bool,
    /// Alias for `-s rebase-merge`
    #[arg(long, conflicts_with_all = ["style", "fast_forward_only"])]
    pub rebase_merge: bool,
    /// Alias for `-s fast-forward-only`
    #[arg(long, conflicts_with = "style")]
    pub fast_forward_only: bool,

    /// Merge as soon as every required check has passed
    #[arg(long)]
    pub auto: bool,

    /// Take back a merge that --auto scheduled
    #[arg(long, conflicts_with_all = [
        "style", "merge", "rebase", "squash", "rebase_merge", "fast_forward_only", "auto", "admin",
        "match_head_commit", "delete_branch", "subject", "body", "body_file", "editor", "commit",
    ])]
    pub disable_auto: bool,

    /// Merge though the base branch's protection rule is not met, as an administrator may
    #[arg(long, conflicts_with = "auto")]
    pub admin: bool,

    /// Merge only if this commit is the head
    #[arg(value_parser = crate::args::refusing::<MatchHead>, long, value_name = "SHA")]
    pub match_head_commit: Option<MatchHead>,

    /// Delete the head branch afterwards, here too
    #[arg(short = 'd', long)]
    pub delete_branch: bool,

    /// Merge commit subject. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub subject: Option<String>,

    #[command(flatten)]
    pub body: support::BodyOpts,

    /// The commit on the base branch that already contains this pull request's changes
    /// (required with -s manually-merged)
    #[arg(value_parser = crate::args::refusing::<AbbrevSha>, long, value_name = "SHA")]
    pub commit: Option<AbbrevSha>,
}

/// Whether the only thing wrong with a manual merge is that it is to delete the head branch.
fn deletes_a_head_by_hand(args: &Args) -> bool {
    let otherwise = args.auto
        || args.admin
        || args.match_head_commit.is_some()
        || args.subject.is_some()
        || args.body.given();
    args.delete_branch && !otherwise && style_of(args) == MergeStyle::ManuallyMerged
}

/// The command that deletes the head branch of `pr` on `host`: the
/// repository the branch is in, a fork's for a pull request from one, and the branch by name.
/// `None` when the pull request does not say, or has no branch.
fn delete_head_command(
    reach: &support::Reach<'_>,
    pr: &PullRequest,
    host: &str,
) -> Option<forgejo_core::error::render::Command> {
    let head = pr.head.as_ref()?;
    let slug: RepoSlug = head.repo.as_ref()?.full_name.parse().ok()?;
    let branch = &head.r#ref;
    if branch.is_empty() || branch.starts_with("refs/") {
        return None;
    }
    Some(reach.command("branch delete").operand(branch).with_repo(&slug).with_host(host))
}

/// The merge the flags ask for, resolved before the runtime exists, so a contradiction is refused
/// without a credential lookup or a request.
pub struct Requested(Strategy);

impl Requested {
    /// Resolve the flags into one strategy, or a usage error naming the fix.
    pub fn check(globals: &GlobalOpts, args: &Args) -> Result<Self> {
        match Strategy::resolve(args) {
            Ok(strategy) => Ok(Self(strategy)),
            // How to delete that branch by hand takes the pull request to say.
            Err(refused) if deletes_a_head_by_hand(args) => {
                Err(crate::runtime::block_on_value(async {
                    let Ok(rt) = Runtime::new(globals) else { return refused };
                    let api = support::api(&rt);
                    let found = common::find(&rt, globals, &api, args.pr.as_ref()).await;
                    let host = rt.host().to_string();
                    match found.ok().and_then(|f| {
                        delete_head_command(&support::Reach::of(globals), &f.pr, &host)
                    }) {
                        Some(command) => refused.with_hint(format!("to delete it: `{command}`")),
                        None => refused,
                    }
                }))
            }
            Err(e) => Err(e),
        }
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    Requested(strategy): Requested,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let cx = Merging { api: &api, found: &found };
    match strategy {
        Strategy::CancelAuto => auto::cancel(rt, &cx).await,
        Strategy::ManuallyMerged(commit) => cx.record(rt, &commit).await,
        Strategy::Merge(merge) if found.pr.merged => {
            let ignored = args.subject.is_some() || args.body.given();
            cx.merged_before(rt, &merge, &found.pr, ignored).await
        }
        Strategy::Merge(merge) => cx.merge(rt, args, &merge).await,
    }
}

/// The pull request's state does not allow it.
fn not_now(n: impl std::fmt::Display, state: Option<&str>, why: String) -> Error {
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request #{n}")),
        state: state.map(str::to_owned),
        server_message: why,
    })
}

/// How long Forgejo is given to find out whether a pull request conflicts, which it does in the
/// background after every push to either branch.
const CHECKING: Duration = Duration::from_secs(10);

/// What a merge is about.
struct Merging<'a> {
    api: &'a Api,
    found: &'a common::Found,
}

impl Merging<'_> {
    /// `fjo <words> N` for this pull request.
    fn command(&self, words: &str) -> Command {
        self.found.command(words).operand(&self.found.pr.number.to_string())
    }

    async fn read(&self) -> Result<PullRequest> {
        let slug = &self.found.slug;
        self.api.repo().get_pull_request(&slug.owner, &slug.name, self.found.index()).await
    }

    /// Refuses what Forgejo would: a closed pull request with a bare 404, and a draft with words
    /// that do not say what to do about it. Before the editor opens, so no message is written for
    /// a merge that cannot be.
    fn check_state(&self, pr: &PullRequest) -> Result<()> {
        let n = pr.number;
        if !PrState::from(pr).is_open() {
            let reopen = self.command("pr reopen");
            return Err(not_now(n, Some("closed"), format!("#{n} is closed and was not merged"))
                .with_hint(format!("`{reopen}` opens it again")));
        }
        if pr.draft {
            let ready = self.command("pr ready");
            let why = format!("Forgejo does not merge a draft, and #{n} is one ({:?})", pr.title);
            return Err(
                not_now(n, Some("a draft"), why).with_hint(format!("`{ready}` marks it as ready"))
            );
        }
        Ok(())
    }

    async fn merge(&self, rt: &Runtime, args: &Args, merge: &Merge) -> Result<()> {
        let (slug, pr, term) = (&self.found.slug, &self.found.pr, rt.term());
        let n = pr.number;
        self.check_state(pr)?;
        merge.check_style(pr)?;
        let sha = pr.head.as_ref().map(|h| h.sha.as_str()).unwrap_or_default();
        merge.check_head(n, Some(sha))?;
        let head = if merge.delete_head { Head::of(self.api, slug, pr).await? } else { Head::Left };
        let message = Message::read(rt, args, pr, &merge.style)?;
        let sent = self.send(&merge.body(&message, sha, head.deletes())).await;
        let auto = merge.when == When::ChecksPass;
        match sent {
            Err(e) if auto && auto::already(&e) => return Err(auto::explain(self, e)),
            Err(e) => {
                let outcome = self.after_failure(merge, &head, sha, e).await;
                match outcome.map_err(|e| if auto { auto::explain(self, e) } else { e })? {
                    Outcome::MergedByAnother(pr) => {
                        let message = message != Message::default();
                        return self.merged_before(rt, merge, &pr, message).await;
                    }
                    Outcome::Merged => {}
                }
            }
            Ok(()) if auto => {
                interact::delivered();
                // The branch goes when the merge happens, which is not for this command to see.
                match &head {
                    Head::Kept(why) => support::warn(why),
                    Head::None(why) => support::note(term, why),
                    Head::Left | Head::Delete { .. } => {}
                }
                return auto::scheduled(rt, self, merge, args, &message).await;
            }
            Ok(()) => {}
        }
        interact::delivered();
        support::note(term, &format!("Merged #{n} with {}", merge.style));
        if head.afterwards(term, self.api, slug, n.get()).await {
            self.prune(rt, self.found)?;
        }
        Ok(())
    }

    /// Send the merge, again once Forgejo knows whether there is a conflict.
    async fn send(&self, body: &MergePullRequestOption) -> Result<()> {
        let slug = &self.found.slug;
        let post = async || {
            let repo = self.api.repo();
            repo.merge_pull_request(&slug.owner, &slug.name, self.found.index(), body).await
        };
        match post().await {
            Err(e) if asks_for_later(&e) => {
                self.until_mergeable().await?;
                post().await
            }
            sent => sent,
        }
    }

    async fn until_mergeable(&self) -> Result<()> {
        let n = self.found.pr.number;
        let every = "1".parse()?;
        let mut ticker = Ticker::start(every, Timeout::after(CHECKING))?;
        while ticker.next(None).await == Tick::Poll {
            let pr = self.read().await?;
            if pr.mergeable || pr.merged {
                return Ok(());
            }
            self.check_state(&pr)?;
        }
        let base = common::base_ref(&self.found.pr);
        Err(not_now(
            n,
            None,
            format!("#{n} conflicts with {base}, or Forgejo is still finding out whether it does"),
        )
        .with_hint(format!(
            "`{}` brings it up to date with {base}, if there is no conflict",
            self.command("pr update-branch")
        )))
    }

    /// What `e` left behind: the merge may have happened, here or by somebody else, and where it
    /// did not, the pull request often says more about why than `e` does.
    async fn after_failure(
        &self,
        merge: &Merge,
        head: &Head,
        sha: &str,
        e: Error,
    ) -> Result<Outcome> {
        if forgejo_core::dry_run::withheld(&e) || e.never_sent() {
            return Err(e);
        }
        let Ok(pr) = self.read().await else { return Err(e) };
        let (n, base) = (pr.number, common::base_ref(&pr));
        let status = e.ctx.status;
        if pr.merged {
            if matches!(status, Some(405 | 409)) {
                return Ok(Outcome::MergedByAnother(Box::new(pr)));
            }
            interact::delivered();
            // What fails after the merge is the deletion of the branch, which is all that is left.
            return match head {
                Head::Delete { repo, branch, .. } if !common::head_is_deleted(&pr) => {
                    let mut steps = Steps::default();
                    steps.done(format!("#{n} was merged with {}", merge.style));
                    let retry = self.delete_later(repo, branch, base).await;
                    Err(steps.failed(format!("delete branch {branch}"), e, retry))
                }
                _ => Ok(Outcome::Merged),
            };
        }
        self.check_state(&pr)?;
        let now = pr.head.as_ref().map(|h| h.sha.as_str()).unwrap_or_default();
        if status == Some(409) && now != sha {
            let short = now.get(..7).unwrap_or(now);
            return Err(not_now(
                n,
                None,
                format!("somebody pushed to #{n}: its head is {short} now, and nothing was merged"),
            )
            .with_hint(format!("`{}` shows what it is now", self.command("pr diff"))));
        }
        if status == Some(500) {
            let open = self.open_dependencies().await;
            if !open.is_empty() {
                let why =
                    format!("#{n} depends on {}, which must be closed first", open.join(", "));
                return Err(not_now(n, None, why));
            }
        }
        // Forgejo answers a conflict with a Go value, not with words.
        if let ErrorKind::Conflict { server_message, .. } = e.kind()
            && (server_message.trim().is_empty() || server_message.trim_start().starts_with('{'))
        {
            let why =
                format!("#{n} cannot be merged into {base} with {}: it conflicts", merge.style);
            return Err(not_now(n, None, why).with_ctx(*e.ctx));
        }
        Err(e)
    }

    /// The commands that delete `branch` of `repo` once the merge is done, and close nothing: this one
    /// again looks at what still needs the branch, and a pull request into it has to go into
    /// `base` first, which Forgejo did not get to.
    async fn delete_later(&self, repo: &RepoSlug, branch: &str, base: &str) -> Vec<Carried> {
        let stacked = head_branch::open_into(self.api, repo, branch).await.unwrap_or_default();
        let edit = |n: i64| {
            let edit = support::command("pr edit").with_repo(repo).operand(&n.to_string());
            edit.flag_value("--base", base).into()
        };
        let again = self.command("pr merge").flag("-d").into();
        stacked.into_iter().map(edit).chain([again]).collect()
    }

    /// The open issues and pull requests this one depends on. Best effort: it explains an error.
    async fn open_dependencies(&self) -> Vec<String> {
        let slug = &self.found.slug;
        let query = forgejo_client::query::IssueListIssueDependenciesQuery::default();
        let all: Result<Vec<_>> = self
            .api
            .issue()
            .list_issue_dependencies(&slug.owner, &slug.name, self.found.index(), &query)
            .try_collect()
            .await;
        let open = |i: &forgejo_model::Issue| i.state == forgejo_model::StateType::Open;
        all.unwrap_or_default().iter().filter(|i| open(i)).map(|i| i.html_url.clone()).collect()
    }

    /// `pr` was merged before this command, or while it ran, so what is left is what `-d` asks.
    async fn merged_before(
        &self,
        rt: &Runtime,
        merge: &Merge,
        pr: &PullRequest,
        has_message: bool,
    ) -> Result<()> {
        let (slug, n, term) = (&self.found.slug, pr.number, rt.term());
        let at = if merge.head.is_some() || merge.delete_head {
            commit_of_own_ref(self.api, slug, pr).await?
        } else {
            None
        };
        merge.check_head(n, at.as_deref())?;
        let message = if has_message { ", so the message was not used" } else { "" };
        support::warn(&format!("#{n} is merged already{message}"));
        if !merge.delete_head {
            return Ok(());
        }
        let branch = common::head_branch(pr);
        if common::head_in_repo(slug, pr) && record::protected_name(branch, pr) {
            support::warn(&format!("branch {branch} was kept: it is the default branch"));
            return Ok(());
        }
        let (repo, head) = Head::left_over(self.api, slug, pr, at.as_deref()).await?;
        let stays = matches!(head, HeadBranch::Kept(_));
        let again = self.command("pr merge").flag("-d");
        head.carry_out(term, self.api, (&repo, again), &Steps::default()).await?;
        if stays {
            return Ok(());
        }
        // What was merged, where the branch may have moved on since.
        let mut frozen = common::Found { slug: slug.clone(), pr: pr.clone() };
        if let (Some(head), Some(at)) = (frozen.pr.head.as_mut(), at) {
            head.sha = at;
        }
        self.prune(rt, &frozen)
    }

    /// Delete the local branch too. Whatever keeps it is said and is no failure: the merge is
    /// what was asked for, and it is done.
    fn prune(&self, rt: &Runtime, found: &common::Found) -> Result<()> {
        let term = rt.term();
        let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten();
        match cleanup::prune(rt.git(), found, remote.as_deref(), Match::Name)? {
            Pruned::Deleted { branch, switched_to } => {
                if let Some(base) = switched_to {
                    support::note(term, &format!("switched to {base}"));
                }
                support::note(term, &format!("deleted local branch {branch}"));
            }
            Pruned::Kept { branch, why } => {
                support::warn(&format!("local branch {branch} was kept: {why}"));
            }
            Pruned::None => {}
        }
        Ok(())
    }

    /// `-s manually-merged`.
    async fn record(&self, rt: &Runtime, typed: &AbbrevSha) -> Result<()> {
        let (slug, pr) = (&self.found.slug, &self.found.pr);
        let n = pr.number;
        // Before the request: an unknown or ambiguous id is refused with nothing recorded.
        let commit = full_commit(self.api, slug, typed).await?;
        rt.trace(&format!("MergeCommitID {commit}"));
        if pr.merged && pr.merge_commit_sha == commit.as_str() {
            support::warn(&format!("#{n} is merged already, by {commit}"));
            return Ok(());
        }
        if pr.merged {
            let by = &pr.merge_commit_sha;
            return Err(not_now(n, Some("merged"), format!("#{n} is merged already, by {by}")));
        }
        // A draft is no obstacle: Forgejo checks nothing else on this path.
        if !PrState::from(pr).is_open() {
            self.check_state(pr)?;
        }
        let body = manual_body(&commit);
        let repo = self.api.repo();
        let sent = repo.merge_pull_request(&slug.owner, &slug.name, self.found.index(), &body);
        if let Err(e) = sent.await {
            // An error may come after the merge was recorded, and by somebody else's as well.
            let now = if e.may_have_arrived() { self.read().await.ok() } else { None };
            match now.filter(|now| now.merged) {
                Some(now) if now.merge_commit_sha == commit.as_str() => {}
                Some(now) => {
                    let by = &now.merge_commit_sha;
                    let why = format!("#{n} is merged already, by {by}");
                    return Err(not_now(n, Some("merged"), why));
                }
                None => return Err(explain_refused_commit(e, &commit, pr)),
            }
        }
        support::note(rt.term(), &format!("Marked #{n} as merged by {commit}"));
        Ok(())
    }
}

/// Where a merge request that failed left the pull request, when it is merged all the same.
enum Outcome {
    /// By this request.
    Merged,
    MergedByAnother(Box<PullRequest>),
}

/// Forgejo's answer for a pull request that conflicts, and for one it has not looked at yet
/// (`ErrNotMergeableState`).
fn asks_for_later(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::StateConflict { server_message, .. }
            if server_message.contains("Please try again later")
    )
}

/// Say why Forgejo refused a manual merge's commit.
///
/// The id exists (it was just looked up), so a 409 on this path means one thing: the commit is not
/// on the base branch (`services/pull/merge_manual.go`). The server says so in a Go `error` it
/// encodes as `{}`, so the reason has to be supplied here.
fn explain_refused_commit(
    e: Error,
    commit: &forgejo_core::types::CommitSha,
    pr: &PullRequest,
) -> Error {
    if !matches!(e.kind(), ErrorKind::Conflict { .. }) {
        return e;
    }
    let base = pr.base.as_ref().map_or("the base branch", |b| b.r#ref.as_str());
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request {}", pr.number)),
        state: None,
        server_message: format!("commit {commit} is not on {base}"),
    })
    .with_ctx(*e.ctx)
}
