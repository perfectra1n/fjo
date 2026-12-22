//! `fjo pr checkout` — get the code onto your disk, wherever it came from.
//!
//! # Why `refs/pull/<n>/head` and not the head branch
//!
//! The obvious implementation is "fetch the head branch from the head repository". It is also wrong
//! for the most common case: a pull request from a **fork** lives in a repository you may have no
//! remote for, may not be able to read anonymously, and whose owner can force-push at will.
//!
//! Forgejo — like Gitea and GitHub — publishes every pull request's tip inside the *base* repository
//! as `refs/pull/<index>/head`. Fetching that means one remote, one refspec, and identical handling
//! for a same-repository pull request, a fork's, and an **AGit** one, which has no head branch
//! anywhere at all and would be unreachable by any other route.
//!
//! For a same-repository pull request the local branch is additionally wired up
//! (`branch.<name>.remote` and `.merge`) so `git push` afterwards does the right thing. That is
//! deliberately *not* done for a fork's or an AGit pull request: pushing to `refs/pull/<n>/head`
//! would be rejected, and a push configuration that cannot work is worse than none.

use std::path::Path;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::context::git::{Checkout, FetchSpec, GitCtx};
use forgejo_core::error::render::Command;
use forgejo_core::types::RepoSlug;
use forgejo_model::PullRequest;

use super::common;
use crate::args::PrSelector;
use crate::cmd::support;
use crate::cmd::support::usage;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Check out a pull request locally.

Supports forks and AGit pull requests by fetching refs/pull/<number>/head from
the base repository. Use -f to force checkout; --force is a separate global option.

  fjo pr checkout 42
  fjo pr checkout 42 -b review/42
  fjo pr checkout 42 --detach
  fjo pr checkout 42 --worktree ../review-42")]
pub struct Args {
    /// Pull request number, URL, or branch
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Local branch name. Defaults to the pull request's head branch, or `pr/<number>`
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,

    /// Check out a detached HEAD instead of creating a branch
    #[arg(long, conflicts_with_all = ["branch", "worktree"])]
    pub detach: bool,

    /// Reset an existing local branch to the pull request's tip. `-f` only: `--force` is global
    #[arg(short = 'f')]
    pub force: bool,

    /// Update submodules after checking out
    #[arg(long)]
    pub recurse_submodules: bool,

    /// Check out into a new git worktree at this path instead of switching branches
    #[arg(long, value_name = "PATH")]
    pub worktree: Option<String>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    forgejo_core::context::require_git_repo(rt.git())?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten().ok_or_else(|| {
        usage(format!(
            "no git remote in this checkout points at {}, and that is where \
                 refs/pull/{}/head lives; add one with `git remote add upstream URL`",
            found.slug,
            found.index()
        ))
    })?;
    checkout(rt, globals, args, &remote, &found.slug, &found.pr)
}

