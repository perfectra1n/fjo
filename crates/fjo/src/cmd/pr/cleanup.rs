//! The local branch of a pull request that is done with: found, checked and deleted.
//!
//! `pr merge -d` does it best effort, since what it was asked for has happened, and `pr clean` as
//! its whole job. The rule for both is in [`prune`]: a branch goes only when everything on it
//! reached the server, which is when its tip is the pull request's head commit or an ancestor of
//! it. A squash or a rebase leaves the branch "unmerged" as far as git can tell, which is why the
//! head commit is what counts, and why the deletion is forced once it does.

use forgejo_core::context::git::{BranchName, Checkout, FetchSpec, GitCtx, Refspec};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::PullRequest;

use super::common::{self, Found};
use super::record;
use crate::cmd::support::steps;
use crate::cmd::support::tree_moves::{self, Blocked};

/// How the local branch is looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// The one `pr checkout` made for the pull request, or the one named like a head in the same
    /// repository.
    Name,
    /// Failing those, one at the head commit, whatever it is called.
    HeadCommit,
}

/// What [`prune`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pruned {
    /// `switched_to` is the base branch, when the branch was the one checked out.
    Deleted { branch: String, switched_to: Option<String> },
    /// The branch is still there, and why: a clause after "it was kept: ".
    Kept { branch: String, why: String },
    /// No local branch is this pull request's.
    None,
}

/// The local branch of `found`, if there is one. Never the base or the default branch, whatever
/// name or commit they share with the head.
pub fn find_local(git: &dyn GitCtx, found: &Found, by: Match) -> Option<String> {
    let (pr, here) = (&found.pr, |name: &str| {
        BranchName::new(name).is_ok_and(|b| git.rev_exists(&b.full()).unwrap_or(false))
    });
    let recorded = record::recorded_checkouts(git).into_iter().find(|(name, repo, n)| {
        record::record_names((name, repo, *n), &found.slug, pr) && here(name)
    });
    if let Some((name, ..)) = recorded {
        return Some(name);
    }
    // A fork's branch has no namesake here: a local `main` is not its `main`.
    let named = common::head_branch(pr);
    if common::head_in_repo(&found.slug, pr)
        && !named.is_empty()
        && !record::protected_name(named, pr)
        && here(named)
    {
        return Some(named.to_owned());
    }
    let head = pr.head.as_ref().filter(|h| by == Match::HeadCommit && !h.sha.is_empty())?;
    let current = git.current_branch().ok().flatten();
    let mut at_the_head: Vec<_> = git
        .local_branches()
        .unwrap_or_default()
        .into_iter()
        .filter(|b| b.tip == head.sha && !record::protected(b, pr))
        .filter(|b| record::commit_match_is_the_heads(git, b, pr))
        .collect();
    // The one you are on before a stray copy.
    at_the_head.sort_by_key(|b| Some(&b.name) != current.as_ref());
    at_the_head.into_iter().next().map(|b| b.name)
}

