//! What `fjo pr close --delete-branch` does with the head branch.
//!
//! Forgejo closes every open pull request that has a deleted branch as its head *or its base*
//! (`CloseBranchPulls` in its `services/pull/pull.go`), and one that has it as its head may be in
//! the branch's repository, in the one that was forked from, or in a fork: the web form takes one
//! from any repository, so also in another fork of the same one, or one further up. Deleting the
//! branch at the bottom of a stack would close the rest of it, so a branch that another open pull
//! request is known to use is kept. A fork may be closed to the caller, or there may be too many to ask: then
//! the branch goes as asked, and what was not looked at is said. A server that fails to answer is
//! another matter, and keeps the branch. The default branch is kept because Forgejo refuses to
//! delete it, and a branch with commits the pull request was not closed with because they would be
//! lost.
//!
//! All of it is read before the pull request is touched, so a read that fails changes nothing. The
//! branch is read once more right before it is deleted.

use forgejo_client::Api;
use forgejo_client::query::{ListForksQuery, RepoListPullRequestsQuery};
use forgejo_core::error::ErrorKind;
use forgejo_core::error::render::{Carried, Command};
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, Result};
use forgejo_model::{PrBranchInfo, PullRequest, Repository};
use futures::{StreamExt, TryStreamExt};

use super::common;
use crate::args::StateFilter;
use crate::cmd::support;
use crate::cmd::support::branch::{self, Deleted};
use crate::cmd::support::resolve;
use crate::cmd::support::steps::{self, Steps};
use crate::output::Term;

/// What to do with the head branch once its pull request is closed.
#[derive(Debug, PartialEq, Eq)]
pub enum HeadBranch {
    /// It goes, while it is still `at` this commit. `unseen` is where an open pull request may use
    /// it that the caller cannot be told of.
    Delete { branch: String, at: String, unseen: Option<String> },
    /// There is none this command could delete, which is why.
    None(String),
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
        let none = |why: &str| Ok(Self::None(why.to_owned()));
        if common::is_agit(pr) {
            return none("no head branch to delete: this pull request arrived over AGit");
        }
        let Some(head) = pr.head.as_ref() else {
            return none("no head branch to delete");
        };
        if !common::head_in_repo(slug, pr) {
            return none("the head branch is in another repository, so it was left alone");
        }
        let branch = &head.r#ref;
        // Forgejo names the pull request's own ref once the branch is gone.
        if *branch == own_ref(pr) {
            return none("the head branch was already gone");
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
        let this = (slug, pr);
        Self::if_unused(api, (slug, of), (branch, &head.sha), this).await
    }

    /// What becomes of `branch` of `slug`, which is `of` and has the branch `at` a commit: it goes
    /// unless an open pull request other than `but` needs it.
    pub async fn if_unused(
        api: &Api,
        (slug, of): (&RepoSlug, Option<&Repository>),
        (branch, at): (&str, &str),
        but: (&RepoSlug, &PullRequest),
    ) -> Result<Self> {
        let users = closed_with(api, (slug, of), branch, Some(but)).await?;
        if users.open.is_empty() {
            if let Some(why) = users.unread {
                return Ok(Self::Kept(format!(
                    "branch {branch} was kept: {why}, and an open pull request may need it"
                )));
            }
            let (branch, at) = (branch.to_owned(), at.to_owned());
            return Ok(Self::Delete { branch, at, unseen: users.unseen });
        }
        let named: Vec<String> = users.open.iter().map(ToString::to_string).collect();
        Ok(Self::Kept(format!(
            "branch {branch} was kept: deleting it would close {} as well",
            named.join(", ")
        )))
    }

    /// Do it, after closing, which `steps` says was done. `again` is the command that looks at the
    /// branch once more and then deletes it.
    pub async fn carry_out(
        self,
        term: &Term,
        api: &Api,
        (slug, again): (&RepoSlug, Command),
        steps: &Steps,
    ) -> Result<()> {
        let (branch, at, unseen) = match self {
            Self::Delete { branch, at, unseen } => (branch, at, unseen),
            Self::None(why) => {
                support::note(term, &why);
                return Ok(());
            }
            Self::Kept(why) => {
                support::warn(&why);
                return Ok(());
            }
        };
        let gone = format!("branch {branch} was already gone");
        let failed = |e: Error, retry: Option<Carried>| {
            steps.failed(format!("delete branch {branch}"), e, retry)
        };
        // As late as can be: somebody may have pushed to it since it was looked at.
        let now = match api.repo().get_branch(&slug.owner, &slug.name, &branch).await {
            Ok(now) => now,
            Err(e) if e.answered_not_found() => {
                support::note(term, &gone);
                return Ok(());
            }
            // Whether it may go is not known, so what finishes this looks again.
            Err(e) => return Err(failed(e, Some(again.into()))),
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
                let again = steps::delete("branch delete", slug, &branch);
                return Err(failed(e, (!refused).then_some(again)));
            }
        };
        support::note(term, &said);
        if let Some(unseen) = unseen {
            say_unseen(&branch, &unseen);
        }
        Ok(())
    }
}

