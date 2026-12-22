//! What `-d` does with the head branch of a pull request that is merged.
//!
//! Forgejo deletes it itself, as a part of the merge (`DeleteBranchAfterMerge` in its
//! `services/repository/branch.go`), and only it can do so without closing the pull requests that
//! go into the branch: it makes them go into the base first. But it says nothing where it left the
//! branch alone, and it answers with an error, after the merge, where it may not delete it. So
//! what can be known is looked up before the merge, and the rest read back after it.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{PullRequest, Repository};

use super::super::head_branch::{self, Closed, HeadBranch};
use super::super::{common, record};
use crate::args::PrState;
use crate::cmd::support;
use crate::output::Term;

/// The head branch, and what becomes of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    /// `-d` was not given.
    Left,
    /// Forgejo is to delete `branch` of `repo`. `stacked` are the open pull requests into it.
    Delete { repo: RepoSlug, branch: String, stacked: Vec<i64> },
    /// There is none it could delete, which is why; the local branch can go all the same.
    None(String),
    /// It stays, though `-d` was given, and why. The local branch stays with it.
    Kept(String),
}

/// The head branch of a pull request, one that Forgejo would delete.
struct Place<'a> {
    repo: RepoSlug,
    of: &'a Repository,
    branch: String,
    /// It is in the repository of the pull request.
    own: bool,
}

/// Why the head branch is not deleted: [`Head::None`] and [`Head::Kept`].
enum Not {
    None(String),
    Kept(String),
}

impl From<Not> for Head {
    fn from(not: Not) -> Self {
        match not {
            Not::None(why) => Self::None(why),
            Not::Kept(why) => Self::Kept(why),
        }
    }
}

impl From<Not> for HeadBranch {
    fn from(not: Not) -> Self {
        match not {
            Not::None(why) => Self::None(why),
            Not::Kept(why) => Self::Kept(why),
        }
    }
}

impl<'a> Place<'a> {
    /// The branch of `pr` in `slug`, when nothing but another pull request can keep it.
    async fn of(
        api: &Api,
        slug: &RepoSlug,
        pr: &'a PullRequest,
    ) -> Result<std::result::Result<Self, Not>> {
        let none = |why: &str| Ok(Err(Not::None(why.to_owned())));
        if common::is_agit(pr) {
            // Its head is named after a topic. Forgejo would look for a branch called that: there
            // is none, or one that has nothing to do with this pull request.
            return none("no head branch to delete: this pull request arrived over AGit");
        }
        let head = pr.head.as_ref().and_then(|h| Some((h, h.repo.as_ref()?)));
        let Some((repo, Some(repo_name))) =
            head.map(|(_, repo)| (repo, repo.full_name.parse::<RepoSlug>().ok()))
        else {
            return none("no head branch to delete: its repository is gone");
        };
        if common::head_is_deleted(pr) {
            return none("the head branch was already gone");
        }
        let branch = common::head_branch(pr).to_owned();
        let kept = |why: String| Ok(Err(Not::Kept(format!("branch {branch} was kept: {why}"))));
        let own = common::head_in_repo(slug, pr);
        if !own && !repo.permissions.as_ref().is_some_and(|p| p.push) {
            return Ok(Err(Not::None(format!(
                "branch {branch} is in {repo_name}, where you cannot delete it, so it was left \
                 alone"
            ))));
        }
        if repo.default_branch == branch || (own && record::protected_name(&branch, pr)) {
            return kept(format!("it is the default branch of {repo_name}"));
        }
        let there = match api.repo().get_branch(&repo_name.owner, &repo_name.name, &branch).await {
            Ok(there) => there,
            Err(e) if e.answered_not_found() => return none("the head branch was already gone"),
            Err(e) => return Err(e),
        };
        if there.protected {
            return kept(format!("a protection rule of {repo_name} covers it"));
        }
        Ok(Ok(Self { repo: repo_name, of: repo, branch, own }))
    }
}

