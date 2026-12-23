//! `fjo pr clean` — delete the branches of a pull request that is merged or closed: the one in
//! this clone and the head branch on the server.
//!
//! What `pr merge -d` does best effort is the whole job here, so a branch that cannot go is an
//! error, and nothing is deleted then: what keeps the head branch on the server is read before the
//! local one is touched, and the server's goes last.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::git::GitCtx;
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::PullRequest;

use super::cleanup::{self, Match, Pruned};
use super::common::{self, Found};
use super::head_branch::{self, Closed, HeadBranch};
use super::record;
use crate::args::{PrSelector, PrState, YesArg};
use crate::cmd::support::interact::{Action, confirm};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::tree_moves::{self, Blocked, Forwarded};
use crate::cmd::support::{self, usage};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete the branches of a merged or closed pull request.

The branch in this clone goes first. It is the one `fjo pr checkout` made, the one
named like the head, or one at the head commit under another name. If you are on
it, the base branch is checked out and brought up to date. Then the head branch on
the server goes, unless it is in a fork, protected, or the default branch.

Nothing is deleted, and the command fails, when the local branch has commits that
the pull request does not, when the branch on the server has moved since, or when
another open pull request uses it. A pull request that was closed without a merge
is confirmed first; its commits stay at refs/pull/N/head on the server.

  fjo pr clean
  fjo pr clean 42
  fjo pr clean 42 --ignore-sha")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Look for the local branch by its name only, not by the head commit
    #[arg(long)]
    pub ignore_sha: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    forgejo_core::context::require_git_repo(rt.git())?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten();
    let by = if args.ignore_sha { Match::Name } else { Match::HeadCommit };
    let here = Here { git: rt.git(), api: &api, term: rt.term(), remote: remote.as_deref() };
    here.clean(found, by, args.yes).await
}

/// The head branch on the server.
enum OnServer {
    Goes(String),
    /// It is not for this command to delete, now or later, which is why. The local branch can go.
    Stays(String),
}

impl OnServer {
    /// An error when it stays for a reason that may pass.
    async fn of(api: &Api, slug: &RepoSlug, pr: &PullRequest) -> Result<Self> {
        let branch = common::head_branch(pr);
        let own = common::head_in_repo(slug, pr)
            && !common::is_agit(pr)
            && !common::head_is_deleted(pr)
            && !branch.is_empty();
        if own {
            if record::protected_name(branch, pr) {
                return Ok(Self::Stays(format!(
                    "branch {branch} was kept on the server: it is the base or default branch"
                )));
            }
            match api.repo().get_branch(&slug.owner, &slug.name, branch).await {
                Ok(there) if there.protected => {
                    return Ok(Self::Stays(format!(
                        "branch {branch} was kept on the server: a protection rule covers it"
                    )));
                }
                Err(e) if !e.answered_not_found() => return Err(e),
                _ => {}
            }
        }
        match HeadBranch::of(api, slug, pr, Closed::Before).await? {
            HeadBranch::Delete { branch, .. } => Ok(Self::Goes(branch)),
            HeadBranch::None(why) => Ok(Self::Stays(why)),
            HeadBranch::Kept(why) => Err(usage(format!("nothing was deleted: {why}"))),
        }
    }
}

/// Where `pr clean` works.
struct Here<'a> {
    git: &'a dyn GitCtx,
    api: &'a Api,
    term: &'a Term,
    /// The remote of the pull request's repository.
    remote: Option<&'a str>,
}