/// Say that `branch` may close pull requests nobody could be told of, `unseen`.
pub fn say_unseen(branch: &str, unseen: &str) {
    support::warn(&format!(
        "open pull requests that come from branch {branch} could not be looked for in {unseen}; \
         Forgejo closes them with the branch"
    ));
}

/// An open pull request that needs a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub slug: RepoSlug,
    pub number: i64,
    /// Its id on the instance: a repository that was renamed is asked under two names.
    id: i64,
    /// It goes into the branch, and does not come from it.
    pub into: bool,
}

impl User {
    /// Whether it is `pr` of `slug`.
    fn is(&self, slug: &RepoSlug, pr: &PullRequest) -> bool {
        match (self.id, pr.id.get()) {
            (a, b) if a > 0 && b > 0 => a == b,
            _ => self.number == pr.number.get() && self.slug.same_repo(slug),
        }
    }
}

impl std::fmt::Display for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.slug, self.number)
    }
}

/// What Forgejo closes with a branch.
#[derive(Debug, Default)]
pub struct Users {
    pub open: Vec<User>,
    /// [Where](Unseen::said) the caller cannot be told of any.
    pub unseen: Option<String>,
    /// Why there may be more: what a server that failed to answer was asked for.
    pub unread: Option<String>,
}

/// What Forgejo closes when `branch` of `slug`, which is `of`, is deleted, other than `but`: the
/// open pull requests from it or into it there, and those from it in the repository `slug` was
/// forked from, in the one that was forked from, in the forks of `slug` and of its parent, and in
/// the repository of `but`.
///
/// Every deletion of a branch that is not a part of a merge asks this, so that none forgets a place
/// to look.
pub async fn closed_with(
    api: &Api,
    (slug, of): (&RepoSlug, Option<&Repository>),
    branch: &str,
    but: Option<(&RepoSlug, &PullRequest)>,
) -> Result<Users> {
    let here = futures::try_join!(from(api, slug, (slug, of), branch), into(api, slug, branch));
    let (from_it, into_it) = match here {
        Ok(both) => both,
        Err(e) if !e.stops_a_batch() && is_closed_to_us(&e) => {
            // A 404 is the answer for pull requests that are switched off, which are none, and for
            // a caller who may see the code alone.
            let off = of.is_some_and(|repo| !repo.has_pull_requests) && e.answered_not_found();
            if !off {
                let why = format!("the pull requests of {slug} could not be read ({e})");
                return Ok(Users { unread: Some(why), ..Users::default() });
            }
            Default::default()
        }
        Err(e) => return Err(e),
    };
    let mut open = from_it;
    open.extend(into_it);
    let (others, stop) = elsewhere(api, (slug, of), branch, but.map(|(at, _)| at)).await?;
    open.extend(others.open);
    open.retain(|user| but.is_none_or(|(slug, pr)| !user.is(slug, pr)));
    let mut seen = std::collections::BTreeSet::new();
    open.retain(|user| user.id <= 0 || seen.insert(user.id));
    match stop {
        // With nothing to name, it says more than that something could not be read.
        Some(e) if open.is_empty() => Err(e),
        _ => Ok(Users { open, ..others }),
    }
}

/// What a repository is to the one a branch is in.
#[derive(Debug, Clone, Copy)]
enum Kin {
    Parent,
    Grandparent,
    Fork,
    /// Another fork of the parent.
    Sibling,
}

/// The repositories that may have pull requests from a branch elsewhere.
#[derive(Debug, Default)]
struct Relatives {
    ask: Vec<(Kin, RepoSlug)>,
    unseen: Unseen,
    /// The first of [`Users::unread`].
    unread: Option<String>,
    /// The first error that every later request would meet too.
    stop: Option<Error>,
}

