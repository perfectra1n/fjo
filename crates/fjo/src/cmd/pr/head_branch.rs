//! What `fjo pr close --delete-branch` does with the head branch.
//!
//! Forgejo closes every open pull request that has a deleted branch as its head *or its base*
//! (`CloseBranchPulls` in its `services/pull/pull.go`), and one that has it as its head may be in
//! the branch's repository, in the one that was forked from, or in a fork. Deleting the branch at
//! the bottom of a stack would close the rest of it, so a branch another open pull request uses is
//! kept, and so is one that cannot be told to be free: a fork may be closed to the caller. The
//! default branch is kept because Forgejo refuses to delete it, and a branch with commits the pull
//! request was not closed with because they would be lost.
//!
//! All of it is read before the pull request is touched, so a read that fails changes nothing. The
//! branch is read once more right before it is deleted.

use forgejo_client::Api;
use forgejo_client::query::{ListForksQuery, RepoListPullRequestsQuery};
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, Result};
use forgejo_model::{PrBranchInfo, PullRequest};
use futures::{StreamExt, TryStreamExt};

use super::common;
use crate::args::StateFilter;
use crate::cmd::support;
use crate::cmd::support::branch::{self, Deleted};
use crate::cmd::support::steps::{self, Steps};
use crate::output::Term;

/// What to do with the head branch once its pull request is closed.
#[derive(Debug, PartialEq, Eq)]
pub enum HeadBranch {
    /// It goes, while it is still `at` this commit.
    Delete { branch: String, at: String },
    /// There is none this command could delete, which is why.
    None(&'static str),
    /// It stays, though `--delete-branch` was given, and why.
    Kept(String),
}

/// How many forks are asked for pull requests, and how many at a time.
const FORKS: usize = 50;
const FORKS_AT_ONCE: usize = 8;

/// When the pull request was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// Not yet: this command does it, so the branch is where the pull request leaves it.
    Now,
    Before,
}

impl HeadBranch {
    pub async fn of(api: &Api, slug: &RepoSlug, pr: &PullRequest, closed: Closed) -> Result<Self> {
        if common::is_agit(pr) {
            return Ok(Self::None("no head branch to delete: this pull request arrived over AGit"));
        }
        let Some(head) = pr.head.as_ref() else {
            return Ok(Self::None("no head branch to delete"));
        };
        if !common::head_in_repo(slug, pr) {
            return Ok(Self::None(
                "the head branch is in another repository, so it was left alone",
            ));
        }
        let branch = &head.r#ref;
        // Forgejo names the pull request's own ref once the branch is gone.
        if *branch == own_ref(pr) {
            return Ok(Self::None("the head branch was already gone"));
        }
        let of = head.repo.as_ref();
        if of.is_some_and(|repo| repo.default_branch == *branch) {
            return Ok(Self::Kept(format!(
                "branch {branch} was kept: it is the default branch of {slug}"
            )));
        }
        // `head.sha` follows the branch while there is one. The pull request's own ref stays where
        // the pull request was closed.
        if closed == Closed::Before
            && commit_of_own_ref(api, slug, pr).await?.as_ref() != Some(&head.sha)
        {
            return Ok(Self::Kept(format!(
                "branch {branch} was kept: it is not at the commit #{} was closed with",
                pr.number
            )));
        }
        let mut users = open_with(api, slug, pr, branch).await?;
        let mut elsewhere: Vec<RepoSlug> = Vec::new();
        if let Some(repo) = of.filter(|repo| repo.fork) {
            let parent = repo.parent.as_ref().and_then(|p| p.full_name.parse::<RepoSlug>().ok());
            let Some(parent) = parent else {
                return Ok(Self::Kept(format!(
                    "branch {branch} was kept: {slug} is a fork, and Forgejo did not say of what, \
                     so an open pull request there may come from it"
                )));
            };
            elsewhere.push(parent);
        }
        if let Some(count) = of.and_then(|repo| usize::try_from(repo.forks_count).ok()) {
            match forks(api, slug, count).await? {
                Ok(forks) => elsewhere.extend(forks),
                Err(why) => {
                    return Ok(Self::Kept(format!(
                        "branch {branch} was kept: {why}, and an open pull request in one may come \
                         from it"
                    )));
                }
            }
        }
        let asked = futures::stream::iter(&elsewhere)
            .map(|there| async move { (there, open_from(api, there, slug, branch).await) })
            .buffered(FORKS_AT_ONCE);
        for (there, open) in asked.collect::<Vec<_>>().await {
            match open {
                Ok(open) => users.extend(open),
                Err(e) if e.stops_a_batch() => return Err(e),
                Err(_) => {
                    return Ok(Self::Kept(format!(
                        "branch {branch} was kept: the pull requests of {there} cannot be read, \
                         and an open one may come from it"
                    )));
                }
            }
        }
        if users.is_empty() {
            return Ok(Self::Delete { branch: branch.clone(), at: head.sha.clone() });
        }
        Ok(Self::Kept(format!(
            "branch {branch} was kept: deleting it would close {} as well",
            users.join(", ")
        )))
    }

