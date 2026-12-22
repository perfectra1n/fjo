//! Which local branch is a pull request's, and which pull request a local branch's.
//!
//! `fjo pr checkout` writes `branch.<name>.fjo-pr = owner/name#N` on the branch it makes, since
//! neither the name (`pr/7`) nor the upstream says it for a fork's head. Failing that, a branch is
//! a pull request's by the head's name in the same repository, by tracking the head, or by being
//! at its commit; and never by a name a fork happens to share.

use forgejo_core::Result;
use forgejo_core::config::Instance;
use forgejo_core::context::git::{GitCtx, LocalBranch};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::PullRequest;

use super::common;

/// Whether `name` is the pull request's base branch or the repository's default branch, which
/// nothing here ever takes for the pull request's or deletes, locally or on the server.
///
/// git-flow's `develop` → `main` is why the head side needs it too: `develop` is the head, it is
/// often the default branch, and it must outlive every release.
pub fn protected_name(name: &str, pr: &PullRequest) -> bool {
    let base = pr.base.as_ref().map(|b| b.r#ref.as_str()).filter(|b| !b.is_empty());
    let default = pr
        .base
        .as_ref()
        .and_then(|b| b.repo.as_ref())
        .map(|r| r.default_branch.as_str())
        .filter(|d| !d.is_empty());
    base == Some(name) || default == Some(name)
}

/// Whether the local `branch` must never be matched to the pull request by its commit:
/// [`protected_name`], or a branch tracking one. After a fast-forward-only (or rebase) merge the
/// base's tip *is* the head commit, so a match by commit alone would find `main` (or a copy of it
/// under another name) and delete it. A match by the head's name uses [`protected_name`] alone.
/// Shared by `pr clean` and `pr list --local`.
pub fn protected(branch: &LocalBranch, pr: &PullRequest) -> bool {
    protected_name(&branch.name, pr)
        || branch.upstream.as_deref().is_some_and(|up| protected_name(up, pr))
}

/// The key `pr checkout` records on the branch it makes for a pull request:
/// `branch.<name>.fjo-pr = owner/name#N`.
const KEY_PR: &str = "fjo-pr";

/// Record on `branch` that `pr checkout` made it for `slug`'s #`number`, so it is found again
/// whatever it is named (`pr/N`) and whatever it tracks (a head named like the default branch).
pub fn record_checkout(
    git: &dyn GitCtx,
    branch: &str,
    slug: &RepoSlug,
    number: IssueIndex,
) -> Result<()> {
    git.config_set_local(&format!("branch.{branch}.{KEY_PR}"), &format!("{slug}#{number}"))
}

/// Every local branch's recorded pull request ([`record_checkout`]): `(branch, repository,
/// number)`.
pub fn recorded_checkouts(git: &dyn GitCtx) -> Vec<(String, RepoSlug, i64)> {
    let pattern = format!(r"^branch\..*\.{KEY_PR}$");
    git.config_get_regexp(&pattern)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, value)| {
            // git writes the last part of a key in lower case, and a branch's name as it is.
            let name = key.strip_prefix("branch.")?.strip_suffix(&format!(".{KEY_PR}"))?;
            let (repo, number) = value.rsplit_once('#')?;
            Some((name.to_owned(), repo.parse().ok()?, number.parse().ok()?))
        })
        .collect()
}

/// Whether the record `(name, repo, number)` ([`recorded_checkouts`]) names `pr`, of `slug`, for
/// the branch `name`: the same repository and number, and never on the pull request's base or
/// default branch, which no checkout of it is. The one reading of a record, for `pr clean` and
/// `pr list --local`.
pub fn record_names(
    (name, repo, number): (&str, &RepoSlug, i64),
    slug: &RepoSlug,
    pr: &PullRequest,
) -> bool {
    repo.same_repo(slug) && number == pr.number.get() && !protected_name(name, pr)
}

/// Whether `branch`, whose tip is the pull request's head commit, is the head's by that commit:
/// it tracks the head branch, or the base is not *at* that commit. After a fast-forward or
/// rebase merge the base's tip is the head commit (the merge commit is the head), so a branch
/// cut from the updated base (`git switch -c next-thing` on `main`) is there too and is not the
/// pull request's. After an ordinary merge the base is at the merge commit, so a branch at the
/// head commit (`git fetch origin pull/7/head:review`) is still the head's copy, though the base
/// has that commit among its ancestors. Shared by `pr clean` and `pr list --local`.
pub fn commit_match_is_the_heads(git: &dyn GitCtx, branch: &LocalBranch, pr: &PullRequest) -> bool {
    let Some(head) = pr.head.as_ref() else { return false };
    if branch.upstream.as_deref() == Some(head.r#ref.as_str()) && !head.r#ref.is_empty() {
        return true;
    }
    let base = pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default();
    let base_tip = (!base.is_empty())
        .then(|| git.ref_id(&format!("refs/heads/{base}")).ok().flatten())
        .flatten();
    let base_at_head = (!pr.merge_commit_sha.is_empty() && pr.merge_commit_sha == head.sha)
        || base_tip.as_deref() == Some(&head.sha);
    !base_at_head
}