/// How many of each could not be looked in.
#[derive(Debug, Default)]
struct Unseen {
    parent: bool,
    grandparent: bool,
    forks: usize,
    siblings: usize,
}

impl Unseen {
    fn add(&mut self, kin: Kin) {
        match kin {
            Kin::Parent => self.parent = true,
            Kin::Grandparent => self.grandparent = true,
            Kin::Fork => self.forks += 1,
            Kin::Sibling => self.siblings += 1,
        }
    }

    /// Where no pull request could be looked for.
    fn said(&self) -> Option<String> {
        let count = |n: usize, what: &str| {
            (n > 0).then(|| format!("{n} {what}{}", support::plural_s(n as u64)))
        };
        let places = [
            self.parent.then(|| "the repository this one was forked from".to_owned()),
            self.grandparent.then(|| "the one its parent was forked from".to_owned()),
            count(self.forks, "fork"),
            count(self.siblings, "other fork").map(|forks| format!("{forks} of its parent")),
        ];
        let places: Vec<String> = places.into_iter().flatten().collect();
        let (last, rest) = places.split_last()?;
        Some(if rest.is_empty() { last.clone() } else { format!("{} and {last}", rest.join(", ")) })
    }
}

impl Relatives {
    /// Those of `slug`, which is `of`.
    async fn of(api: &Api, slug: &RepoSlug, of: Option<&Repository>) -> Result<Self> {
        let mut found = Self::default();
        let Some(repo) = of else { return Ok(found) };
        if repo.fork {
            found.above(api, slug, repo).await?;
        }
        let count = usize::try_from(repo.forks_count).unwrap_or_default();
        let seen = forks(api, slug, count).await;
        if let Some(seen) = found.known(seen, || format!("the forks of {slug}"))? {
            found.unseen.forks = count.saturating_sub(seen.len());
            found.add(Kin::Fork, &seen);
        }
        Ok(found)
    }

    /// The repository `repo` was forked from, what that was forked from, and its other forks.
    async fn above(&mut self, api: &Api, slug: &RepoSlug, repo: &Repository) -> Result<()> {
        let named = |repo: &Repository| repo.full_name.parse::<RepoSlug>().ok();
        let Some((parent, up)) = repo.parent.as_ref().and_then(|p| Some((p, named(p)?))) else {
            self.unseen.parent = true;
            return Ok(());
        };
        self.ask.push((Kin::Parent, up.clone()));
        if parent.fork {
            // Forgejo names the parent of the repository that is asked for, and no further one.
            let read = match api.repo().get(&up.owner, &up.name).await {
                Err(e) if is_closed_to_us(&e) => Ok(None),
                read => read.map(|up| up.parent.as_deref().and_then(named)),
            };
            match self.known(read, || up.to_string())? {
                Some(Some(above)) => self.ask.push((Kin::Grandparent, above)),
                Some(None) => self.unseen.grandparent = true,
                None => {}
            }
        }
        let count = usize::try_from(parent.forks_count).unwrap_or_default();
        let seen = forks(api, &up, count).await;
        let Some(mut seen) = self.known(seen, || format!("the forks of {up}"))? else {
            return Ok(());
        };
        // `repo` is one of them.
        self.unseen.siblings = count.saturating_sub(seen.len().max(1));
        seen.retain(|fork| {
            let same = match (fork.id.get(), repo.id.get()) {
                (a, b) if a > 0 && b > 0 => a == b,
                _ => slug.is_full_name(&fork.full_name),
            };
            !same && fork.open_pr_counter > 0
        });
        self.add(Kin::Sibling, &seen);
        Ok(())
    }

    /// What was `read`, or none where a server failed to answer for `what`, which is kept in
    /// `unread`, with the error where no other request gets past it. An interrupt ends it.
    fn known<T>(&mut self, read: Result<T>, what: impl FnOnce() -> String) -> Result<Option<T>> {
        match read {
            Ok(read) => Ok(Some(read)),
            Err(e) if matches!(e.kind(), ErrorKind::Cancelled { .. }) => Err(e),
            Err(e) => {
                self.unread.get_or_insert_with(|| format!("{} could not be read ({e})", what()));
                if e.stops_a_batch() {
                    self.stop.get_or_insert(e);
                }
                Ok(None)
            }
        }
    }

