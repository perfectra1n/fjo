//! What `fjo ci` is asked about, and the runs that answer it.
//!
//! # Every target is a commit
//!
//! `fjo ci [TARGET]` accepts a pull request, a branch, a commit, or nothing ("where I am"), and
//! every one of them is reduced to **one full SHA** before a single run is listed. That is the
//! point of the design, not an implementation detail: Forgejo files a `pull_request` run under
//! the pull request rather than its branch (measured: `prettyref` reads `#12`, and
//! `?ref=refs/heads/<branch>` finds only the branch's `push` runs), so `run list --ref` silently
//! misses every run a pull request started, while `GET …/actions/runs?head_sha=<sha>` finds runs
//! from every event alike.
//!
//! | you type | kind | the SHA is |
//! | --- | --- | --- |
//! | nothing | here | the current branch's, as the server has it (detached: local `HEAD`) |
//! | `42`, `#42`, a pull request URL | pull request | its `head.sha` |
//! | 7–64 hex characters with a letter in them | commit | that commit, expanded if short |
//! | anything else | branch | its open pull request's head, else the branch's tip, else the open pull request of a fork's branch (of several forks', the one checked out) |
//!
//! A branch prefers its **open pull request** because that is what CI ran against: a branch with
//! a pull request has `pull_request` runs keyed on the pull request's head, which is the same
//! commit, and saying "PR #2626" in the label tells the user which checks they are looking at.
//!
//! The commit rule demands a letter so that `1234567` stays a pull request number. A branch
//! whose name is all hex (`defaced`) reads as a commit first; when no such commit exists, the
//! lookup falls back to the branch rather than dead-ending.
//!
//! # Here means the server's view
//!
//! With no target, the branch is the checkout's, but the SHA is **the server's** for that
//! branch: CI ran on what was pushed, not on what is in the working tree. When the two differ, one
//! note says so, because "CI is green" about a commit that is not the one on screen is how
//! unpushed work gets merged untested.

use std::str::FromStr;

use forgejo_client::{Api, query};
use forgejo_core::config::HostKey;
use forgejo_core::context::git::GitCtx;
use forgejo_core::error::Result;
use forgejo_core::http::redact;
use forgejo_core::types::{AbbrevSha, CommitSha, RepoSlug, written_as_ssh_remote, written_as_url};
use forgejo_model::{ActionRun, PullRequest};

use crate::args::{ActionsOutcome, PrRef, PrSelector, Refusal, StateFilter};
use crate::cmd::pr::common;
use crate::cmd::support;
use crate::cmd::support::resolve::PrForBranch;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// How many open pull requests to scan for one whose head is a branch.
///
/// Open ones only, so this is the open count rather than the repository's history; a repository
/// with more than this many open pull requests falls back to the branch's tip, which is the same
/// commit and only loses the "PR #N" in the label.
const OPEN_PR_SCAN: usize = 200;

/// Runs per page when listing a commit's runs. A commit has a handful of runs; this only bounds
/// how a pathological one is paged.
const RUNS_PAGE_SIZE: i32 = 50;

/// How many pages of runs a commit's run listing reads before giving up.
///
/// A commit has a handful of runs, so a server that honours `head_sha` answers in one page. The
/// cap is for one that ignores the filter and answers with every run in the repository: without
/// it, every `fjo ci` — and every poll of `fjo ci watch` — would page the repository's entire
/// history to keep the few runs that match. Hitting the cap is reported, since the list may then
/// be incomplete.
const RUNS_SCAN_PAGES: i32 = 10;

/// What the user asked about, before any request. No positional at all means the current
/// checkout, and is `None` wherever a `Target` is optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A pull request: `42`, `#42`, or a URL.
    Pr(PrSelector),
    /// A commit SHA, whole or abbreviated, with a letter in it: see [`AbbrevSha::looks_like`].
    Commit(AbbrevSha),
    /// A branch name.
    Branch(String),
}

impl FromStr for Target {
    type Err = Refusal;

    /// Classify the positional. See the module docs for the table.
    ///
    /// Purely syntactic: nothing here asks the server or git, so the classification is the same
    /// on every machine and testable as a table.
    fn from_str(raw: &str) -> std::result::Result<Self, Refusal> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(Refusal::new(
                "the target is empty; pass a pull request (42), a branch, or a commit SHA — or \
                 omit it for the branch you are on",
            ));
        }
        let number = s.strip_prefix('#').unwrap_or(s);
        if (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            || written_as_url(s)
            || written_as_ssh_remote(s)
            || PrSelector::parse_url(s).is_some()
        {
            // A URL that names no pull request is refused here, naming the shape it needs.
            return s.parse::<PrSelector>().map(Target::Pr);
        }
        if AbbrevSha::looks_like(s)
            && let Ok(sha) = s.parse::<AbbrevSha>()
        {
            return Ok(Target::Commit(sha));
        }
        Ok(Target::Branch(s.to_owned()))
    }
}