impl Here<'_> {
    async fn clean(&self, mut found: Found, by: Match, yes: YesArg) -> Result<()> {
        let n = found.pr.number;
        if PrState::from(&found.pr).is_open() {
            return Err(usage(format!("#{n} is still open; merge or close it first")));
        }
        let server = OnServer::of(self.api, &found.slug, &found.pr).await?;
        // What the pull request was merged or closed with. `head.sha` follows the branch, so
        // commits pushed there since would pass for the pull request's.
        let at = head_branch::commit_of_own_ref(self.api, &found.slug, &found.pr).await?;
        if let (Some(head), Some(at)) = (found.pr.head.as_mut(), &at) {
            head.sha.clone_from(at);
        }
        let local = self.local(&found, by).await?;
        if local.is_some() && at.is_none() {
            return Err(usage(format!(
                "nothing was deleted: Forgejo no longer has the head commit of #{n} to compare \
                 the local branch with"
            )));
        }
        if !found.pr.merged && (local.is_some() || matches!(server, OnServer::Goes(_))) {
            let what = format!(
                "delete the branches of #{n} ({}), which was closed without a merge",
                found.pr.title
            );
            confirm(yes, Action::Fragment(&what))?;
            // Somebody may have taken a while to answer.
            self.still_over(&found).await?;
        }

        let mut steps = Steps::default();
        // As it was looked for above: `by` alone would find a branch that is to stay.
        if let Some(by) = local {
            self.prune(&found, by, &mut steps)?;
        }
        match server {
            OnServer::Stays(why) => {
                support::note(self.term, &why);
                Ok(())
            }
            OnServer::Goes(branch) => self.delete_on_server(&found, &branch, &steps).await,
        }
    }

    /// The pull request as it is now, unless it was opened again: its branches are needed then.
    /// The command line was right when it was typed, so that is no usage error.
    async fn still_over(&self, found: &Found) -> Result<PullRequest> {
        let (slug, n) = (&found.slug, found.pr.number);
        let now = self.api.repo().get_pull_request(&slug.owner, &slug.name, found.index()).await?;
        if PrState::from(&now).is_open() {
            let why = format!("#{n} has just been opened again, so its head branch was left alone");
            return Err(changed(format!("pull request #{n}"), "open again", why));
        }
        Ok(now)
    }

    /// How the local branch to delete is found, if there is one. One found by commit alone is
    /// left when it is another pull request's, or somebody works on it as another branch.
    async fn local(&self, found: &Found, by: Match) -> Result<Option<Match>> {
        let (slug, pr) = (&found.slug, &found.pr);
        let n = pr.number;
        let named = cleanup::find_local(self.git, found, Match::Name);
        let Some(branch) = named.clone().or_else(|| cleanup::find_local(self.git, found, by))
        else {
            support::note(self.term, &format!("no local branch belongs to #{n}"));
            return Ok(None);
        };
        // A fork's branch is not deleted, but its copy here may be another pull request's too.
        let fork = (!common::head_in_repo(slug, pr) && !common::is_agit(pr))
            .then(|| pr.head.as_ref()?.repo.as_ref())
            .flatten()
            .and_then(|of| Some((of.full_name.parse::<RepoSlug>().ok()?, of)));
        if let Some((fork, of)) = fork {
            let head = common::head_branch(pr);
            let others = head_branch::open_from(self.api, slug, (&fork, Some(of)), head).await?;
            if !others.is_empty() {
                return Err(usage(format!(
                    "nothing was deleted: {} comes from branch {head} of {fork} too, so local \
                     branch {branch} is still in use",
                    others.join(", ")
                )));
            }
        }
        if named.is_some() {
            return Ok(Some(Match::Name));
        }
        let kept = |why: String| {
            support::warn(&format!(
                "local branch {branch} was kept: it is at the head commit of #{n}, but {why}"
            ));
            Ok(None)
        };
        let recorded = record::recorded_checkouts(self.git);
        if let Some((_, repo, other)) = recorded.iter().find(|(name, ..)| *name == branch) {
            return kept(format!("it was checked out for {repo}#{other}"));
        }
        let tracked = self.git.local_branches()?.into_iter().find(|b| b.name == branch);
        if let Some(upstream) = tracked.and_then(|b| b.upstream)
            && upstream != common::head_branch(pr)
        {
            return kept(format!("it follows {upstream}, which is not the head"));
        }
        let others = head_branch::open_from(self.api, slug, (slug, None), &branch).await?;
        if !others.is_empty() {
            return kept(format!("{} comes from a branch of that name", others.join(", ")));
        }
        Ok(Some(by))
    }

    fn prune(&self, found: &Found, by: Match, steps: &mut Steps) -> Result<()> {
        match cleanup::prune(self.git, found, self.remote, by)? {
            Pruned::Kept { branch, why } => {
                Err(usage(format!("nothing was deleted: local branch {branch} was kept: {why}")))
            }
            Pruned::None => Ok(()),
            Pruned::Deleted { branch, switched_to } => {
                support::note(self.term, &format!("deleted local branch {branch}"));
                steps.done(format!("local branch {branch} was deleted"));
                if let Some(base) = switched_to {
                    self.bring_up(&base);
                }
                Ok(())
            }
        }
    }

    /// Bring `base`, now checked out, to what the server has. What stops it is said and is no
    /// failure: the branches are what this command is for.
    fn bring_up(&self, base: &str) {
        let behind = |why: String| {
            support::warn(&format!("switched to {base}, which is not up to date: {why}"));
        };
        let Some(remote) = self.remote else {
            support::note(self.term, &format!("switched to {base}"));
            return;
        };
        let moved = tree_moves::fetch_remote_tip(self.git, remote, base, true).and_then(|tip| {
            tip.map(|tip| tree_moves::fast_forward_to(self.git, base, &tip)).transpose()
        });
        match moved {
            Ok(Some(Forwarded::Done)) => support::note(
                self.term,
                &format!("switched to {base} and brought it up to date with {remote}"),
            ),
            Ok(Some(Forwarded::Uncommitted)) => {
                behind("uncommitted changes are in the way".to_owned());
            }
            Ok(Some(Forwarded::Diverged)) => {
                behind(format!("it has commits that {remote} does not"));
            }
            Ok(None) => behind(format!("{remote} has no branch {base}")),
            Err(e) => match Blocked::of(&e) {
                Some(blocked) => behind(format!("that would {}", blocked.said())),
                None => behind(e.to_string()),
            },
        }
    }

    /// Delete the head branch, looked at once more: fetching took time, and a push to it since
    /// would be lost.
    async fn delete_on_server(&self, found: &Found, branch: &str, steps: &Steps) -> Result<()> {
        let slug = &found.slug;
        let step = || format!("delete branch {branch} on the server");
        let now = match self.still_over(found).await {
            Ok(pr) => HeadBranch::of(self.api, slug, &pr, Closed::Before).await,
            Err(e) => Err(e),
        };
        match now.map_err(|e| steps.failed(step(), e, []))? {
            HeadBranch::Kept(why) => {
                let kept = changed(format!("branch {branch}"), "still needed", why);
                Err(steps.failed(step(), kept, []))
            }
            head => {
                let again = support::command("pr clean").operand(&found.pr.number.to_string());
                head.carry_out(self.term, self.api, (slug, again.with_repo(slug)), steps).await
            }
        }
    }
}