/// Delete the local branch of `found`, whose head commit is the one it was merged or closed with,
/// if everything on it is in that commit. The commit is fetched from `remote` when it is not here.
/// A branch that is checked out is left for the base branch first.
///
/// The only error is a write that a dry run withheld: whatever else goes wrong keeps the branch.
pub fn prune(git: &dyn GitCtx, found: &Found, remote: Option<&str>, by: Match) -> Result<Pruned> {
    let pr = &found.pr;
    let (Some(branch), Some(head)) = (find_local(git, found, by), pr.head.as_ref()) else {
        return Ok(Pruned::None);
    };
    let n = pr.number;
    let kept = |why: String| Ok(Pruned::Kept { branch: branch.clone(), why });
    let delete = delete_by_hand(&branch);
    if !head_commit_available(git, pr, remote)? {
        // A clone of something else has nothing to do with this pull request.
        return match remote {
            None => Ok(Pruned::None),
            Some(remote) => kept(format!(
                "the head commit of #{n} could not be fetched from {remote} to compare it with; \
                 `{delete}` deletes it, if nothing on it is unpushed"
            )),
        };
    }
    if !git.is_ancestor(&format!("refs/heads/{branch}"), &head.sha).unwrap_or(false) {
        return kept(format!(
            "it has commits that #{n} does not; `{delete}` deletes it, once they are safe"
        ));
    }
    let on_it = git.current_branch().ok().flatten().as_deref() == Some(branch.as_str());
    if !on_it && let Ok(Some(path)) = git.branch_in_use(&branch) {
        return kept(format!(
            "it is checked out in {}; `{delete}` deletes it, once it is not",
            path.display()
        ));
    }
    let switched_to = if on_it {
        let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
        if base.is_empty() {
            return kept(format!("you are on it; switch away, and `{delete}` deletes it"));
        }
        let Ok(onto) = BranchName::new(&base) else {
            return kept(format!(
                "you are on it, and git cannot switch to a branch called {base:?}; once you are \
                 elsewhere, `{delete}` deletes it"
            ));
        };
        if let Ok(Some(operation)) = git.operation() {
            return kept(format!(
                "you are on it, with a {} in progress ({}); once you are elsewhere, `{delete}` \
                 deletes it",
                operation.command(),
                operation.ways_out()
            ));
        }
        if let Err(e) = tree_moves::switch(git, &Checkout::Branch(onto)) {
            if forgejo_core::dry_run::withheld(&e) {
                return Err(e);
            }
            let why = if let Some(blocked) = Blocked::of(&e) {
                format!(
                    "you are on it, and switching to {base} would {}; move {} aside",
                    blocked.said(),
                    blocked.them()
                )
            } else if let Ok(Some(path)) = git.branch_in_use(&base) {
                format!("you are on it, and {base} is checked out in {}", path.display())
            } else {
                format!("you are on it, and git did not switch to {base} ({})", git_said(&e))
            };
            return kept(format!("{why}; once you are elsewhere, `{delete}` deletes it"));
        }
        Some(base)
    } else {
        None
    };
    let Ok(name) = BranchName::new(&branch) else {
        return kept("git here cannot be given its name".to_owned());
    };
    let argv = ["branch", "-D", name.as_str()];
    match git.run(&argv) {
        Ok(_) => Ok(Pruned::Deleted { branch, switched_to }),
        Err(e) if forgejo_core::dry_run::withheld(&e) => Err(e),
        Err(e) => {
            // Back to where it was, so that nothing has changed.
            if switched_to.is_some() {
                let _ = git.checkout(&Checkout::Branch(name));
            }
            kept(format!("git did not delete it ({})", git_said(&e)))
        }
    }
}

/// `git branch -D BRANCH`, for a message: git lets a branch hold `;`, `&` and `$`.
fn delete_by_hand(branch: &str) -> impl std::fmt::Display + use<> {
    steps::git(None, &["branch", "-D", branch])
}