/// A target, resolved to the commit whose runs answer it, on the instance they live on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The repository the runs live in — a pull request URL can name a different one from the
    /// checkout's.
    pub slug: RepoSlug,
    /// The whole commit id.
    pub sha: CommitSha,
    /// For humans: `PR #2626 (renovate/zip-9.x)`, `branch main`, `commit f36d1a7`.
    pub label: String,
    /// What to put after `fjo ci <verb>` in a hint so it resolves to the same thing: the target
    /// as the user gave it, or `None` for "here", which must stay implicit.
    pub selector: Option<String>,
    /// The instance the runs live on, as saved: a follow-up command that carries `-R` always
    /// names it with `--host`, so it reaches this instance wherever it is run.
    pub host: HostKey,
}

/// What the helpers below find for a target: a [`Resolved`] but for the instance, which
/// [`resolve_target`] adds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    slug: RepoSlug,
    sha: CommitSha,
    label: String,
    selector: Option<String>,
}

impl Found {
    fn on(self, host: &HostKey) -> Resolved {
        let Self { slug, sha, label, selector } = self;
        Resolved { slug, sha, label, selector, host: host.clone() }
    }
}

/// Resolve the optional positional of a `fjo ci` subcommand.
///
/// Errors: a pull request, branch or commit that does not exist is `ResourceNotFound` (exit 5);
/// no positional outside a checkout is a usage error naming the positional.
pub(crate) async fn resolve_target(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    target: Option<&Target>,
) -> Result<Resolved> {
    let found = match target {
        Some(Target::Pr(sel)) => {
            let found = common::find(rt, globals, api, Some(sel)).await?;
            // A number is handed back as the number; a URL as the URL, because it may name a
            // repository other than the one `-R`/the checkout resolves to.
            let selector = match sel.named() {
                PrRef::Url(_) => pr_page(rt.client().web_base(), &found.slug, found.index()),
                PrRef::Number(_) | PrRef::Branch(_) => found.index().to_string(),
            };
            from_pr(found.slug, &found.pr, Some(selector))
        }
        None => {
            // Before the repository: outside a checkout, "you did not say what" is the problem,
            // and a repository-resolution error would bury it.
            let here = locate_here(rt.git())?;
            let repo = rt.repo(globals)?;
            support::resolve::in_checkout_of(
                rt.git(),
                repo,
                "a [TARGET]: a pull request (42), a branch, or a commit SHA",
            )?;
            resolve_here(rt.git(), api, &repo.slug, here).await
        }
        Some(Target::Branch(b)) => {
            let slug = rt.repo(globals)?.slug.clone();
            resolve_branch(api, &slug, b, Some(b.clone()), None).await
        }
        Some(Target::Commit(c)) => {
            let ctx = rt.repo(globals)?;
            // The checkout's objects only say anything about the checkout's repository.
            let local = crate::cmd::repo::is_checkout_of(rt.git(), ctx).unwrap_or(false);
            let local = local.then(|| rt.git());
            resolve_commit(local, api, &ctx.slug, c).await
        }
    }?;
    Ok(found.on(rt.host()))
}

/// How a hint names a pull request the user gave as a URL: its page on the instance it was
/// checked against, rebuilt from that instance and the pull request. The URL as typed may carry
/// credentials (kept only masked, so a command naming it would not run) and a query; neither has
/// any place in a command meant to be pasted.
fn pr_page(web_base: &str, slug: &RepoSlug, index: i64) -> String {
    let base = redact::without_credentials(web_base);
    format!("{}/{}/{}/pulls/{index}", base.trim_end_matches('/'), slug.owner, slug.name)
}