fn checkout(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
) -> Result<()> {
    let git = rt.git();
    let index = pr.number.get();
    let pull_ref = format!("refs/pull/{index}/head");
    let retry =
        support::Reach::of(globals).in_repo("pr checkout", slug).operand(&index.to_string());

    if args.detach {
        // No local ref at all: fetch the pull request's head and detach onto its commit, named by
        // id rather than through `FETCH_HEAD`, which a dry run's fetch does not write. `--detach`
        // is for reading and testing, and leaving a branch behind after it would be litter.
        let head = fetch_head_commit(git, remote, &pull_ref, pr, &retry)?;
        git.checkout(&Checkout::Detach(head))?;
        support::note(rt.term(), &format!("checked out #{index} at a detached HEAD"));
        return post(rt, git, args);
    }

    let branch = local_branch(args, pr);
    let refspec = format!("{pull_ref}:{branch}");
    let exists = git.rev_exists(&format!("refs/heads/{branch}"))?;
    if exists && !args.force {
        let head = fetch_head_commit(git, remote, &pull_ref, pr, &retry)?;
        guard_existing_branch(git, &branch, &head, index)?;
    }
    git.fetch(&FetchSpec::new(remote).with_refspec(refspec).forced(args.force || exists))?;
    git.checkout(&Checkout::Rev(branch.clone()))?;

    // Only for a pull request whose head branch is in the base repository. See the module docs.
    if common::head_in_repo(slug, pr) {
        let head = pr.head.as_ref().map(|h| h.r#ref.clone()).unwrap_or_default();
        if !head.is_empty() {
            git.config_set_local(&format!("branch.{branch}.remote"), remote)?;
            git.config_set_local(&format!("branch.{branch}.merge"), &format!("refs/heads/{head}"))?;
        }
    } else {
        support::note(
            rt.term(),
            &format!(
                "#{index} comes from {}; `git push` is not configured, because refs/pull/{index}/head \
                 is read-only",
                origin_of(pr)
            ),
        );
    }

    if let Some(path) = &args.worktree {
        // The worktree is created *from* the branch we just fetched, so it works for a fork and for
        // AGit as well. `git worktree add` refuses a branch already checked out elsewhere, which is
        // why the branch is left where it is and the worktree gets a detached copy of its tip.
        git.worktree_add(Path::new(path), &branch, true)?;
        support::note(rt.term(), &format!("worktree for #{index} at {path}"));
        return post(rt, rt.git_in(path).as_ref(), args);
    }

    support::note(rt.term(), &format!("checked out #{index} as {branch}"));
    post(rt, git, args)
}

/// Fetch the pull request's head into no ref, and name its commit, as `<id>^{commit}`.
///
/// The commit is whatever `refs/pull/N/head` points at on the remote — `git ls-remote`, asked
/// before the fetch — not the API's `head.sha`, which can lag a push by a moment and, for a
/// fork, name a commit the fetch does not bring. Named by id rather than through `FETCH_HEAD`,
/// which a dry run's fetch does not write.
///
/// The advertised commit must be present after the fetch. If it is not, the ref moved between
/// the two (a force-push raced the fetch): it is asked once more and fetched again, and if it
/// still cannot be had the command says so — never a divergence claim about a commit it does not
/// have. A server that advertises no such ref (AGit, an odd proxy) falls back to the API's id,
/// but only once the fetch has made that commit present.
///
/// `retry` is this checkout, to run again.
fn fetch_head_commit(
    git: &dyn GitCtx,
    remote: &str,
    pull_ref: &str,
    pr: &PullRequest,
    retry: &Command,
) -> Result<String> {
    let fetch = || git.fetch(&FetchSpec::new(remote).with_refspec(pull_ref));
    let present = |id: &str| {
        let commit = format!("{id}^{{commit}}");
        git.rev_exists(&commit).map(|ok| ok.then_some(commit))
    };
    let advertised = git.ls_remote_ref(remote, pull_ref)?;
    fetch()?;
    if let Some(id) = advertised {
        if let Some(commit) = present(&id)? {
            return Ok(commit);
        }
        if let Some(id) = git.ls_remote_ref(remote, pull_ref)? {
            fetch()?;
            if let Some(commit) = present(&id)? {
                return Ok(commit);
            }
        }
        return Err(usage(format!(
            "could not resolve the pull request's head commit (it may have just been \
             force-pushed); retry `{retry}`"
        )));
    }
    let from_api = pr.head.as_ref().map(|h| h.sha.as_str()).filter(|sha| !sha.is_empty());
    if let Some(sha) = from_api {
        let commit = format!("{sha}^{{commit}}");
        if git.rev_exists(&commit)? {
            return Ok(commit);
        }
    }
    Err(usage(format!(
        "could not resolve the pull request's head commit: {remote} advertises no {pull_ref}, and \
         the commit the server reports for #{} is not in this checkout after fetching",
        pr.number.get()
    )))
}

/// Fetching over an existing branch that has diverged loses commits. So the head is fetched
/// first (objects only, into no ref) and the branch compared with it by commit id; refusing and
/// naming the two ways out beats either silently discarding work or silently doing nothing.
fn guard_existing_branch(git: &dyn GitCtx, branch: &str, head: &str, index: i64) -> Result<()> {
    if git.is_ancestor(branch, head)? {
        return Ok(());
    }
    Err(usage(format!(
        "local branch {branch} already exists and has commits #{index} does not; pass -f to reset \
         it to the pull request's tip, or `-b NAME` to check out under another name"
    )))
}

fn post(rt: &Runtime, git: &dyn GitCtx, args: &Args) -> Result<()> {
    if args.recurse_submodules {
        git.update_submodules()?;
        support::note(rt.term(), "submodules updated");
    }
    Ok(())
}

/// The local branch name: `-b`, the pull request's own head branch, or `pr/<number>`.
///
/// `pr/<number>` is the fallback for a fork's or an AGit pull request, where the head branch name is
/// either somebody else's or does not exist. It is also collision-proof, which a contributor's
/// `patch-1` very much is not.
pub(crate) fn local_branch(args: &Args, pr: &PullRequest) -> String {
    if let Some(name) = &args.branch {
        return name.clone();
    }
    let index = pr.number.get();
    match pr.head.as_ref() {
        // AGit pull requests have `flow == 1` and no usable head branch name.
        Some(head) if pr.flow != 1 && !head.r#ref.is_empty() && !head.r#ref.contains('/') => {
            head.r#ref.clone()
        }
        _ => format!("pr/{index}"),
    }
}