impl Head {
    /// What `-d` can do for `pr`, an open pull request in `slug`, as a part of its merge. Forgejo
    /// itself keeps a branch then that another open pull request comes from, wherever that is.
    pub async fn of(api: &Api, slug: &RepoSlug, pr: &PullRequest) -> Result<Self> {
        let Place { repo: repo_name, branch, own, .. } = match Place::of(api, slug, pr).await? {
            Ok(place) => place,
            Err(not) => return Ok(not.into()),
        };
        let kept = |why: String| Ok(Self::Kept(format!("branch {branch} was kept: {why}")));
        let this = format!("{slug}#{}", pr.number);
        let mut from = head_branch::open_from(api, slug, &repo_name, &branch).await?;
        from.retain(|other| *other != this);
        if !from.is_empty() {
            return kept(format!("{} comes from it too", from.join(", ")));
        }
        let stacked = match head_branch::open_into(api, &repo_name, &branch).await {
            Ok(stacked) => stacked,
            // A fork often has no pull requests, and the caller may be let in for its code alone.
            Err(e) if !own && head_branch::is_closed_to_us(&e) => {
                support::warn(&format!(
                    "open pull requests of {repo_name} into {branch} could not be looked for; \
                     Forgejo closes them with the branch"
                ));
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        // Forgejo has them go into the base only where that is in the same repository.
        if !own && !stacked.is_empty() {
            let them: Vec<_> = stacked.iter().map(|n| format!("{repo_name}#{n}")).collect();
            return kept(format!("deleting it would close {}", them.join(", ")));
        }
        Ok(Self::Delete { repo: repo_name, branch, stacked })
    }

    /// What `-d` can do for `pr` once it is merged and its branch is still there, and in which
    /// repository: Forgejo deletes it only as a part of the merge, so this command does. A plain
    /// deletion closes what a merge spares, so more is looked at. `at` is the commit that was merged.
    pub async fn left_over(
        api: &Api,
        slug: &RepoSlug,
        pr: &PullRequest,
        at: Option<&str>,
    ) -> Result<(RepoSlug, HeadBranch)> {
        if common::head_in_repo(slug, pr) {
            let head = HeadBranch::of(api, slug, pr, Closed::Before).await?;
            return Ok((slug.clone(), head));
        }
        let Place { repo, of, branch, .. } = match Place::of(api, slug, pr).await? {
            Ok(place) => place,
            Err(not) => return Ok((slug.clone(), not.into())),
        };
        // It follows the branch.
        let now = pr.head.as_ref().map(|h| h.sha.as_str()).unwrap_or_default();
        if at != Some(now) {
            let why = format!(
                "branch {branch} of {repo} was kept: it is not at the commit that #{} was merged \
                 with",
                pr.number
            );
            return Ok((repo, HeadBranch::Kept(why)));
        }
        let this = (slug, pr.number.get());
        let head = HeadBranch::if_unused(api, (&repo, Some(of)), (&branch, now), this).await?;
        Ok((repo, head))
    }

    /// Whether the merge request asks for the deletion.
    pub fn deletes(&self) -> bool {
        matches!(self, Self::Delete { .. })
    }

    /// Say what became of it, now that `pr` is merged, and whether the local branch can go too.
    pub async fn afterwards(&self, term: &Term, api: &Api, slug: &RepoSlug, n: i64) -> bool {
        let (branch, stacked) = match self {
            Self::Left => return false,
            Self::None(why) => {
                support::note(term, why);
                return true;
            }
            Self::Kept(why) => {
                support::warn(why);
                return false;
            }
            Self::Delete { branch, stacked, .. } => (branch, stacked),
        };
        match api.repo().get_pull_request(&slug.owner, &slug.name, n).await {
            Ok(pr) if common::head_is_deleted(&pr) => {
                support::note(term, &format!("deleted branch {branch}"));
            }
            Ok(_) => {
                support::warn(&format!(
                    "Forgejo kept branch {branch}, as it does when another open pull request \
                     comes from it"
                ));
                return false;
            }
            Err(e) => {
                support::warn(&format!("whether branch {branch} was deleted is not known: {e}"));
                return false;
            }
        }
        for child in stacked {
            let Ok(pr) = api.repo().get_pull_request(&slug.owner, &slug.name, *child).await else {
                continue;
            };
            if PrState::from(&pr).is_open() {
                let base = common::base_ref(&pr);
                support::note(term, &format!("#{child} goes into {base} now"));
            } else {
                support::warn(&format!(
                    "#{child} went into {branch} and was closed with it, instead of going into \
                     the base branch now; this instance does not retarget such pull requests"
                ));
            }
        }
        true
    }
}