/// The clone a branch is read in: its branches' tips and upstreams, and the instance its remotes'
/// URLs are read against.
#[derive(Clone, Copy)]
pub struct Clone<'a> {
    pub git: &'a dyn GitCtx,
    pub host: &'a Instance,
}

impl<'a> Clone<'a> {
    pub fn of(rt: &'a crate::runtime::Runtime) -> Self {
        Self { git: rt.git(), host: rt.host() }
    }
}

/// Whether `pr`, whose head is named like the local branch `local`, is that branch's, besides the
/// record `pr checkout` leaves: the one rule every verb's "this branch's pull request" follows.
///
/// A head in this repository is the branch of its name. A fork's is never the branch by its name
/// alone (`alice/r`'s `main` is not your `main`): only when the branch tracks that fork's, or is
/// at the head commit, and never by commit for the base or default branch, nor where the base has
/// that commit already ([`commit_match_is_the_heads`]).
pub fn is_the_branchs(
    clone: Clone<'_>,
    slug: &RepoSlug,
    local: &LocalBranch,
    pr: &PullRequest,
) -> bool {
    let Some(head) = pr.head.as_ref() else { return false };
    if common::head_in_repo(slug, pr) {
        return common::head_branch(pr) == local.name;
    }
    let at_the_head = !head.sha.is_empty()
        && local.tip.eq_ignore_ascii_case(&head.sha)
        && !protected(local, pr)
        && commit_match_is_the_heads(clone.git, local, pr);
    at_the_head || tracks_the_head(clone, local, pr)
}