/// A pull request's head commit.
fn from_pr(slug: RepoSlug, pr: &PullRequest, selector: Option<String>) -> Result<Found> {
    let head = pr.head.as_ref();
    let Some(sha) = head.and_then(|h| h.sha.parse::<CommitSha>().ok()) else {
        return Err(support::usage(format!(
            "pull request #{} reports no head commit, so there is no CI to look up for it",
            pr.number
        )));
    };
    // The branch as people know it. An AGit pull request has no branch, only `refs/pull/N/head`,
    // and a label of that reads worse than none.
    let branch = head
        .map(|h| if h.label.is_empty() { h.r#ref.clone() } else { h.label.clone() })
        .filter(|b| !b.is_empty() && !b.starts_with("refs/"));
    let label = match branch {
        Some(b) => format!("PR #{} ({b})", pr.number),
        None => format!("PR #{}", pr.number),
    };
    Ok(Found { slug, sha, label, selector })
}

/// A branch: its open pull request's head when it has one, else its tip. One this repository
/// does not have is a fork's, and is its open pull request's here.
///
/// `local` is the checkout's `HEAD` when the branch is the one checked out: it says which fork's
/// is meant when several have an open pull request from a branch called that.
async fn resolve_branch(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    selector: Option<String>,
    local: Option<&CommitSha>,
) -> Result<Found> {
    let how = PrForBranch { states: StateFilter::Open, scan: OPEN_PR_SCAN };
    let mut open = support::resolve::prs_for_branch(api, slug, branch, how).await?.prs;
    // A fork's pull request is never the pull request of a branch that is here: a fork opening
    // one from its own `main` has a head labelled `main` too, and matching on the name alone made
    // `fjo ci main` report the fork's commit as the base repository's `main`.
    if let Some(pr) = open.iter().find(|pr| support::resolve::head_is_base_repo(pr, slug)) {
        return from_pr(slug.clone(), pr, selector);
    }
    let found = match api.repo().get_branch(&slug.owner, &slug.name, branch).await {
        Ok(b) => b,
        Err(e) if e.answered_not_found() => {
            let head = |pr: &PullRequest| pr.head.as_ref().map(|h| h.sha.clone());
            if let Some(local) = local
                && let Some(at) =
                    open.iter().position(|pr| head(pr).is_some_and(|sha| sha == local.as_str()))
            {
                open.swap(0, at);
            } else if open.iter().any(|pr| head(pr) != head(&open[0])) {
                return Err(several_forks(slug, branch, &open));
            }
            return match open.first() {
                Some(pr) => from_pr(slug.clone(), pr, selector),
                None => {
                    Err(support::not_found(forgejo_core::error::Resource::Branch, branch, slug))
                }
            };
        }
        Err(e) => return Err(e),
    };
    let Some(sha) = found.commit.and_then(|c| c.id.parse::<CommitSha>().ok()) else {
        return Err(support::not_found(forgejo_core::error::Resource::Branch, branch, slug));
    };
    Ok(Found { slug: slug.clone(), label: format!("branch {branch}"), sha, selector })
}

/// The refusal of a branch name that is the head of several forks' pull requests, at different
/// commits: which one is meant takes its number.
fn several_forks(slug: &RepoSlug, branch: &str, open: &[PullRequest]) -> forgejo_core::Error {
    let whose = |pr: &PullRequest| {
        let owner = pr.head.as_ref().and_then(|h| h.repo.as_ref()).and_then(|r| r.owner.as_ref());
        match owner.or(pr.user.as_ref()) {
            Some(user) => format!("#{} ({})", pr.number, user.login),
            None => format!("#{}", pr.number),
        }
    };
    support::usage(format!(
        "{slug} has no branch {branch}, and {} open pull requests come from a fork's branch of that \
         name: {}; pass the number of the one you mean",
        open.len(),
        open.iter().rev().map(whose).collect::<Vec<_>>().join(", ")
    ))
}

/// A commit, expanded to its full SHA.
///
/// A full SHA is taken as it is: listing runs for it is the existence check, and an empty list
/// is an honest answer. A short one is expanded locally when `git` is given — the repository is
/// the checkout's — (no request), and through the API otherwise. A short SHA no commit has falls
/// back to a branch of that name, for the `defaced` case the module docs describe.
async fn resolve_commit(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    given: &AbbrevSha,
) -> Result<Found> {
    let full = match given.as_full() {
        Some(full) => full,
        None => match expand_sha(git, api, slug, given).await {
            Ok(full) => full,
            Err(e) if e.answered_not_found() => {
                let branch = given.as_str();
                return match resolve_branch(api, slug, branch, Some(branch.to_owned()), None).await
                {
                    Ok(r) => Ok(r),
                    // Neither: report the commit, which is what the input looked like.
                    Err(b) if b.answered_not_found() => {
                        Err(support::not_found(forgejo_core::error::Resource::Commit, given, slug))
                    }
                    Err(b) => Err(b),
                };
            }
            Err(e) => return Err(e),
        },
    };
    Ok(Found {
        slug: slug.clone(),
        label: format!("commit {}", full.short()),
        sha: full,
        selector: Some(given.to_string()),
    })
}

/// A short SHA as a full one: local `git` first (when given), the server second.
///
/// `<sha>^{commit}` rather than the bare SHA, because `git rev-parse --verify` succeeds for any
/// well-formed 40-hex string whether or not the object exists, and for a short one it would
/// happily resolve a tree or a blob. A local miss is not final — the commit may simply not have
/// been fetched — so it falls through to the server rather than failing.
///
/// Both answers must **start with what was typed**. `rev-parse` (and the server's commit lookup)
/// resolve ref names too, so a hex-looking branch `deadbeef` would otherwise come back as that
/// branch's tip — locally, possibly an unpushed one — labelled "commit deadbeef". A result that
/// is not a prefix match is not this commit; the caller then tries the branch.
async fn expand_sha(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    short: &AbbrevSha,
) -> Result<CommitSha> {
    let expands =
        |full: &str| full.parse::<CommitSha>().ok().filter(|full| short.is_prefix_of(full));
    if let Some(git) = git
        && git.git_dir()?.is_some()
    {
        let out = git.try_run(&["rev-parse", "--verify", &format!("{short}^{{commit}}")])?;
        if out.ok
            && let Some(full) = expands(&out.stdout)
        {
            return Ok(full);
        }
    }
    // Only the SHA is wanted, so skip the parts of the answer that cost the server most.
    let q = query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    let commit = api.repo().get_single_commit(&slug.owner, &slug.name, short.as_str(), &q).await?;
    expands(&commit.sha)
        .ok_or_else(|| support::not_found(forgejo_core::error::Resource::Commit, short, slug))
}

/// Where "here" is, locally, before anything is asked of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Here {
    /// On a branch.
    Branch(String),
    /// Detached, at this commit.
    Detached(CommitSha),
}

fn locate_here(git: &dyn GitCtx) -> Result<Here> {
    if git.git_dir()?.is_none() {
        return Err(support::usage(
            "not inside a git checkout, so there is no branch to show CI for; pass a [TARGET]: \
             a pull request (42), a branch, or a commit SHA",
        ));
    }
    if let Some(branch) = git.current_branch()? {
        return Ok(Here::Branch(branch));
    }
    let head = local_head(git).ok_or_else(|| {
        support::usage(
            "HEAD is detached and does not resolve to a commit; pass a [TARGET]: a pull request \
             (42), a branch, or a commit SHA",
        )
    })?;
    Ok(Here::Detached(head))
}

/// `git rev-parse HEAD`, when it names a commit — `None` in a repository with no commits yet.
fn local_head(git: &dyn GitCtx) -> Option<CommitSha> {
    let out = git.try_run(&["rev-parse", "HEAD"]).ok()?;
    if !out.ok {
        return None;
    }
    out.stdout.parse().ok()
}

async fn resolve_here(git: &dyn GitCtx, api: &Api, slug: &RepoSlug, here: Here) -> Result<Found> {
    match here {
        Here::Branch(branch) => {
            let head = local_head(git);
            let resolved = resolve_branch(api, slug, &branch, None, head.as_ref()).await?;
            if let Some(local) = head.filter(|l| *l != resolved.sha) {
                support::warn(&format!(
                    "note: local HEAD {} is not what the server has for {branch} ({}); \
                         showing the server's. Push to run CI on your commits.",
                    local.short(),
                    resolved.sha.short()
                ));
            }
            Ok(resolved)
        }
        Here::Detached(sha) => Ok(Found {
            slug: slug.clone(),
            label: format!("commit {} (detached HEAD)", sha.short()),
            sha,
            selector: None,
        }),
    }
}

// ------------------------------------------------------------------------------------- runs

/// Every Actions run for one commit.
///
/// The server filters on `head_sha`; the result is filtered again here. Not redundancy for its
/// own sake: an instance that does not know the parameter ignores it and answers with every run
/// in the repository, and `fjo ci` would then report some other commit's red run as this one's.
/// On such an instance the scan is bounded (see [`scan_runs_for_sha`]), and hitting the bound is
/// said once on stderr rather than passed off as the complete list.
pub(crate) async fn runs_for_sha(
    api: &Api,
    slug: &RepoSlug,
    sha: &CommitSha,
) -> Result<Vec<ActionRun>> {
    let scan = scan_runs_for_sha(api, slug, sha).await?;
    if scan.capped {
        support::warn(&format!(
            "warning: {slug} appears to ignore the head_sha filter; read {RUNS_SCAN_PAGES} pages \
             of runs and stopped, so runs for {} may be missing",
            sha.short()
        ));
    }
    Ok(scan.runs)
}

/// What [`scan_runs_for_sha`] found, and whether it stopped at [`RUNS_SCAN_PAGES`].
#[derive(Debug)]
struct RunScan {
    runs: Vec<ActionRun>,
    capped: bool,
}

/// The paging behind [`runs_for_sha`], separate so the stop rules are testable without stderr.
///
/// Stops at the first of: an empty page or the collection's end; a page with no run for `sha`
/// once one has been seen (runs are listed newest first, so a commit's runs are contiguous enough
/// that a page past them means they are over — this is what keeps a filter-ignoring server cheap
/// in the common case of a recent commit); [`RUNS_SCAN_PAGES`] pages, reported as `capped`.
async fn scan_runs_for_sha(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<RunScan> {
    let mut runs: Vec<ActionRun> = Vec::new();
    let mut listed: i64 = 0;
    for page in 1..=RUNS_SCAN_PAGES {
        let q = query::ListActionRunsQuery {
            head_sha: Some(sha.to_string()),
            page: Some(page),
            limit: Some(RUNS_PAGE_SIZE),
            ..Default::default()
        };
        let resp = api.run().list(&slug.owner, &slug.name, &q).await?;
        let got = resp.workflow_runs.len();
        listed += got as i64;
        let before = runs.len();
        runs.extend(
            resp.workflow_runs
                .into_iter()
                .filter(|r| r.commit_sha.eq_ignore_ascii_case(sha.as_str())),
        );
        let matched_here = runs.len() > before;
        if got == 0 || listed >= resp.total_count || (before > 0 && !matched_here) {
            return Ok(RunScan { runs, capped: false });
        }
    }
    Ok(RunScan { runs, capped: true })
}

/// The newest run of each workflow, failed first.
///
/// One commit collects several runs of the same workflow — a re-push of the same SHA, a manual
/// re-trigger, a cancelled duplicate — and only the newest says anything about the commit now:
/// reporting a superseded red run next to its green replacement is how a CI summary cries wolf.
/// "Same workflow" is `(workflow_id, event)` — Forgejo's `workflow_id` is the file name — so a
/// workflow that runs on both `push` and `pull_request` keeps one run of each; the highest id
/// wins, ids being allocated in creation order.
///
/// Ordered by [`Verdict`](crate::args::Verdict) (failed → pending → passed), then by workflow
/// file, so the line a reader needs is the first one.
pub(crate) fn latest_per_workflow(runs: &[ActionRun]) -> Vec<&ActionRun> {
    let mut latest: Vec<&ActionRun> = Vec::new();
    for run in runs {
        match latest.iter_mut().find(|r| r.workflow_id == run.workflow_id && r.event == run.event) {
            Some(slot) if slot.id.get() < run.id.get() => *slot = run,
            Some(_) => {}
            None => latest.push(run),
        }
    }
    sort_for_display(&mut latest);
    latest
}

/// [`latest_per_workflow`]'s order, for `--all`, which skips the de-duplication but not the
/// ordering.
pub(crate) fn sort_for_display(runs: &mut [&ActionRun]) {
    runs.sort_by(|a, b| {
        (a.verdict(), &a.workflow_id, &a.event, std::cmp::Reverse(a.id.get())).cmp(&(
            b.verdict(),
            &b.workflow_id,
            &b.event,
            std::cmp::Reverse(b.id.get()),
        ))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Verdict;
    use crate::cmd::support::testing::{self, on, on_fn, paged};
    use forgejo_core::context::RepoSource;
    use forgejo_core::context::git::{FakeGit, GitOutput};
    use forgejo_core::http::transport::Canned;
    use forgejo_core::types::ids::RunId;
    use std::sync::Arc;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
    const OTHER: &str = "0123456789abcdef0123456789abcdef01234567";

    fn full(sha: &str) -> CommitSha {
        sha.parse().expect("a whole commit id")
    }

    fn abbrev(sha: &str) -> AbbrevSha {
        sha.parse().expect("a commit id")
    }

    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    #[test]
    fn every_target_form_is_classified() {
        let pr = |s: &str| Target::Pr(s.parse::<PrSelector>().expect(s));
        let cases: &[(&str, Target)] = &[
            ("42", pr("42")),
            ("#42", pr("#42")),
            ("https://git.example.org/o/r/pulls/42", pr("https://git.example.org/o/r/pulls/42")),
            ("//git.example.org/o/r/pulls/42", pr("//git.example.org/o/r/pulls/42")),
            // All digits is a pull request number even at SHA length: the letter rule exists so
            // a number never turns into a commit.
            ("1234567", pr("1234567")),
            ("f36d1a7", Target::Commit(abbrev("f36d1a7"))),
            ("F36D1A7", Target::Commit(abbrev("f36d1a7"))),
            (SHA, Target::Commit(abbrev(SHA))),
            // A SHA-256 repository's id, whole.
            (&"a".repeat(64), Target::Commit(abbrev(&"a".repeat(64)))),
            ("main", Target::Branch("main".into())),
            ("renovate/zip-9.x", Target::Branch("renovate/zip-9.x".into())),
            // Too short for a SHA, and hex: still a branch.
            ("cafe", Target::Branch("cafe".into())),
            // Too long for a SHA.
            (&"a".repeat(65), Target::Branch("a".repeat(65))),
            ("#main", Target::Branch("#main".into())),
        ];
        for (raw, want) in cases {
            assert_eq!(raw.parse::<Target>().as_ref().ok(), Some(want), "{raw:?}");
        }
    }

    /// Bug this prevents: a pull request given as a URL handed back to a hint as typed, so the
    /// command it printed carried the user's credentials (masked, so it could not run) and their
    /// query. The hint names the pull request's page on the instance it was checked against.
    #[test]
    fn a_pull_request_url_is_named_by_its_page_on_the_checked_instance() {
        let slug = RepoSlug::new("o", "r");
        assert_eq!(pr_page("https://h:3000/sub", &slug, 7), "https://h:3000/sub/o/r/pulls/7");
        assert_eq!(pr_page("https://u:p@h/", &slug, 7), "https://h/o/r/pulls/7");
    }

    /// Bug this prevents: a URL that names no pull request looked up as a branch of that name,
    /// or quoted with its credentials in the refusal.
    #[test]
    fn a_url_of_no_pull_request_is_refused_masked() {
        for (raw, shown) in [
            ("https://user:pass@h/o/r", "https://<redacted>@h/o/r"),
            ("//user:pass@h/o/r", "//<redacted>@h/o/r"),
            (" //user:pass@h/o/r/tree/main", "//<redacted>@h/o/r/tree/main"),
            ("git@h:o/r.git", "git@h:o/r.git"),
        ] {
            let e = raw.parse::<Target>().expect_err(raw).to_string();
            assert!(e.contains(shown) && e.contains("not a pull request's URL"), "{e}");
        }
    }

    #[test]
    fn an_empty_target_is_refused() {
        for raw in ["", "  "] {
            let err = forgejo_core::Error::from(raw.parse::<Target>().unwrap_err());
            assert_eq!(err.exit_code(), 2, "{raw:?}");
        }
    }

    /// A same-repository pull request, as Forgejo sends it: base and head share a repository id.
    fn pr_json(number: i64, branch: &str, sha: &str) -> String {
        pr_json_from(number, branch, sha, 1)
    }

    /// A pull request whose head lives in the repository `head_repo_id` (the base is id 1).
    fn pr_json_from(number: i64, branch: &str, sha: &str, head_repo_id: i64) -> String {
        format!(
            r#"{{"number":{number},"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"{branch}","label":"{branch}","sha":"{sha}","repo_id":{head_repo_id}}}}}"#
        )
    }

    fn with_settings(fake: forgejo_core::http::FakeTransport) -> forgejo_core::http::FakeTransport {
        on(fake, "GET", "/api/v1/settings/api", Canned::json(200, r#"{"max_response_items":50}"#))
    }

    /// The design's regression: a branch with a pull request resolves to the pull request, so
    /// its `pull_request` runs — which carry no branch — are the ones found.
    #[tokio::test]
    async fn a_branch_with_an_open_pull_request_resolves_to_that_pull_request() {
        let list =
            format!("[{},{}]", pr_json(7, "other", OTHER), pr_json(2626, "renovate/zip-9.x", SHA));
        let fake = Arc::new(on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &list),
        ));
        let r = resolve_branch(
            &testing::api(fake.clone()),
            &slug(),
            "renovate/zip-9.x",
            Some("renovate/zip-9.x".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.label, "PR #2626 (renovate/zip-9.x)");
        assert_eq!(r.selector.as_deref(), Some("renovate/zip-9.x"));
        let listed = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls");
        assert!(listed[0].query.contains("state=open"), "{:?}", listed[0].query);
    }

    /// Bug this prevents: a fork's pull request from *its* `main` matched `fjo ci main` by head
    /// name, so the base repository's `main` was reported as the fork's commit.
    #[tokio::test]
    async fn a_forks_pull_request_from_a_same_named_branch_is_not_the_branchs() {
        let list = format!("[{}]", pr_json_from(9, "main", OTHER, 2));
        let fake = Arc::new(on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &list),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), "main", Some("main".into()), None)
            .await
            .unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch main"));
    }

    /// Bug this prevents: `fjo ci feat`, and `fjo ci` on `feat`, answering "not found" for a branch
    /// that is in a fork, whose pull request runs CI here.
    #[tokio::test]
    async fn a_branch_only_a_fork_has_is_its_pull_requests() {
        let list = format!("[{}]", pr_json_from(9, "feat", OTHER, 2));
        let fake = Arc::new(on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &list),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/feat",
            Canned::json(404, r#"{"message":"branch does not exist"}"#),
        ));
        let api = testing::api(fake);
        let r = resolve_branch(&api, &slug(), "feat", Some("feat".into()), None).await.unwrap();
        assert_eq!(r.sha.as_str(), OTHER);
        assert!(r.label.starts_with("PR #9 "), "{}", r.label);
    }

    /// Bug this prevents: `fjo ci patch-1`, the name the web editor gives every fork's branch,
    /// reporting whichever fork's pull request is newest as if it were the only one.
    #[tokio::test]
    async fn a_branch_several_forks_have_is_the_one_checked_out_or_refused() {
        let from = |number: i64, owner: &str, sha: &str| {
            format!(
                r#"{{"number":{number},"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"patch-1","label":"patch-1","sha":"{sha}","repo_id":{number},"repo":{{"id":{number},"full_name":"{owner}/r","owner":{{"login":"{owner}"}}}}}}}}"#
            )
        };
        let list = format!("[{},{}]", from(9, "bob", OTHER), from(8, "alice", SHA));
        let ask = async |list: String, local: Option<&str>| {
            let fake = on(
                on_fn(
                    with_settings(testing::transport()),
                    "GET",
                    "/api/v1/repos/o/r/pulls",
                    move |c| paged(c, &list),
                ),
                "GET",
                "/api/v1/repos/o/r/branches/patch-1",
                Canned::json(404, "{}"),
            );
            let fake = Arc::new(fake);
            let local = local.map(|sha| sha.parse::<CommitSha>().unwrap());
            let api = testing::api(fake.clone());
            let found = resolve_branch(&api, &slug(), "patch-1", None, local.as_ref()).await;
            let pages = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls");
            let listed = pages.iter().filter(|c| !c.query.contains("page=")).count();
            assert_eq!(listed, 1, "the one listing answers both questions: {pages:?}");
            found
        };
        for (local, number) in [(SHA, "PR #8 "), (OTHER, "PR #9 ")] {
            let found = ask(list.clone(), Some(local)).await.unwrap();
            assert!(found.sha.as_str() == local && found.label.starts_with(number), "{found:?}");
        }
        let elsewhere = "abcdef0123456789abcdef0123456789abcdef01";
        for local in [None, Some(elsewhere)] {
            let e = ask(list.clone(), local).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("#8 (alice), #9 (bob)"), "{e}");
        }
        // At one commit there is one answer, whichever is meant.
        let same = format!("[{},{}]", from(9, "bob", SHA), from(8, "alice", SHA));
        assert_eq!(ask(same, None).await.unwrap().sha.as_str(), SHA);
    }

    #[tokio::test]
    async fn a_branch_without_a_pull_request_resolves_to_its_tip() {
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), "main", Some("main".into()), None)
            .await
            .unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch main"));
    }

    #[tokio::test]
    async fn a_branch_that_does_not_exist_is_not_found() {
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/nope",
            Canned::json(404, r#"{"message":"branch does not exist"}"#),
        ));
        let err =
            resolve_branch(&testing::api(fake), &slug(), "nope", None, None).await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("branch nope"), "{err}");
    }

    /// Bug this prevents (and a remembered gotcha): `git rev-parse --verify <sha>` without
    /// `^{commit}` succeeds for objects that are not commits, and for any well-formed full SHA.
    #[tokio::test]
    async fn a_short_sha_is_expanded_locally_as_a_commit() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        let fake = Arc::new(testing::transport());
        let r =
            resolve_commit(Some(&git), &testing::api(fake.clone()), &slug(), &abbrev("f36d1a7"))
                .await
                .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.label, "commit f36d1a7");
        assert_eq!(r.selector.as_deref(), Some("f36d1a7"));
        assert_eq!(git.command_lines(), ["rev-parse --verify f36d1a7^{commit}"]);
        assert_eq!(fake.call_count(), 0, "a local expansion costs no request");
    }

    #[tokio::test]
    async fn a_short_sha_outside_a_checkout_is_expanded_by_the_server() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/f36d1a7",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let r = resolve_commit(
            Some(&FakeGit::not_a_repo()),
            &testing::api(fake.clone()),
            &slug(),
            &abbrev("f36d1a7"),
        )
        .await
        .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        let q = &fake.calls()[0].query;
        assert!(q.contains("files=false") && q.contains("stat=false"), "{q}");
    }

    /// Bug this prevents: `rev-parse deadbeef^{commit}` resolves a local *branch* named
    /// `deadbeef` to its (possibly unpushed) tip, which was then labelled "commit deadbeef". A
    /// result that does not start with the input is not that commit; the branch is tried instead.
    #[tokio::test]
    async fn a_local_expansion_that_is_not_a_prefix_match_is_a_branch_name() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            on(
                on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                    paged(c, "[]")
                }),
                "GET",
                "/api/v1/repos/o/r/git/commits/deadbeef",
                Canned::json(200, format!(r#"{{"sha":"{OTHER}"}}"#)),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/deadbeef",
            Canned::json(200, format!(r#"{{"name":"deadbeef","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_commit(Some(&git), &testing::api(fake), &slug(), &abbrev("deadbeef"))
            .await
            .unwrap();
        // The server's commit lookup resolved the ref name as well; that is refused the same way.
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch deadbeef"));
    }

    /// Bug this prevents: with `-R other/repo`, the short SHA was expanded against the local
    /// checkout — a different repository's objects.
    #[tokio::test]
    async fn a_repository_not_from_the_checkout_expands_on_the_server_only() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/f36d1a7",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let r =
            resolve_commit(None, &testing::api(fake), &slug(), &abbrev("f36d1a7")).await.unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert!(git.command_lines().is_empty());
        assert!(!(RepoSource::Flag).is_checkout());
        assert!(!(RepoSource::Env { var: "FJO_REPO" }).is_checkout());
        assert!((RepoSource::Remote { remote: "origin".into(), score: 3 }).is_checkout());
    }

    /// A full SHA is used as it is: no git, no request.
    #[tokio::test]
    async fn a_full_sha_needs_no_lookup() {
        let git = FakeGit::repo();
        let fake = Arc::new(testing::transport());
        let r = resolve_commit(Some(&git), &testing::api(fake.clone()), &slug(), &abbrev(SHA))
            .await
            .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert!(git.command_lines().is_empty());
        assert_eq!(fake.call_count(), 0);
    }

    /// `defaced` is a valid branch name and a valid short SHA. When no commit has it, the
    /// branch is what was meant.
    #[tokio::test]
    async fn a_hex_branch_name_falls_back_from_commit_to_branch() {
        let fake = Arc::new(on(
            on(
                on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                    paged(c, "[]")
                }),
                "GET",
                "/api/v1/repos/o/r/git/commits/defaced",
                Canned::json(404, r#"{"message":"sha not found"}"#),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/defaced",
            Canned::json(200, format!(r#"{{"name":"defaced","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_commit(
            Some(&FakeGit::not_a_repo()),
            &testing::api(fake),
            &slug(),
            &abbrev("defaced"),
        )
        .await
        .unwrap();
        assert_eq!(r.label, "branch defaced");
    }

    #[test]
    fn here_outside_a_checkout_is_a_usage_error_naming_the_positional() {
        let err = locate_here(&FakeGit::not_a_repo()).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("[TARGET]"), "{err}");
    }

    #[test]
    fn here_on_a_detached_head_is_the_local_commit() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        assert_eq!(locate_here(&git).unwrap(), Here::Detached(full(SHA)));
        let git = FakeGit::repo().with_branch("main");
        assert_eq!(locate_here(&git).unwrap(), Here::Branch("main".into()));
    }

    /// Here resolves to the *server's* commit for the branch, not the working tree's.
    #[tokio::test]
    async fn here_uses_the_servers_commit_for_the_branch() {
        let git = FakeGit::repo()
            .with_branch("main")
            .with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let here = locate_here(&git).unwrap();
        let r = resolve_here(&git, &testing::api(fake), &slug(), here).await.unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.selector, None, "hints for here must not name a target");
        assert!(
            git.command_lines().iter().any(|l| l == "rev-parse HEAD"),
            "{:?}",
            git.command_lines()
        );
    }

    // ------------------------------------------------------------------------------- runs

    fn run(id: i64, workflow: &str, event: &str, status: &str) -> ActionRun {
        ActionRun {
            id: RunId::new(id),
            workflow_id: workflow.into(),
            event: event.into(),
            status: status.into(),
            commit_sha: SHA.into(),
            ..Default::default()
        }
    }

    /// Every page is read, the SHA goes to the server as `head_sha`, and a run for another
    /// commit (an instance ignoring the filter) is dropped.
    #[tokio::test]
    async fn runs_for_a_sha_reads_every_page_and_keeps_only_that_sha() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let body = match page {
                    1 => format!(
                        r#"{{"total_count":3,"workflow_runs":[{{"id":3,"commit_sha":"{SHA}"}},{{"id":2,"commit_sha":"{OTHER}"}}]}}"#
                    ),
                    _ => format!(
                        r#"{{"total_count":3,"workflow_runs":[{{"id":1,"commit_sha":"{SHA}"}}]}}"#
                    ),
                };
                Canned::json(200, &body)
            },
        ));
        let runs = runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert_eq!(runs.iter().map(|r| r.id.get()).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(fake.call_count(), 2);
        assert!(fake.calls()[0].query.contains(&format!("head_sha={SHA}")), "{:?}", fake.calls());
    }

    /// A full page of runs, none of them for `SHA` — what a server ignoring `head_sha` sends.
    fn foreign_page(page: i64) -> String {
        let runs: Vec<String> = (0..RUNS_PAGE_SIZE as i64)
            .map(|i| format!(r#"{{"id":{},"commit_sha":"{OTHER}"}}"#, 100_000 - page * 100 - i))
            .collect();
        format!(r#"{{"total_count":100000,"workflow_runs":[{}]}}"#, runs.join(","))
    }

    /// Bug this prevents: on a server that ignores `head_sha`, every `fjo ci` (and every watch
    /// poll) paged the repository's entire history. The scan stops at the cap and says so.
    #[tokio::test]
    async fn a_server_ignoring_head_sha_is_scanned_up_to_the_cap() {
        let fake =
            Arc::new(on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/actions/runs", |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                Canned::json(200, foreign_page(page))
            }));
        let scan =
            scan_runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert!(scan.capped);
        assert!(scan.runs.is_empty());
        assert_eq!(fake.call_count(), RUNS_SCAN_PAGES as usize);
    }

    /// Runs are newest first, so once a commit's runs have been seen, a page without any means
    /// they are over — the common case on a filter-ignoring server costs a page or two, not ten.
    #[tokio::test]
    async fn the_scan_stops_at_the_first_page_without_a_match_after_one() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let body = match page {
                    1 => format!(
                        r#"{{"total_count":100000,"workflow_runs":[{{"id":9,"commit_sha":"{SHA}"}},{{"id":8,"commit_sha":"{OTHER}"}}]}}"#
                    ),
                    _ => foreign_page(page),
                };
                Canned::json(200, &body)
            },
        ));
        let scan =
            scan_runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert!(!scan.capped);
        assert_eq!(scan.runs.iter().map(|r| r.id.get()).collect::<Vec<_>>(), [9]);
        assert_eq!(fake.call_count(), 2);
    }

    /// Bug this prevents: a cancelled duplicate or a superseded failure being reported next to
    /// the run that replaced it, so a green commit reads as red.
    #[test]
    fn superseded_runs_are_dropped_and_the_rest_are_ordered_by_what_needs_attention() {
        let runs = vec![
            run(10, "ci.yml", "push", "failure"),
            run(14, "ci.yml", "push", "success"),
            run(11, "release.yml", "push", "failure"),
            run(12, "lint.yml", "push", "running"),
            run(13, "ci.yml", "pull_request", "cancelled"),
            run(15, "zz.yml", "push", "skipped"),
            run(17, "ab.yml", "push", "something-new"),
        ];
        let got: Vec<(i64, Verdict)> =
            latest_per_workflow(&runs).iter().map(|r| (r.id.get(), r.verdict())).collect();
        assert_eq!(
            got,
            [
                (13, Verdict::Failed),  // ci.yml, pull_request: a different workflow key
                (11, Verdict::Failed),  // release.yml
                (17, Verdict::Pending), // ab.yml: a status nobody can read is not a pass
                (12, Verdict::Pending), // lint.yml
                (14, Verdict::Passed),  // ci.yml push: superseded run 10 is gone
                (15, Verdict::Passed),  // skipped counts as passing
            ]
        );
    }
}