/// What somebody did on the server while the command ran, and what was left alone for it.
fn changed(what: String, state: &str, why: String) -> Error {
    Error::new(ErrorKind::StateConflict {
        resource: Some(what),
        state: Some(state.to_owned()),
        server_message: why,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use forgejo_core::context::git::{FakeGit, GitOutput};
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use super::*;
    use crate::cmd::support::testing;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const PUSHED: &str = "2222222222222222222222222222222222222222";
    const BASE: &str = "3333333333333333333333333333333333333333";
    const PULL: &str = "/api/v1/repos/o/r/pulls/7";
    const BRANCH: &str = "/api/v1/repos/o/r/branches/topic";

    /// Pull request `n` of `o/r`, from `head` of `repo` into `main`.
    fn pull(n: i64, repo: &str, head: &str, state: &str, merged: bool) -> Value {
        let of = |name: &str| json!({"full_name": name, "default_branch": "main"});
        json!({
            "number": n, "title": "Fix it", "state": state, "merged": merged,
            "head": {"ref": head, "label": head, "sha": HEAD, "repo": of(repo)},
            "base": {"ref": "main", "label": "main", "repo": of("o/r")},
        })
    }

    fn merged() -> Value {
        pull(7, "o/r", "topic", "closed", true)
    }

    /// `pr`, with its own ref at `HEAD`, `topic` on the server as `branch` says, and `open` the
    /// pull requests that are open.
    fn forge(pr: &Value, branch: &str, open: &[Value]) -> Arc<FakeTransport> {
        forge_where(pr.clone(), pr.clone(), branch, open)
    }

    /// [`forge`], where the pull request reads as `first` once and as `then` from there on.
    fn forge_where(first: Value, then: Value, branch: &str, open: &[Value]) -> Arc<FakeTransport> {
        forge_after(testing::transport(), first, then, branch, open)
    }

    /// [`forge_where`], after the routes of `fake`.
    fn forge_after(
        fake: FakeTransport,
        first: Value,
        then: Value,
        branch: &str,
        open: &[Value],
    ) -> Arc<FakeTransport> {
        let read = AtomicUsize::new(0);
        let fake = testing::on_fn(fake, "GET", PULL, move |_| {
            let pr = if read.fetch_add(1, Ordering::SeqCst) == 0 { &first } else { &then };
            Canned::json(200, pr.to_string())
        });
        let own = json!([{"ref": "refs/pull/7/head", "object": {"sha": HEAD}}]);
        let refs = "/api/v1/repos/o/r/git/refs/pull/7/head";
        let fake = testing::on(fake, "GET", refs, Canned::json(200, own.to_string()));
        let fake = testing::on(fake, "GET", BRANCH, Canned::json(200, branch));
        let fake = testing::on(fake, "DELETE", BRANCH, Canned::new(204));
        let open = Value::from(open.to_vec()).to_string();
        Arc::new(testing::on(fake, "GET", "/api/v1/repos/o/r/pulls", testing::one_page(&open)))
    }

    fn plain(pr: &Value) -> Arc<FakeTransport> {
        forge(pr, r#"{"name":"topic"}"#, &[])
    }

    /// A clone on `main`, with all of `topic` in the head.
    fn clone() -> FakeGit {
        FakeGit::repo()
            .with_branch("main")
            .with_rev(&format!("{HEAD}^{{commit}}"))
            .with_rev("refs/heads/topic")
            .with_ancestor("refs/heads/topic", HEAD)
    }

    async fn clean(git: &FakeGit, fake: &Arc<FakeTransport>, by: Match) -> Result<()> {
        clean_said(git, fake, by, YesArg::default()).await
    }

    async fn clean_said(
        git: &FakeGit,
        fake: &Arc<FakeTransport>,
        by: Match,
        yes: YesArg,
    ) -> Result<()> {
        let (api, term) = (testing::api(Arc::clone(fake)), testing::term());
        let slug = RepoSlug::new("o", "r");
        let pr = api.repo().get_pull_request("o", "r", 7).await.expect("the pull request");
        let here = Here { git, api: &api, term: &term, remote: Some("origin") };
        here.clean(Found { slug, pr }, by, yes).await
    }

    fn deleted_on_server(fake: &FakeTransport) -> bool {
        testing::requests(fake).iter().any(|r| r.starts_with("DELETE"))
    }

    fn deleted_here(git: &FakeGit) -> Option<String> {
        git.action_starting_with(&["branch", "-D"]).map(|a| a.line())
    }

    /// It failed saying `why`, and nothing was deleted, switched or fetched.
    fn untouched(result: Result<()>, why: &str, git: &FakeGit, fake: &FakeTransport) {
        let said = result.expect_err(why).to_string();
        assert!(said.contains(why), "{said}");
        assert!(!deleted_on_server(fake), "{:?}", testing::requests(fake));
        for write in ["branch", "checkout", "fetch", "merge"] {
            assert!(git.action_starting_with(&[write]).is_none(), "{:?}", git.command_lines());
        }
    }

    #[tokio::test]
    async fn the_local_branch_goes_and_then_the_one_on_the_server() {
        let (git, fake) = (clone(), plain(&merged()));
        clean(&git, &fake, Match::HeadCommit).await.unwrap();
        assert_eq!(deleted_here(&git).as_deref(), Some("branch -D topic"));
        assert!(deleted_on_server(&fake));
    }

    /// Bug this prevents: a branch deleted on the server while the only copy of what else was on
    /// it was refused deletion here; or work thrown away that no pull request has.
    #[tokio::test]
    async fn unpushed_work_keeps_both_branches() {
        let git = FakeGit::repo()
            .with_branch("main")
            .with_rev(&format!("{HEAD}^{{commit}}"))
            .with_rev("refs/heads/topic");
        let fake = plain(&merged());
        let result = clean(&git, &fake, Match::HeadCommit).await;
        untouched(result, "has commits that #7 does not", &git, &fake);

        let (git, fake) = (clone().with_worktree_branch("topic"), plain(&merged()));
        let result = clean(&git, &fake, Match::HeadCommit).await;
        untouched(result, "it is checked out in", &git, &fake);
    }

    /// Bug this prevents: commits pushed to the branch after the merge lost with it, whose id
    /// Forgejo gives as the head commit while the branch is there.
    #[tokio::test]
    async fn a_branch_that_moved_on_after_the_merge_is_kept_on_both_sides() {
        let mut pr = merged();
        pr["head"]["sha"] = json!(PUSHED);
        let (git, fake) = (clone(), plain(&pr));
        let result = clean(&git, &fake, Match::HeadCommit).await;
        untouched(result, "not at the commit #7 was closed with", &git, &fake);
    }

    /// Bug this prevents: a branch that could not be looked at left to `branch delete`, which does
    /// not look, or to `pr close`.
    #[tokio::test]
    async fn a_failed_look_at_the_branch_is_left_to_the_same_command() {
        let read = AtomicUsize::new(0);
        let fake = testing::on_fn(testing::transport(), "GET", BRANCH, move |_| {
            match read.fetch_add(1, Ordering::SeqCst) {
                0 => Canned::json(200, r#"{"name":"topic"}"#),
                _ => Canned::json(500, r#"{"message":"no"}"#),
            }
        });
        let (git, fake) = (clone(), forge_after(fake, merged(), merged(), "{}", &[]));
        let e = clean(&git, &fake, Match::HeadCommit).await.unwrap_err();
        let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(retry, ["fjo pr clean 7 -R o/r"]);
        assert!(!deleted_on_server(&fake));
    }

    /// Bug this prevents: another pull request closed, because Forgejo closes those that come
    /// from a deleted branch or go into it.
    #[tokio::test]
    async fn a_branch_another_pull_request_uses_is_kept() {
        let mut into = pull(8, "o/r", "next", "open", false);
        into["base"]["ref"] = json!("topic");
        for other in [into, pull(8, "o/r", "topic", "open", false)] {
            let (git, fake) = (clone(), forge(&merged(), r#"{"name":"topic"}"#, &[other]));
            let result = clean(&git, &fake, Match::HeadCommit).await;
            untouched(result, "would close o/r#8", &git, &fake);
        }
    }

    /// Bug this prevents: `topic` of a fork deleted here while it is what another open pull
    /// request comes from, or `topic` of this repository deleted for the fork's.
    #[tokio::test]
    async fn a_forks_branch_is_never_deleted_on_the_server() {
        let pr = pull(7, "al/fork", "topic", "closed", true);
        let git = || clone().with_config("branch.topic.fjo-pr", "o/r#7");
        let (here, fake) = (git(), plain(&pr));
        clean(&here, &fake, Match::HeadCommit).await.unwrap();
        assert!(deleted_here(&here).is_some());
        assert!(!deleted_on_server(&fake));

        let other = pull(8, "al/fork", "topic", "open", false);
        let (here, fake) = (git(), forge(&pr, r#"{"name":"topic"}"#, &[other]));
        let result = clean(&here, &fake, Match::HeadCommit).await;
        untouched(result, "o/r#8 comes from branch topic of al/fork too", &here, &fake);

        // The namesake here is not the fork's.
        let (here, fake) = (clone(), plain(&pr));
        clean(&here, &fake, Match::HeadCommit).await.unwrap();
        assert!(deleted_here(&here).is_none() && !deleted_on_server(&fake));
    }

    #[tokio::test]
    async fn a_protected_or_default_branch_stays_on_the_server() {
        let fake = forge(&merged(), r#"{"name":"topic","protected":true}"#, &[]);
        let git = clone();
        clean(&git, &fake, Match::HeadCommit).await.unwrap();
        assert!(deleted_here(&git).is_some() && !deleted_on_server(&fake));

        let mut pr = pull(7, "o/r", "main", "closed", true);
        pr["base"]["ref"] = json!("release");
        let (git, fake) = (clone().with_rev("refs/heads/main"), plain(&pr));
        clean(&git, &fake, Match::HeadCommit).await.unwrap();
        assert!(deleted_here(&git).is_none() && !deleted_on_server(&fake));
    }

    /// Bug this prevents: the branch of a pull request that is still open deleted, which closes it;
    /// or that of one nobody merged, unasked.
    #[tokio::test]
    async fn an_open_one_is_refused_and_a_closed_one_asked_about() {
        let (git, fake) = (clone(), plain(&pull(7, "o/r", "topic", "open", false)));
        let result = clean(&git, &fake, Match::HeadCommit).await;
        untouched(result, "#7 is still open", &git, &fake);

        let closed = pull(7, "o/r", "topic", "closed", false);
        let (git, fake) = (clone(), plain(&closed));
        let result = clean(&git, &fake, Match::HeadCommit).await;
        untouched(result, "closed without a merge", &git, &fake);
        clean_said(&git, &fake, Match::HeadCommit, YesArg { yes: true }).await.unwrap();
        assert!(deleted_here(&git).is_some() && deleted_on_server(&fake));
    }

    /// Bug this prevents: a pull request closed again by the deletion of its branch, because somebody
    /// opened it while the question was on the screen.
    #[tokio::test]
    async fn one_that_was_opened_again_keeps_its_branches() {
        let of = |state: &str| pull(7, "o/r", "topic", state, false);
        let fake = forge_where(of("closed"), of("open"), r#"{"name":"topic"}"#, &[]);
        let git = clone();
        let result = clean_said(&git, &fake, Match::HeadCommit, YesArg { yes: true }).await;
        assert_eq!(result.as_ref().unwrap_err().exit_code(), 1);
        untouched(result, "#7 is open again", &git, &fake);
    }

    /// Bug this prevents: exit 2, a wrong command line, for a pull request that was opened again or
    /// a branch that came into use once the local branch was gone.
    #[tokio::test]
    async fn what_changed_once_it_had_begun_is_no_usage_error() {
        let named = r#"{"name":"topic"}"#;
        let reopened = forge_where(merged(), pull(7, "o/r", "topic", "open", false), named, &[]);
        // Nobody else's at the first look, #8's at the second.
        let looks = AtomicUsize::new(0);
        let of_8 = json!([pull(8, "o/r", "topic", "open", false)]).to_string();
        let pulls = "/api/v1/repos/o/r/pulls";
        let fake = testing::on_fn(testing::transport(), "GET", pulls, move |_| {
            let first = looks.fetch_add(1, Ordering::SeqCst) == 0;
            testing::one_page(if first { "[]" } else { &of_8 })
        });
        let in_use = forge_after(fake, merged(), merged(), named, &[]);
        for (fake, why) in [(reopened, "has just been opened again"), (in_use, "close o/r#8")] {
            let git = clone();
            let e = clean(&git, &fake, Match::HeadCommit).await.unwrap_err();
            let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{e:?}") };
            assert!(
                failed[0].1.server_message.as_ref().is_some_and(|m| m.contains(why)),
                "{failed:?}"
            );
            assert_eq!(e.exit_code(), 1, "{e}");
            assert!(deleted_here(&git).is_some() && !deleted_on_server(&fake));
        }
    }

    /// A branch under another name goes too, unless it is somebody else's or `--ignore-sha` was
    /// given. The server's goes whatever becomes of it, since it has no more than was merged.
    #[tokio::test]
    async fn a_branch_at_the_head_commit_goes_unless_it_is_another_ones() {
        let renamed = || {
            FakeGit::repo()
                .with_branch("main")
                .with_rev(&format!("{HEAD}^{{commit}}"))
                .with_rev("refs/heads/review")
                .with_ancestor("refs/heads/review", HEAD)
        };
        let mine = || renamed().with_local_branch("review", HEAD, None);
        for (git, by, gone) in [
            (mine(), Match::HeadCommit, true),
            (mine(), Match::Name, false),
            (mine().with_config("branch.review.fjo-pr", "o/r#9"), Match::HeadCommit, false),
            (
                renamed().with_tracking_branch("review", HEAD, "origin", "other"),
                Match::HeadCommit,
                false,
            ),
        ] {
            let fake = plain(&merged());
            clean(&git, &fake, by).await.unwrap();
            assert_eq!(deleted_here(&git).is_some(), gone, "{:?}", git.command_lines());
            assert!(deleted_on_server(&fake));
        }
        let other = pull(8, "o/r", "review", "open", false);
        let (git, fake) = (mine(), forge(&merged(), r#"{"name":"topic"}"#, &[other]));
        clean(&git, &fake, Match::HeadCommit).await.unwrap();
        assert!(deleted_here(&git).is_none());
    }

    #[tokio::test]
    async fn the_base_is_brought_up_to_date_when_you_were_on_the_branch() {
        let git = clone()
            .with_branch("topic")
            .with_advertised("refs/heads/main", BASE)
            .with_rev(&format!("{BASE}^{{commit}}"));
        clean(&git, &plain(&merged()), Match::HeadCommit).await.unwrap();
        let lines = git.command_lines();
        let at = |start: &str| lines.iter().position(|l| l.starts_with(start) && l.contains("ma"));
        assert!(at("checkout").is_some() && at("fetch") > at("checkout"), "{lines:?}");
        let merge = git.action_starting_with(&["merge", "--ff-only"]).expect("a fast-forward");
        assert!(merge.line().ends_with(BASE), "{}", merge.line());
    }

    /// Bug this prevents: a push to the head between the first look and the deletion lost, or the
    /// report of it silent about the local branch that is gone.
    #[tokio::test]
    async fn a_push_meanwhile_keeps_the_branch_on_the_server() {
        let mut moved = merged();
        moved["head"]["sha"] = json!(PUSHED);
        let fake = forge_where(merged(), moved, r#"{"name":"topic"}"#, &[]);
        let git = clone();
        let e = clean(&git, &fake, Match::HeadCommit).await.unwrap_err();
        let ErrorKind::PartlyDone { what, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(what, "local branch topic was deleted");
        assert!(!deleted_on_server(&fake));
    }

    /// The local branch git will not delete keeps the one on the server.
    #[tokio::test]
    async fn what_git_refuses_keeps_the_branch_on_the_server() {
        let git = clone().with_response(GitOutput::failure(1, "error: cannot delete"));
        let fake = plain(&merged());
        let e = clean(&git, &fake, Match::HeadCommit).await.unwrap_err();
        assert!(e.to_string().contains("nothing was deleted"), "{e}");
        assert!(!deleted_on_server(&fake));
    }
}