/// Whether `local` tracks `pr`'s head branch in the head's own repository: its upstream is the
/// head's name, on a remote whose URL names that repository.
fn tracks_the_head(clone: Clone<'_>, local: &LocalBranch, pr: &PullRequest) -> bool {
    let Some(head) = pr.head.as_ref().filter(|_| !common::is_agit(pr)) else { return false };
    let Some(repo) = head.repo.as_ref().and_then(|r| r.full_name.parse::<RepoSlug>().ok()) else {
        return false;
    };
    let (Some(remote), Some(upstream)) = (&local.remote, &local.upstream) else { return false };
    !head.r#ref.is_empty()
        && *upstream == head.r#ref
        && crate::cmd::repo::remotes_in(clone.git, clone.host, &repo)
            .is_ok_and(|named| named.contains(remote))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing;

    /// A fork's pull request checked out as `pr/7`, its head `patch-1` in `alice/r`.
    fn on_a_fork_checkout() -> forgejo_core::context::git::FakeGit {
        forgejo_core::context::git::FakeGit::repo()
            .with_branch("pr/7")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_config("branch.pr/7.fjo-pr", "o/r#7")
    }

    /// Bug this prevents: on `pr/7`, the branch `pr checkout` made for a fork's pull request,
    /// `pr view` with no argument scanning for a pull request whose head is `pr/7`, which none
    /// is, and saying there is none. The pull request recorded on the branch is the current
    /// branch's, before any scan by name.
    #[test]
    fn the_current_branchs_recorded_pull_request_is_found_first() {
        let pr = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "view", "--json", "number"],
            fake.clone(),
            on_a_fork_checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":7}"#);
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls").is_empty(), "no scan");
    }

    /// Bug this prevents: `pr view pr/7`, the branch typed, scanning for a pull request whose
    /// head is `pr/7`, which none is, and saying there is none, though the branch with no
    /// argument finds #7 by its record. When the scan finds none, the record answers.
    #[test]
    fn a_typed_branchs_recorded_pull_request_is_found_too() {
        let pr = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        // No pull request has `pr/7` as its head: only the record knows it.
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, "[]")
        }));
        let on_main = || on_a_fork_checkout().with_branch("main");
        let (result, out) = testing::run_captured(
            &["pr", "view", "pr/7", "--json", "number"],
            fake.clone(),
            on_main,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":7}"#);
    }

    /// Bug this prevents: `pr checkout 7 -b fix`, then #12 opened from the server's branch
    /// `fix`: `pr merge fix` (any verb given `fix`) acting on #7, which the local branch `fix`
    /// was checked out for, rather than #12, whose head `fix` is. A typed branch is the server's
    /// first; the record answers only when no pull request has it.
    #[test]
    fn a_typed_branch_is_the_servers_head_before_a_record() {
        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let twelve = r#"{"number":12,"title":"fix","state":"open","head":{"ref":"fix","sha":"def","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let list = format!("[{twelve},{seven}]");
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.fjo-pr", "o/r#7")
        };
        let (result, out) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake, git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":12}"#);
    }

    /// Bug this prevents: a typed branch the capped scan did not find answered by the record,
    /// though a pull request past the cap may have it as its head. Only a complete scan lets the
    /// record answer; a capped one keeps its hint to pass the number.
    #[test]
    fn a_capped_scan_does_not_fall_back_to_the_record() {
        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let others: Vec<String> = (100..200)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"other-{n}","sha":"s{n}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
                )
            })
            .collect();
        let list = format!("[{}]", others.join(","));
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.fjo-pr", "o/r#7")
        };
        let (result, _) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake.clone(), git);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e:?}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("100 most recent pull requests"), "{said}");
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/7").is_empty(), "no record");
    }

    /// Bug this prevents: on `fix`, whose recorded #7 is closed, a capped scan that missed the
    /// branch falling back to #7, though a pull request past the cap may have it as its head.
    /// With no argument too, only a complete scan lets the record answer.
    #[test]
    fn a_capped_scan_does_not_fall_back_to_a_closed_record_for_the_current_branch() {
        let seven = r#"{"number":7,"title":"t","state":"closed","head":{"ref":"fix","sha":"abc","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let others: Vec<String> = (100..200)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"other-{n}","sha":"s{n}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
                )
            })
            .collect();
        let list = format!("[{}]", others.join(","));
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("fix")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.fjo-pr", "o/r#7")
        };
        let (result, _) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e:?}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("100 most recent pull requests"), "{said}");
    }

    /// Bug this prevents: `feature`, recorded by `pr checkout` for #7, now closed, while #12 was
    /// opened from the same branch: `pr view` showed #7. A recorded pull request counts only
    /// while it is open, or when no open one has the branch, as `pr list --local` reads it.
    #[test]
    fn an_open_pull_request_wins_over_a_closed_recorded_one() {
        let closed = r#"{"number":7,"title":"old","state":"closed","head":{"ref":"feature","sha":"a","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let open = r#"{"number":12,"title":"new","state":"open","head":{"ref":"feature","sha":"b","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, closed),
        );
        let list = format!("[{open},{closed}]");
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.feature.fjo-pr", "o/r#7")
        };
        let (result, out) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":12}"#);
    }

    /// A fork's pull request from `alice/r`'s `{head}`, at `{sha}`, into `o/r`'s `main`.
    fn forks_pr(head: &str, sha: &str) -> String {
        format!(
            r#"{{"number":3,"title":"t","state":"open","head":{{"ref":"{head}","label":"alice:{head}","sha":"{sha}","repo":{{"full_name":"alice/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r","default_branch":"main"}}}}}}"#
        )
    }

    /// `pr view --json number` with no argument, `git`'s current branch picking it, against a
    /// server whose pull requests are `listed`.
    fn viewed(
        listed: String,
        git: fn() -> forgejo_core::context::git::FakeGit,
    ) -> (forgejo_core::Result<()>, String) {
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &listed)
            });
        testing::run_captured(&["pr", "view", "--json", "number"], Arc::new(fake), git)
    }

    /// Bug this prevents: on the local `main`, `pr view` (and every verb with no argument)
    /// showing `alice/r:main`'s pull request, a fork's head that merely shares the name. A
    /// fork's head is the branch's only when the branch tracks it or is at its commit.
    #[test]
    fn a_forks_head_of_the_same_name_is_not_the_current_branchs() {
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_tracking_branch(
                    "main",
                    "1111111111111111111111111111111111111111",
                    "origin",
                    "main",
                )
        };
        let (result, out) = viewed(format!("[{}]", forks_pr("main", "9999")), git);
        let e = result.expect_err("no pull request is main's");
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(out.is_empty(), "{out}");
    }

    /// A fork's head is the branch's when the branch tracks that fork's branch, or is at the
    /// head commit: what `git checkout -b patch-1 alice/patch-1` makes.
    #[test]
    fn a_forks_head_the_branch_tracks_or_is_at_is_the_current_branchs() {
        let tracking = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_remote("alice", "https://forge.test/alice/r.git")
                .with_tracking_branch(
                    "patch-1",
                    "1111111111111111111111111111111111111111",
                    "alice",
                    "patch-1",
                )
        };
        let (result, out) = viewed(format!("[{}]", forks_pr("patch-1", "9999")), tracking);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);

        let at_the_head = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_local_branch("patch-1", "9999999999999999999999999999999999999999", None)
        };
        let sha = "9999999999999999999999999999999999999999";
        let (result, out) = viewed(format!("[{}]", forks_pr("patch-1", sha)), at_the_head);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);

        // Tracking a branch of that name in another repository is not tracking the fork's.
        let elsewhere = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_tracking_branch(
                    "patch-1",
                    "1111111111111111111111111111111111111111",
                    "origin",
                    "patch-1",
                )
        };
        let (result, _) = viewed(format!("[{}]", forks_pr("patch-1", "9999")), elsewhere);
        assert_eq!(result.expect_err("origin is not alice's").exit_code(), 5);
    }

    /// A fork's head typed as `owner:branch` names it outright, with no local branch at all.
    #[test]
    fn a_forks_head_typed_with_its_owner_is_found() {
        let listed = format!("[{}]", forks_pr("main", "9999"));
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &listed)
            });
        let argv = ["pr", "view", "alice:main", "--json", "number"];
        let (result, out) = testing::run_captured(&argv, Arc::new(fake), testing::checkout);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);
    }

    /// Bug this prevents: `git remote add upstream <url>` in the hint for a checkout with no
    /// remote for the repository, which a shell reads as a redirect. The repository's clone URL
    /// is filled in; with none known, a bare word stands for it.
    #[test]
    fn the_add_a_remote_hint_names_the_url() {
        let pr: forgejo_model::PullRequest = serde_json::from_str(
            r#"{"number":7,"base":{"ref":"main","repo":{"full_name":"o/r","clone_url":"https://forge.test/o/r.git"}}}"#,
        )
        .unwrap();
        assert_eq!(
            super::common::add_remote(&pr).to_string(),
            "git remote add upstream https://forge.test/o/r.git"
        );
        assert_eq!(
            super::common::add_remote(&forgejo_model::PullRequest::default()).to_string(),
            "git remote add upstream URL"
        );
    }

    /// Bug this prevents: a failed scan (a 502, say) read as "no pull request has this
    /// branch", so `pr view` answered with the closed #7 recorded on the branch. Only a scan
    /// that found nothing falls back to the record; any other failure is the answer.
    #[test]
    fn a_failed_scan_is_not_taken_for_no_pull_request() {
        let closed = r#"{"number":7,"title":"old","state":"closed","head":{"ref":"feature","sha":"a","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, closed),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls",
            Canned::json(502, r#"{"message":"bad gateway"}"#),
        ));
        let git = || {
            forgejo_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.feature.fjo-pr", "o/r#7")
        };
        let (result, out) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        let e = result.expect_err("the scan failed");
        assert_ne!(e.exit_code(), 0);
        assert!(!out.contains("\"number\":7"), "{out}");
    }

    /// Bug this prevents: `pr merge alice:main` merging bob's pull request, or the repository's
    /// own, from a branch of that name.
    #[test]
    fn a_typed_owner_picks_among_the_heads_of_one_name() {
        let of = |n: i64, repo: &str, id: i64| {
            format!(
                r#"{{"number":{n},"state":"open","head":{{"ref":"main","label":"main","sha":"{n}","repo_id":{id},"repo":{{"id":{id},"full_name":"{repo}"}}}},"base":{{"ref":"dev","repo_id":1,"repo":{{"id":1,"full_name":"o/r"}}}}}}"#
            )
        };
        let listed = format!("[{},{},{}]", of(3, "alice/r", 2), of(4, "bob/r", 3), of(5, "o/r", 1));
        let view = |head: &'static str| {
            let listed = listed.clone();
            let fake =
                testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                    assert_eq!(c.query_param("head"), Some("main"));
                    testing::paged(c, &listed)
                });
            let argv = ["pr", "view", head, "--jq", ".number"];
            testing::run_captured(&argv, Arc::new(fake), testing::checkout)
        };
        for (head, number) in
            [("Alice:main", "3"), ("bob:main", "4"), ("o:main", "5"), ("main", "5")]
        {
            let (result, out) = view(head);
            result.unwrap();
            assert_eq!(out.trim(), number, "{head}");
        }
        assert_eq!(view("carol:main").0.expect_err("nobody's").exit_code(), 5);
    }

    /// The one fork that has a branch of this name is said, since it is what was asked for more
    /// often than not; it is only not taken for the branch here.
    #[test]
    fn a_forks_head_that_was_not_taken_is_named() {
        let git = || testing::checkout().with_branch("patch-1");
        let (result, _) = viewed(format!("[{}]", forks_pr("patch-1", "9999")), git);
        let said = forgejo_core::error::render::render(
            &result.expect_err("not this branch's"),
            forgejo_core::error::render::Color::Never,
        );
        assert!(said.contains("#3 comes from a branch patch-1 of alice/r"), "{said}");
    }
}