    fn add(&mut self, kin: Kin, repos: &[Repository]) {
        self.ask.extend(repos.iter().filter_map(|r| Some((kin, r.full_name.parse().ok()?))));
    }
}

/// Those of [`closed_with`] that come from the branch in other repositories, `target` among them.
async fn elsewhere(
    api: &Api,
    (slug, of): (&RepoSlug, Option<&Repository>),
    branch: &str,
    target: Option<&RepoSlug>,
) -> Result<(Users, Option<Error>)> {
    let mut all = Relatives::of(api, slug, of).await?;
    let mut ask = std::mem::take(&mut all.ask);
    if let Some(target) = target
        && !target.same_repo(slug)
        && !ask.iter().any(|(_, asked)| asked.same_repo(target))
    {
        ask.push((Kin::Fork, target.clone()));
    }
    let asked = futures::stream::iter(&ask)
        .map(
            |(kin, there)| async move { (*kin, there, from(api, there, (slug, of), branch).await) },
        )
        .buffered(FORKS_AT_ONCE);
    let mut users: Vec<User> = Vec::new();
    for (kin, there, open) in asked.collect::<Vec<_>>().await {
        if open.as_ref().is_err_and(|e| !e.stops_a_batch() && is_closed_to_us(e)) {
            all.unseen.add(kin);
            continue;
        }
        users.extend(
            all.known(open, || format!("the pull requests of {there}"))?.into_iter().flatten(),
        );
    }
    let users = Users { open: users, unseen: all.unseen.said(), unread: all.unread };
    Ok((users, all.stop))
}

/// Whether `e` says that the caller may not see what was asked for: a private repository, or one
/// without pull requests.
pub fn is_closed_to_us(e: &Error) -> bool {
    matches!(e.ctx.status, Some(403 | 404))
}