/// What git said when it refused, on one line.
fn git_said(e: &Error) -> String {
    let said = match e.kind() {
        ErrorKind::GitFailed { stderr, .. } if !stderr.trim().is_empty() => stderr.clone(),
        _ => e.to_string(),
    };
    said.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Whether the pull request's head commit is in this clone, fetching `refs/pull/N/head` from
/// `remote` first when it is not. `<sha>^{commit}`, because `rev-parse --verify` accepts any
/// well-formed full id without looking for the object.
fn head_commit_available(git: &dyn GitCtx, pr: &PullRequest, remote: Option<&str>) -> Result<bool> {
    let Some(sha) = pr.head.as_ref().map(|h| h.sha.as_str()).filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    let present = || git.rev_exists(&format!("{sha}^{{commit}}")).unwrap_or(false);
    if present() {
        return Ok(true);
    }
    let Some(remote) = remote else { return Ok(false) };
    let own_ref = Refspec::pull_head(pr.number.get());
    match git.fetch(&FetchSpec::new(remote).with_refspec(own_ref).quiet()) {
        Ok(()) => Ok(present()),
        Err(e) if forgejo_core::dry_run::withheld(&e) => Err(e),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use fjo_testenv::git as sh;
    use forgejo_core::context::git::{FakeGit, GitCli, GitOutput};
    use forgejo_core::types::RepoSlug;
    use forgejo_model::{PrBranchInfo, Repository};

    use super::*;

    const HEAD: &str = "1111111111111111111111111111111111111111";

    /// Pull request 7 of `them/proj`, from `topic` of `head_repo` into `main`.
    fn found(head_repo: &str) -> Found {
        let side = |name: &str, repo: &str| {
            Some(PrBranchInfo {
                r#ref: name.into(),
                label: name.into(),
                sha: HEAD.into(),
                repo: Some(Repository {
                    full_name: repo.into(),
                    default_branch: "trunk".into(),
                    ..Repository::default()
                }),
                ..PrBranchInfo::default()
            })
        };
        Found {
            slug: RepoSlug::new("them", "proj"),
            pr: PullRequest {
                number: 7.into(),
                head: side("topic", head_repo),
                base: side("main", "them/proj"),
                ..PullRequest::default()
            },
        }
    }

    fn with_head() -> FakeGit {
        FakeGit::repo().with_rev(&format!("{HEAD}^{{commit}}"))
    }

    /// A clone where all of `topic` is in the head.
    fn merged() -> FakeGit {
        with_head().with_rev("refs/heads/topic").with_ancestor("refs/heads/topic", HEAD)
    }

    fn pruned(git: &FakeGit, by: Match) -> Pruned {
        prune(git, &found("them/proj"), Some("origin"), by).unwrap()
    }

    fn deleted(branch: &str, switched_to: Option<&str>) -> Pruned {
        Pruned::Deleted { branch: branch.to_owned(), switched_to: switched_to.map(str::to_owned) }
    }

    /// Why `topic` was kept; that nothing was deleted is checked too.
    fn kept(git: &FakeGit) -> String {
        let Pruned::Kept { branch, why } = pruned(git, Match::Name) else { panic!("not kept") };
        assert_eq!(branch, "topic");
        why
    }

    /// Nothing was switched, fetched or deleted.
    fn untouched(git: &FakeGit) {
        for write in ["checkout", "switch", "fetch", "branch"] {
            assert!(git.action_starting_with(&[write]).is_none(), "{:?}", git.command_lines());
        }
    }

    /// Bug this prevents: advice that, pasted, runs what somebody called a branch.
    #[test]
    fn the_advised_branch_deletion_is_one_word_for_the_branch() {
        assert_eq!(delete_by_hand("fix/7").to_string(), "git branch -D fix/7");
        assert_eq!(delete_by_hand("x;reboot").to_string(), "git branch -D 'x;reboot'");
    }

    /// The local branch goes when everything on it reached the server: its tip is the pull
    /// request's head commit, or an ancestor of it.
    #[test]
    fn a_local_branch_with_nothing_unpushed_is_deleted() {
        let git = merged();
        assert_eq!(pruned(&git, Match::Name), deleted("topic", None));
        assert!(git.action_starting_with(&["checkout"]).is_none(), "{:?}", git.command_lines());
        assert_eq!(
            pruned(&merged().with_branch("topic"), Match::Name),
            deleted("topic", Some("main"))
        );
    }

    /// Bug this prevents: `pr merge -d` force-deleting a local branch that carried commits never
    /// pushed — they were in no merge, and `-D` threw them away.
    #[test]
    fn a_local_branch_with_unpushed_commits_is_kept() {
        let git = with_head().with_branch("topic").with_rev("refs/heads/topic");
        let why = kept(&git);
        assert!(why.contains("commits that #7 does not") && why.contains("git branch -D topic"));
        untouched(&git);
    }

    /// Bug this prevents: a head commit this clone never fetched read as "the branch has unpushed
    /// commits". It is fetched as the pull ref first; when it still cannot be had, the branch is
    /// kept without deleting anything, and the warning says the check could not be made.
    #[test]
    fn a_head_commit_missing_locally_is_fetched_before_judging() {
        let git =
            FakeGit::repo().with_rev("refs/heads/topic").with_ancestor("refs/heads/topic", HEAD);
        assert!(kept(&git).contains("could not be fetched from origin"));
        let fetch = git.action_starting_with(&["fetch"]).expect("a fetch");
        assert!(fetch.line().contains("refs/pull/7/head"), "{}", fetch.line());
        assert!(git.action_starting_with(&["branch"]).is_none());
    }

    /// Bug this prevents: `pr merge -d` on a fork's pull request force-deleting the local branch
    /// that merely shares the head's name — `main`, typically — which is not the head at all.
    #[test]
    fn a_forks_head_never_touches_a_local_branch_of_the_same_name() {
        let git = merged();
        assert_eq!(
            prune(&git, &found("al/fork"), Some("origin"), Match::Name).unwrap(),
            Pruned::None
        );
        untouched(&git);
    }

    /// Bug this prevents: in a checkout that is not a clone of this repository, a same-named
    /// local branch called the pull request's, and `git branch -D` suggested for it.
    #[test]
    fn outside_a_clone_of_the_repository_the_branch_is_left_quietly() {
        let git = FakeGit::repo().with_rev("refs/heads/topic");
        assert_eq!(prune(&git, &found("them/proj"), None, Match::Name).unwrap(), Pruned::None);
        untouched(&git);
    }

    /// Bug this prevents: the switch to the base made, and then the branch not deleted, leaving
    /// the user somewhere else with nothing said.
    #[test]
    fn a_branch_that_cannot_be_deleted_changes_nothing() {
        let git = merged().with_branch("main").with_worktree_branch("topic");
        assert!(kept(&git).contains("it is checked out in"), "in another worktree");
        untouched(&git);

        let git = merged()
            .with_branch("topic")
            .with_response(GitOutput::success())
            .with_response(GitOutput::failure(1, "error: cannot delete"))
            .with_response(GitOutput::success());
        assert!(kept(&git).contains("cannot delete"));
        let lines = git.command_lines();
        assert!(lines.last().is_some_and(|l| l.starts_with("checkout") && l.contains("topic")));

        let refused = GitOutput::failure(1, "error: Your local changes would be overwritten");
        let git = merged().with_branch("topic").with_response(refused);
        assert!(kept(&git).contains("Your local changes would be overwritten"));
        assert!(git.action_starting_with(&["branch"]).is_none());
    }

    #[test]
    fn by_its_commit_a_branch_of_another_name_is_found() {
        let copy = || {
            with_head().with_local_branch("mine", HEAD, None).with_ancestor("refs/heads/mine", HEAD)
        };
        assert_eq!(pruned(&copy(), Match::HeadCommit), deleted("mine", None));
        assert_eq!(pruned(&copy(), Match::Name), Pruned::None);
        // The one named after the head comes first.
        let both = copy().with_rev("refs/heads/topic").with_ancestor("refs/heads/topic", HEAD);
        assert_eq!(pruned(&both, Match::HeadCommit), deleted("topic", None));
    }

    /// Bug this prevents: after a fast-forward the base's tip *is* the head commit, so matching
    /// by commit alone found `main`, the default branch or a branch tracking one, and deleted it.
    #[test]
    fn a_fast_forwarded_base_is_never_taken_for_the_head() {
        let git = with_head()
            .with_local_branch("main", HEAD, Some("origin"))
            .with_tracking_branch("stable", HEAD, "origin", "main")
            .with_local_branch("trunk", HEAD, None)
            .with_local_branch("cut-from-it", HEAD, None)
            .with_ancestor("refs/heads/main", HEAD);
        assert_eq!(pruned(&git, Match::HeadCommit), Pruned::None);
        untouched(&git);
    }

    /// Bug this prevents: `git checkout docs`, where `docs` is a directory and no branch, putting
    /// its files back as they were committed, over work that was not.
    #[test]
    fn a_base_named_like_a_directory_never_checks_out_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let out = sh().current_dir(root).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@example.org"]);
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/x"), "committed\n").unwrap();
        run(&["add", "docs/x"]);
        run(&["commit", "-q", "-m", "a"]);
        run(&["checkout", "-q", "-b", "topic"]);
        std::fs::write(root.join("docs/x"), "mine\n").unwrap();
        let mut found = found("them/proj");
        found.pr.head.as_mut().unwrap().sha = run(&["rev-parse", "HEAD"]);
        found.pr.base.as_mut().unwrap().r#ref = "docs".into();
        let pruned = prune(&GitCli::in_dir(root), &found, Some("origin"), Match::Name).unwrap();
        assert!(matches!(pruned, Pruned::Kept { .. }), "{pruned:?}");
        assert_eq!(std::fs::read_to_string(root.join("docs/x")).unwrap(), "mine\n");
        assert_eq!(run(&["branch", "--show-current"]), "topic");
    }

    /// Bug this prevents: `git checkout -f`, for a base branch that is called so, when the branch
    /// to delete is the one checked out.
    #[test]
    fn a_base_branch_called_like_an_option_is_not_switched_to() {
        let mut found = found("them/proj");
        found.pr.base.as_mut().unwrap().r#ref = "-f".to_owned();
        let git = merged().with_branch("topic");
        let done = prune(&git, &found, Some("origin"), Match::Name).unwrap();
        assert!(matches!(&done, Pruned::Kept { why, .. } if why.contains("-f")), "{done:?}");
        untouched(&git);
    }
}