fn origin_of(pr: &PullRequest) -> String {
    if common::is_agit(pr) {
        return "an AGit push (no branch)".to_owned();
    }
    pr.head
        .as_ref()
        .and_then(|h| h.repo.as_ref())
        .map(|r| r.full_name.clone())
        .unwrap_or_else(|| "a repository that no longer exists".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::types::ids::IssueIndex;
    use forgejo_model::{PrBranchInfo, Repository};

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

    fn pr(head_ref: &str, head_repo: Option<&str>, flow: i64) -> PullRequest {
        PullRequest {
            number: IssueIndex::new(42),
            flow,
            head: Some(PrBranchInfo {
                r#ref: head_ref.to_owned(),
                label: head_ref.to_owned(),
                repo: head_repo
                    .map(|full| Repository { full_name: full.to_owned(), ..Repository::default() }),
                ..PrBranchInfo::default()
            }),
            ..PullRequest::default()
        }
    }

    #[test]
    fn the_local_branch_is_the_head_branch_when_there_is_one() {
        assert_eq!(local_branch(&args(&["fjo"]), &pr("tabs", Some("them/proj"), 0)), "tabs");
        assert_eq!(local_branch(&args(&["fjo", "-b", "mine"]), &pr("tabs", None, 0)), "mine");
    }

    /// Bug this prevents: naming a local branch after an AGit pull request's internal ref, which is
    /// not a branch name and would make `git checkout` fail with a confusing message.
    #[test]
    fn an_agit_pull_request_gets_a_pr_number_branch() {
        assert_eq!(local_branch(&args(&["fjo"]), &pr("", None, 1)), "pr/42");
        // A head "ref" with a slash in it is not a branch we should reuse either.
        assert_eq!(local_branch(&args(&["fjo"]), &pr("refs/pull/42/head", None, 0)), "pr/42");
    }

    /// Bug this prevents: configuring `git push` for a branch fetched from `refs/pull/<n>/head`,
    /// which is read-only — so the user's next `git push` fails and blames them.
    #[test]
    fn push_configuration_is_only_written_for_a_same_repository_pull_request() {
        let slug = RepoSlug::new("them", "proj");
        assert!(common::head_in_repo(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_in_repo(&slug, &pr("tabs", Some("alice/proj"), 0)), "a fork");
        assert!(!common::head_in_repo(&slug, &pr("tabs", None, 0)), "a deleted fork");
        assert!(!common::head_in_repo(&slug, &pr("", None, 1)), "AGit");
    }

    /// Bug this prevents: a pull request from the repository itself being taken for a fork
    /// when `-R` (or the remote) spells the owner in another case — so no push is configured,
    /// and the checkout says the branch came from somewhere else. Forgejo's names are
    /// case-insensitive.
    #[test]
    fn the_head_repository_is_compared_ignoring_case() {
        let slug = RepoSlug::new("Them", "Proj");
        assert!(common::head_in_repo(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_in_repo(&slug, &pr("tabs", Some("them/proj2"), 0)));
    }

    #[test]
    fn the_note_says_where_a_foreign_pull_request_came_from() {
        assert_eq!(origin_of(&pr("", None, 1)), "an AGit push (no branch)");
        assert_eq!(origin_of(&pr("tabs", Some("alice/proj"), 0)), "alice/proj");
        assert!(origin_of(&pr("tabs", None, 0)).contains("no longer exists"));
    }

    fn retry() -> Command {
        Command::new("pr checkout").operand("5").with_repo(&RepoSlug::new("o", "r"))
    }

    fn with_sha(sha: &str) -> PullRequest {
        let mut p = pr("feature", None, 0);
        if let Some(h) = p.head.as_mut() {
            h.sha = sha.to_owned();
        }
        p
    }

    /// Bug this prevents: trusting the API's `head.sha`, which lags a push and, for a fork, may
    /// name a commit the fetch never brings — so the existing-branch check compared with the
    /// wrong commit and reported divergence that was not there. The ref the fetch takes is what
    /// names the commit; nothing names `FETCH_HEAD`.
    #[test]
    fn the_head_commit_is_the_one_the_pull_ref_advertises() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let git = FakeGit::repo()
            .with_advertised(pull, "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("feature", "fresh^{commit}");
        let head = fetch_head_commit(&git, "origin", pull, &with_sha("stale"), &retry()).unwrap();
        assert_eq!(head, "fresh^{commit}", "the advertised commit, not the API's");
        guard_existing_branch(&git, "feature", &head, 5).expect("behind the real head: fine");
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote origin refs/pull/5/head"), "{lines}");
        assert!(!lines.contains("FETCH_HEAD") && !lines.contains("stale"), "{lines}");

        let diverged = FakeGit::repo().with_advertised(pull, "fresh");
        let e = guard_existing_branch(&diverged, "feature", "fresh^{commit}", 5).unwrap_err();
        assert!(e.to_string().contains("`-b NAME`"), "{e}");
        crate::cmd::support::testing::assert_pasteable(&e.to_string());
    }

    /// Bug this prevents: a force-push between `ls-remote` and the fetch leaving fjo holding an
    /// id it never fetched, and reporting the existing branch as diverged from a commit it does
    /// not have. The ref is asked once more and fetched again; failing that, a clear refusal.
    #[test]
    fn a_head_that_moves_under_the_fetch_is_asked_for_once_more() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let raced = FakeGit::repo()
            .with_advertised(pull, "gone")
            .with_advertised(pull, "new")
            .with_rev("new^{commit}");
        let head = fetch_head_commit(&raced, "origin", pull, &with_sha("api"), &retry()).unwrap();
        assert_eq!(head, "new^{commit}");
        let lines = raced.command_lines();
        assert_eq!(lines.iter().filter(|l| l.starts_with("ls-remote")).count(), 2, "{lines:?}");

        let lost = FakeGit::repo().with_advertised(pull, "gone").with_advertised(pull, "also-gone");
        let e = fetch_head_commit(&lost, "origin", pull, &with_sha("api"), &retry()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("may have just been force-pushed"), "{e}");
        assert!(e.to_string().contains("retry `fjo pr checkout 5 -R o/r`"), "{e}");
        assert!(
            !e.to_string().contains("diverged") && !e.to_string().contains("has commits"),
            "{e}"
        );
    }

    /// No advertised ref (AGit): the API's commit, but only if the fetch made it present; if not,
    /// a clear refusal rather than a divergence claim based on a commit that is not there.
    #[test]
    fn an_unadvertised_head_falls_back_to_the_api_commit_only_when_present() {
        use forgejo_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let present = FakeGit::repo().with_rev("apisha^{commit}");
        let head =
            fetch_head_commit(&present, "origin", pull, &with_sha("apisha"), &retry()).unwrap();
        assert_eq!(head, "apisha^{commit}");

        for p in [with_sha("apisha"), with_sha("")] {
            let e = fetch_head_commit(&FakeGit::repo(), "origin", pull, &p, &retry()).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(
                e.to_string().contains("could not resolve the pull request's head commit"),
                "{e}"
            );
        }
    }

    /// `--detach` creates no branch, so `-b` and `--worktree` have nothing to name.
    #[test]
    fn detach_excludes_the_flags_that_need_a_branch() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(<Harness as clap::Parser>::try_parse_from(["fjo", "--detach", "-b", "x"]).is_err());
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--detach", "--worktree", "p"])
                .is_err()
        );
    }
}