    /// Do it, after closing, which `steps` says was done.
    pub async fn carry_out(
        self,
        term: &Term,
        api: &Api,
        slug: &RepoSlug,
        steps: &Steps,
    ) -> Result<()> {
        let (branch, at) = match self {
            Self::Delete { branch, at } => (branch, at),
            Self::None(why) => {
                support::note(term, why);
                return Ok(());
            }
            Self::Kept(why) => {
                support::warn(&why);
                return Ok(());
            }
        };
        let gone = format!("branch {branch} was already gone");
        let failed = |e: Error, retry: bool| {
            let retry = retry.then(|| steps::delete("branch delete", slug, &branch));
            steps.failed(format!("delete branch {branch}"), e, retry)
        };
        // As late as can be: somebody may have pushed to it since it was looked at.
        let now = match api.repo().get_branch(&slug.owner, &slug.name, &branch).await {
            Ok(now) => now,
            Err(e) if e.answered_not_found() => {
                support::note(term, &gone);
                return Ok(());
            }
            Err(e) => return Err(failed(e, true)),
        };
        if now.commit.is_some_and(|c| c.id != at) {
            support::warn(&format!("branch {branch} was kept: somebody has just pushed to it"));
            return Ok(());
        }
        if now.protected {
            support::warn(&format!("branch {branch} was kept: it is protected"));
            return Ok(());
        }
        let said = match branch::delete_branch(api, slug, &branch).await {
            Ok(Deleted::Now) => format!("deleted branch {branch}"),
            // By whoever owns it or with an earlier close: as asked.
            Ok(Deleted::Before) => gone,
            Err(e) => {
                // A rule of Forgejo's refused it, and `branch delete` would meet the same one.
                let refused = e.ctx.status == Some(403);
                return Err(failed(e, !refused));
            }
        };
        support::note(term, &said);
        Ok(())
    }
}

/// The forks of `slug`, which says it has `count`, or why they cannot all be asked. A fork the
/// caller may not see is in the count and not in the list.
async fn forks(
    api: &Api,
    slug: &RepoSlug,
    count: usize,
) -> Result<std::result::Result<Vec<RepoSlug>, String>> {
    if count == 0 {
        return Ok(Ok(Vec::new()));
    }
    if count > FORKS {
        return Ok(Err(format!("{slug} has {count} forks, too many to ask each")));
    }
    let query = ListForksQuery::default();
    let listed = api.repo().list_forks(&slug.owner, &slug.name, &query).try_collect().await;
    let listed: Vec<forgejo_model::Repository> = match listed {
        Ok(listed) => listed,
        Err(e) if e.stops_a_batch() => return Err(e),
        Err(_) => return Ok(Err(format!("the forks of {slug} cannot be read"))),
    };
    let named: Vec<RepoSlug> = listed.iter().filter_map(|r| r.full_name.parse().ok()).collect();
    if named.len() < count {
        let seen = named.len();
        return Ok(Err(format!("{slug} has {count} forks and you can see {seen} of them")));
    }
    Ok(Ok(named))
}