/// The forks of `slug` that can be asked, of the `count` it says it has: none when those are too
/// many or closed to the caller. One that the caller may not see is in the count alone.
async fn forks(api: &Api, slug: &RepoSlug, count: usize) -> Result<Vec<Repository>> {
    if count == 0 || count > FORKS {
        return Ok(Vec::new());
    }
    let query = ListForksQuery::default();
    match api.repo().list_forks(&slug.owner, &slug.name, &query).try_collect().await {
        Err(e) if !e.stops_a_batch() && is_closed_to_us(&e) => Ok(Vec::new()),
        listed => listed,
    }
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

/// The numbers of the open pull requests of `slug` that go into `branch`.
pub async fn open_into(api: &Api, slug: &RepoSlug, branch: &str) -> Result<Vec<i64>> {
    Ok(into(api, slug, branch).await?.into_iter().map(|user| user.number).collect())
}

async fn into(api: &Api, slug: &RepoSlug, branch: &str) -> Result<Vec<User>> {
    let query = RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_base(branch);
    let is = |pr: &PullRequest| pr.base.as_ref().is_some_and(|b| b.r#ref == branch);
    listed(api, slug, &query, true, is).await
}

/// The open pull requests of `target` that come from `branch` of `source`, as `owner/name#N`. The
/// repository `source` is known by its id, where the caller has it.
pub async fn open_from(
    api: &Api,
    target: &RepoSlug,
    source: (&RepoSlug, Option<&Repository>),
    branch: &str,
) -> Result<Vec<String>> {
    Ok(from(api, target, source, branch).await?.iter().map(ToString::to_string).collect())
}

/// [`open_from`], each as it is.
async fn from(
    api: &Api,
    target: &RepoSlug,
    (source, of): (&RepoSlug, Option<&Repository>),
    branch: &str,
) -> Result<Vec<User>> {
    let query = RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_head(branch);
    let same = target.same_repo(source);
    let id = of.map(|repo| repo.id.get()).filter(|id| *id > 0);
    // By id: `source` may be an old name, and what Forgejo answers has the new one.
    let from_it = |other: &PullRequest, head: &PrBranchInfo| match (id, resolve::side_id(head)) {
        (Some(id), Some(there)) => id == there,
        _ if same => resolve::head_is_base_repo(other, source),
        _ => head.repo.as_ref().is_some_and(|r| source.is_full_name(&r.full_name)),
    };
    let here =
        |other: &PullRequest, head: &PrBranchInfo| head.r#ref == branch && from_it(other, head);
    // One over AGit names its topic there, and no branch.
    listed(api, target, &query, false, |other| {
        !common::is_agit(other) && other.head.as_ref().is_some_and(|head| here(other, head))
    })
    .await
}

/// Each pull request of `query` that `is` one looked for, going `into` the branch or not: a server
/// that does not know a filter answers with all of them.
async fn listed(
    api: &Api,
    slug: &RepoSlug,
    query: &RepoListPullRequestsQuery,
    into: bool,
    is: impl Fn(&PullRequest) -> bool,
) -> Result<Vec<User>> {
    let found: Vec<PullRequest> =
        api.repo().list_pull_requests(&slug.owner, &slug.name, query).try_collect().await?;
    let user = |pr: &PullRequest| User {
        slug: slug.clone(),
        number: pr.number.get(),
        id: pr.id.get(),
        into,
    };
    Ok(found.iter().filter(|pr| is(pr)).map(user).collect())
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
        let unseen = "could not be looked for in the repository this one was forked from";
        for (pr, parent, says, goes) in [
            (into(&fork), Canned::json(200, json!([there]).to_string()), "close up/r#3", false),
            (into(&fork), Canned::json(500, "{}"), "the pull requests of up/r", false),
            (into(&fork), Canned::json(403, "{}"), unseen, true),
            (into(&unnamed), Canned::json(200, "[]"), unseen, true),
        ] {
            let (sent, said) = Server { pr, parent, ..Server::default() }.close();
            assert_eq!(sent.contains(&DELETE.to_owned()), goes, "{says}");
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
        for (count, forks, pulls, says, goes) in [
            (1, one(), there(), "would close up/r#3", false),
            (2, one(), there(), "would close up/r#3", false),
            (1, Canned::json(500, "{}"), none(), "the forks of o/r could not be read", false),
            (1, one(), Canned::json(500, "{}"), "the pull requests of up/r could not", false),
            // One private fork must not make `-d` useless.
            (2, one(), none(), "could not be looked for in 1 fork;", true),
            (2, one(), Canned::json(404, "{}"), "could not be looked for in 2 forks;", true),
            (3, Canned::json(403, "{}"), none(), "could not be looked for in 3 forks;", true),
            (51, one(), there(), "could not be looked for in 51 forks;", true),
        ] {
            let server = Server { pr: with(count), forks, parent: pulls, ..Server::default() };
            let (sent, said) = server.close();
            assert_eq!(sent.contains(&DELETE.to_owned()), goes, "{says}");
            assert!(sent.contains(&CLOSE.to_owned()), "{says}");
            assert!(said.contains(says), "{said}");
        }
        let server = Server { pr: with(1), forks: one(), parent: none(), ..Server::default() };
        let (sent, said) = server.close();
        assert_eq!(sent, [COMMENT, CLOSE, DELETE]);
        assert!(!said.contains("looked for"), "{said}");
    }

    /// Bug this prevents: a pull request opened on the web in another fork of the same repository,
    /// or in the one its parent was forked from, closed by deleting the branch it comes from.
    #[test]
    fn a_branch_used_further_away_in_the_fork_network_is_kept() {
        let fork = |of: &Value| json!({"id": 1, "full_name": "o/r", "fork": true, "parent": of});
        let up = |forks: u32, fork: bool| json!({"id": 2, "full_name": "up/r", "fork": fork, "forks_count": forks});
        let sibling = json!({"id": 3, "full_name": "sib/r", "open_pr_counter": 1});
        let idle = json!({"id": 4, "full_name": "idle/r", "open_pr_counter": 0});
        let me = json!({"id": 1, "full_name": "o/r", "open_pr_counter": 1});
        let forks = json!([me, sibling, idle]).to_string();
        let above = json!({"full_name": "up/r", "fork": true, "parent": {"full_name": "top/r"}});
        let run = |parent: &Value, extra: &[(&str, Canned)]| {
            let head = fork(parent);
            let pr = pull(5, "open", side(&head, "fix"), side(&head, "main"));
            let mut fake = Arc::into_inner(Server { pr, ..Server::default() }.start()).unwrap();
            for (path, answer) in extra {
                fake = t::on(fake, "GET", &format!("/api/v1/repos/{path}"), answer.clone());
            }
            let fake = Arc::new(fake);
            let argv = ["pr", "close", "5", "-d", "-R", "o/r"];
            let (result, said) = t::run_said(&argv, fake.clone(), t::checkout);
            result.unwrap_or_else(|e| panic!("{e:?}"));
            (t::requests(&fake).contains(&DELETE.to_owned()), said)
        };
        let from = |n: u32| {
            let pr = pull(n, "open", side(&fork(&up(1, false)), "fix"), side(&sibling, "main"));
            t::one_page(&json!([pr]).to_string())
        };
        let (none, no) = (t::one_page("[]"), |status| Canned::json(status, "{}"));
        let listed = ("up/r/forks", t::one_page(&forks));
        let parent = ("up/r", Canned::json(200, above.to_string()));
        for (up, extra, says, goes) in [
            (up(3, false), vec![listed.clone(), ("sib/r/pulls", from(3))], "close sib/r#3", false),
            // `idle/r` has no answer here: it has no open pull request, so it is not asked.
            (up(3, false), vec![listed.clone(), ("sib/r/pulls", none.clone())], "", true),
            (
                up(5, false),
                vec![listed.clone(), ("sib/r/pulls", no(404))],
                "in 3 other forks of its parent;",
                true,
            ),
            (up(51, false), vec![], "in 50 other forks of its parent;", true),
            (up(3, false), vec![("up/r/forks", no(500))], "the forks of up/r could not", false),
            (up(0, true), vec![parent.clone(), ("top/r/pulls", from(4))], "close top/r#4", false),
            (up(0, true), vec![parent, ("top/r/pulls", none)], "", true),
            (up(0, true), vec![("up/r", no(404))], "in the one its parent was forked from;", true),
            (up(0, true), vec![("up/r", no(500))], "up/r could not be read", false),
            // One that was found is named, whatever could not be read after or before it.
            (
                up(3, true),
                vec![("up/r", no(500)), listed, ("sib/r/pulls", from(3))],
                "close sib/r#3",
                false,
            ),
        ] {
            let (deleted, said) = run(&up, &extra);
            assert_eq!(deleted, goes, "{says}: {said}");
            assert!(said.contains(says), "{says}: {said}");
            assert!(!says.is_empty() || !said.contains("looked for"), "{said}");
        }
    }

    /// Bug this prevents: with a repository named as it was called before, which Forgejo redirects,
    /// its own branch taken for another repository's, and an open pull request that needs it not
    /// seen, so that deleting the branch closed that one.
    #[test]
    fn a_renamed_repository_is_known_by_its_id() {
        let new =
            json!({"id": 1, "full_name": "o/new", "fork": true, "parent": {"full_name": "up/r"}});
        let up = json!({"id": 2, "full_name": "up/r"});
        let into = |n, base: &Value| pull(n, "open", side(&new, "fix"), side(base, "main"));
        let answer = |prs: Value| Canned::json(200, prs.to_string());
        for (there, goes) in [
            (json!([into(3, &up)]), false),
            // Another repository that has the old name now.
            (
                json!([pull(
                    3,
                    "open",
                    side(&json!({"id": 9, "full_name": "o/r"}), "fix"),
                    side(&up, "main")
                )]),
                true,
            ),
            (json!([]), true),
        ] {
            let server = Server { pr: into(5, &new), parent: answer(there), ..Server::default() };
            let (sent, said) = server.close();
            assert_eq!(sent.contains(&DELETE.to_owned()), goes, "{said}");
            assert_eq!(said.contains("close up/r#3"), !goes, "{said}");
        }
        // The same pull request, seen again in a parent under its other name, is no other one.
        let own = into(5, &new);
        let server = Server { pr: own.clone(), parent: answer(json!([own])), ..Server::default() };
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

        // One that could not be looked at is not named for `branch delete`, which does not look.
        let no = |status| Canned::json(status, r#"{"message":"no"}"#);
        let there = || Server::default().branch;
        for (branch, delete, offers) in [
            (there(), no(403), None),
            (there(), no(500), Some("fjo branch delete fix ")),
            (no(500), t::empty(), Some("fjo pr close 5 --host forge.test -R o/r --delete-branch")),
        ] {
            let fake = Server { branch, delete, ..Server::default() }.start();
            let argv = ["pr", "close", "5", "-d", "-R", "o/r"];
            let e = t::run_argv(&argv, fake, t::checkout).unwrap_err();
            let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
            let retry = retry.first().map(ToString::to_string);
            assert_eq!(retry.is_some(), offers.is_some(), "{retry:?}");
            assert!(retry.unwrap_or_default().starts_with(offers.unwrap_or_default()));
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