fn own_ref(pr: &PullRequest) -> String {
    format!("refs/pull/{}/head", pr.number)
}

/// The commit `refs/pull/N/head` is at, or `None` when there is no such ref.
pub async fn commit_of_own_ref(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
) -> Result<Option<String>> {
    let name = own_ref(pr);
    let within = name.trim_start_matches("refs/");
    let refs = match api.repo().list_git_refs(&slug.owner, &slug.name, within).await {
        Ok(refs) => refs,
        // Its answer when no ref matches.
        Err(e) if e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(refs.into_iter().find(|r| r.r#ref == name).and_then(|r| r.object).map(|o| o.sha))
}

/// The open pull requests of `slug`, other than `pr`, that come from or go into `branch`.
async fn open_with(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &str,
) -> Result<Vec<String>> {
    let (from, into) =
        futures::try_join!(open_from(api, slug, slug, branch), open_into(api, slug, branch))?;
    let into = into.into_iter().map(|n| format!("{slug}#{n}"));
    let this = format!("{slug}#{}", pr.number);
    let mut users: Vec<String> = Vec::new();
    for other in from.into_iter().chain(into) {
        if other != this && !users.contains(&other) {
            users.push(other);
        }
    }
    Ok(users)
}

/// The open pull requests of `slug` that go into `branch`.
pub async fn open_into(api: &Api, slug: &RepoSlug, branch: &str) -> Result<Vec<i64>> {
    let query = RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_base(branch);
    listed(api, slug, &query, |pr| pr.base.as_ref().is_some_and(|b| b.r#ref == branch)).await
}

/// The open pull requests of `target` that come from `branch` of `source`, as `owner/name#N`.
pub async fn open_from(
    api: &Api,
    target: &RepoSlug,
    source: &RepoSlug,
    branch: &str,
) -> Result<Vec<String>> {
    let query = RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_head(branch);
    let here = |head: &PrBranchInfo| {
        let repo = head.repo.as_ref();
        head.r#ref == branch && repo.is_some_and(|r| source.is_full_name(&r.full_name))
    };
    // One over AGit names its topic there, and no branch.
    let numbers = listed(api, target, &query, |other| {
        !common::is_agit(other) && other.head.as_ref().is_some_and(here)
    });
    Ok(numbers.await?.into_iter().map(|n| format!("{target}#{n}")).collect())
}

/// The number of each pull request of `query` that `is` one looked for: a server that does not
/// know a filter answers with all of them.
async fn listed(
    api: &Api,
    slug: &RepoSlug,
    query: &RepoListPullRequestsQuery,
    is: impl Fn(&PullRequest) -> bool,
) -> Result<Vec<i64>> {
    let found: Vec<PullRequest> =
        api.repo().list_pull_requests(&slug.owner, &slug.name, query).try_collect().await?;
    Ok(found.iter().filter(|pr| is(pr)).map(|pr| pr.number.get()).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use crate::cmd::support::testing as t;

    fn side(repo: &Value, branch: &str) -> Value {
        json!({"ref": branch, "sha": "aaa", "repo": repo})
    }

    fn repo(name: &str) -> Value {
        json!({"full_name": name, "fork": false})
    }

    fn pull(n: u32, state: &str, head: Value, base: Value) -> Value {
        json!({"id": n, "number": n, "title": "T", "state": state, "head": head, "base": base})
    }

    /// Pull request 5 of `o/r`, the open ones a list answers whatever it is asked for, and those
    /// of the repository `o/r` was forked from.
    struct Server {
        pr: Value,
        open: Vec<Value>,
        parent: Canned,
        own_ref: Canned,
        /// What a list of its forks answers, and what the branch does, once closed.
        forks: Canned,
        branch: Canned,
        delete: Canned,
    }

    impl Default for Server {
        fn default() -> Self {
            let own = json!([{"ref": "refs/pull/5/head", "object": {"sha": "aaa"}}]);
            Self {
                pr: pull(5, "open", side(&repo("o/r"), "fix"), side(&repo("o/r"), "main")),
                open: Vec::new(),
                parent: Canned::json(200, "[]"),
                own_ref: Canned::json(200, own.to_string()),
                forks: t::one_page("[]"),
                branch: Canned::json(200, r#"{"name":"fix","commit":{"id":"aaa"}}"#),
                delete: t::empty(),
            }
        }
    }

    impl Server {
        fn start(self) -> Arc<FakeTransport> {
            let at = "/api/v1/repos/o/r";
            let mut open = self.open;
            if self.pr["state"] == "open" {
                open.push(self.pr.clone());
            }
            let open = Value::from(open).to_string();
            let pr = Canned::json(200, self.pr.to_string());
            let fake = t::on(t::transport(), "GET", &format!("{at}/pulls/5"), pr.clone());
            let fake = t::on(fake, "PATCH", &format!("{at}/pulls/5"), pr);
            let fake = t::on(fake, "GET", &format!("{at}/pulls"), t::one_page(&open));
            let link = "<https://forge.test/x?page=1>; rel=\"first\"";
            let parent = self.parent.with_header("link", link);
            let fake = t::on(fake, "GET", "/api/v1/repos/up/r/pulls", parent);
            let own = format!("{at}/git/refs/pull/5/head");
            let fake = t::on(fake, "GET", &own, self.own_ref);
            let comments = format!("{at}/issues/5/comments");
            let fake = t::on(fake, "POST", &comments, Canned::json(201, r#"{"id":1}"#));
            let fake = t::on(fake, "GET", &format!("{at}/forks"), self.forks);
            let fake = t::on(fake, "GET", &format!("{at}/branches/fix"), self.branch);
            Arc::new(t::on(fake, "DELETE", &format!("{at}/branches/fix"), self.delete))
        }

        /// The writes of `pr close 5 -d`, and what it said on stderr.
        fn close(self) -> (Vec<String>, String) {
            let fake = self.start();
            let argv = ["pr", "close", "5", "-d", "-c", "bye", "-R", "o/r"];
            let (result, said) = t::run_said(&argv, fake.clone(), t::checkout);
            result.unwrap_or_else(|e| panic!("{e:?}"));
            let mut sent = t::requests(&fake);
            sent.retain(|r| !r.starts_with("GET"));
            (sent, said)
        }
    }

    const COMMENT: &str = "POST /api/v1/repos/o/r/issues/5/comments";
    const CLOSE: &str = "PATCH /api/v1/repos/o/r/pulls/5";
    const DELETE: &str = "DELETE /api/v1/repos/o/r/branches/fix";

    #[test]
    fn a_branch_nothing_else_uses_is_deleted() {
        assert_eq!(Server::default().close().0, [COMMENT, CLOSE, DELETE]);
    }

    /// Bug this prevents: `pr close -d` on the bottom of a stack closing the pull requests above
    /// it, since Forgejo closes every open one that has a deleted branch as its head or its base.
    #[test]
    fn a_branch_another_open_pull_request_uses_is_kept() {
        let (here, main) = (repo("o/r"), side(&repo("o/r"), "main"));
        for (other, used) in [
            (pull(6, "open", side(&here, "top"), side(&here, "fix")), true),
            (pull(7, "open", side(&here, "fix"), side(&here, "v1")), true),
            // The same name in a fork, and in an AGit topic, is another branch.
            (pull(8, "open", side(&repo("z/r"), "fix"), main.clone()), false),
            (
                {
                    let mut agit = pull(9, "open", side(&here, "fix"), main.clone());
                    agit["flow"] = json!(1);
                    agit
                },
                false,
            ),
        ] {
            let n = format!("o/r#{}", other["number"]);
            let (sent, said) = Server { open: vec![other], ..Server::default() }.close();
            assert_eq!(sent.contains(&DELETE.to_owned()), !used, "{n}: {sent:?}");
            assert_eq!(said.contains(&format!("would close {n}")), used, "{n}: {said}");
            assert!(sent.contains(&CLOSE.to_owned()), "{n}");
        }
    }

    /// The same in the repository a fork was made from, where the branch of a fork is seen last.
    #[test]
    fn a_branch_of_a_fork_that_a_pull_request_into_its_parent_comes_from_is_kept() {
        let fork = json!({"full_name": "o/r", "fork": true, "parent": {"full_name": "up/r"}});
        let unnamed = json!({"full_name": "o/r", "fork": true});
        let into = |repo: &Value| pull(5, "open", side(repo, "fix"), side(repo, "main"));
        let there = pull(3, "open", side(&fork, "fix"), side(&repo("up/r"), "main"));
        for (pr, parent, says) in [
            (into(&fork), Canned::json(200, json!([there]).to_string()), "would close up/r#3"),
            (into(&fork), Canned::json(403, "{}"), "the pull requests of up/r"),
            (into(&unnamed), Canned::json(200, "[]"), "did not say of what"),
        ] {
            let (sent, said) = Server { pr, parent, ..Server::default() }.close();
            assert_eq!(sent, [COMMENT, CLOSE], "{says}");
            assert!(said.contains(says), "{said}");
        }
        let (sent, _) = Server { pr: into(&fork), ..Server::default() }.close();
        assert_eq!(sent, [COMMENT, CLOSE, DELETE]);
    }

    /// Bug this prevents: a pull request in a fork closed by deleting the branch it comes from: only
    /// this repository and the one it was forked from were asked. (`up/r` is a fork here.)
    #[test]
    fn a_branch_a_pull_request_into_a_fork_comes_from_is_kept() {
        let with = |forks: usize| {
            let head = json!({"full_name": "o/r", "fork": false, "forks_count": forks});
            pull(5, "open", side(&head, "fix"), side(&head, "main"))
        };
        let there = pull(3, "open", side(&repo("o/r"), "fix"), side(&repo("up/r"), "main"));
        let there = || Canned::json(200, json!([there]).to_string());
        let none = || Canned::json(200, "[]");
        let one = || t::one_page(r#"[{"full_name":"up/r"}]"#);
        for (count, forks, pulls, says) in [
            (1, one(), there(), "would close up/r#3"),
            (1, one(), Canned::json(403, "{}"), "the pull requests of up/r cannot be read"),
            (2, one(), none(), "has 2 forks and you can see 1 of them"),
            (1, Canned::json(500, "{}"), none(), "the forks of o/r cannot be read"),
            (51, one(), none(), "51 forks, too many"),
        ] {
            let server = Server { pr: with(count), forks, parent: pulls, ..Server::default() };
            let (sent, said) = server.close();
            assert_eq!(sent, [COMMENT, CLOSE], "{says}");
            assert!(said.contains(says), "{said}");
        }
        let server = Server { pr: with(1), forks: one(), parent: none(), ..Server::default() };
        assert_eq!(server.close().0, [COMMENT, CLOSE, DELETE]);
    }

    /// Bug this prevents: work pushed while the pull request was being closed deleted with the
    /// branch, and a branch Forgejo will not delete tried all the same, with a `branch delete` it
    /// refuses as well named as the way out.
    #[test]
    fn a_branch_that_moved_or_that_forgejo_keeps_is_kept() {
        let at = |id: &str, protected: bool| {
            let branch = json!({"name": "fix", "protected": protected, "commit": {"id": id}});
            Canned::json(200, branch.to_string())
        };
        for (branch, says) in [
            (at("bbb", false), "just pushed to it"),
            (at("aaa", true), "is protected"),
            (Canned::json(404, "{}"), ""),
        ] {
            let (sent, said) = Server { branch, ..Server::default() }.close();
            assert_eq!(sent, [COMMENT, CLOSE], "{says}");
            assert!(said.contains(says), "{said}");
        }
        let head = json!({"full_name": "o/r", "default_branch": "fix"});
        let pr = pull(5, "open", side(&head, "fix"), side(&head, "main"));
        let (sent, said) = Server { pr, ..Server::default() }.close();
        assert_eq!(sent, [COMMENT, CLOSE]);
        assert!(said.contains("it is the default branch of o/r"), "{said}");

        for (status, offers) in [(403, 0), (500, 1)] {
            let delete = Canned::json(status, r#"{"message":"no"}"#);
            let fake = Server { delete, ..Server::default() }.start();
            let argv = ["pr", "close", "5", "-d", "-R", "o/r"];
            let e = t::run_argv(&argv, fake, t::checkout).unwrap_err();
            let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
            assert_eq!(retry.len(), offers, "{status}: {retry:?}");
        }
    }

    /// Bug this prevents: the branch of the same name in this repository deleted for a pull request
    /// that comes from a fork, or from no branch at all.
    #[test]
    fn a_pull_request_without_a_branch_here_deletes_none() {
        let main = || side(&repo("o/r"), "main");
        let mut agit = pull(5, "open", side(&repo("o/r"), "fix"), main());
        agit["flow"] = json!(1);
        for pr in [pull(5, "open", side(&repo("z/r"), "fix"), main()), agit] {
            assert_eq!(Server { pr, ..Server::default() }.close().0, [COMMENT, CLOSE]);
        }
    }

    /// Bug this prevents: `pr close -d` on a pull request closed weeks ago deleting a branch that
    /// has new work on it. `head.sha` follows the branch, so it cannot tell; the pull request's
    /// own ref can. The comment, which would explain a close, is not posted.
    #[test]
    fn a_branch_that_moved_on_after_an_earlier_close_is_kept() {
        let closed = || pull(5, "closed", side(&repo("o/r"), "fix"), side(&repo("o/r"), "main"));
        let (sent, said) = Server { pr: closed(), ..Server::default() }.close();
        assert_eq!(sent, [DELETE], "{said}");
        assert!(said.contains("so the comment was not added"), "{said}");

        let moved = json!([{"ref": "refs/pull/5/head", "object": {"sha": "old"}}]).to_string();
        for own_ref in [Canned::json(200, moved), Canned::json(404, "{}")] {
            let (sent, said) = Server { pr: closed(), own_ref, ..Server::default() }.close();
            assert!(sent.is_empty(), "{sent:?}");
            assert!(said.contains("branch fix was kept"), "{said}");
        }

        let mut gone = closed();
        gone["head"]["ref"] = json!("refs/pull/5/head");
        assert!(Server { pr: gone, ..Server::default() }.close().0.is_empty());
    }

    /// What decides about the branch is read before the comment and the close.
    #[test]
    fn a_read_that_fails_changes_nothing() {
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/5", {
            Canned::json(200, Server::default().pr.to_string())
        });
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/pulls", Canned::new(500)));
        let argv = ["pr", "close", "5", "-d", "-c", "bye", "-R", "o/r"];
        t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")));

        // The parent of a fork is refused to some, but a refused token is no answer.
        let fork = json!({"full_name": "o/r", "fork": true, "parent": {"full_name": "up/r"}});
        let pr = pull(5, "open", side(&fork, "fix"), side(&fork, "main"));
        let fake = Server { pr, parent: Canned::json(401, "{}"), ..Server::default() }.start();
        t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")));
    }

    #[test]
    fn several_pull_requests_are_all_found_before_any_is_closed() {
        let fake = Server::default().start();
        let argv = ["pr", "close", "5", "99", "-R", "o/r"];
        t::run_argv(&argv, fake.clone(), t::checkout).unwrap_err();
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")));
    }
}
