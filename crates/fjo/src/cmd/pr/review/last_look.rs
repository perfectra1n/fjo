//! What a review depends on, read right before the request that acts on it.
//!
//! Between reading a pull request and sending a review of it lie an editor, a prompt, a pipe or a
//! slow request, and Forgejo checks nothing of what was read. So each request that can publish
//! something is preceded by [`look`], and a verdict by [`Heads`]. Neither is a lock: a moment stays
//! in which somebody else can be faster, and the answer is compared with what was asked for.
//!
//! # Two heads
//!
//! Forgejo has the head of a pull request in two places. `head.sha` is the tip of its branch; the
//! diff it serves, and the commit a submitted review is recorded for, are those of
//! `refs/pull/N/head` in the target repository, which a task moves after a push, and nothing moves
//! once the pull request is closed or merged (`services/pull/patch.go`,
//! `GetUnmergedPullRequestsByHeadInfoMax`).

use std::time::Duration;

use forgejo_client::Api;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::ReviewId;
use forgejo_core::{Error, Result};
use forgejo_model::{PullRequest, PullReview, ReviewStateType};

use super::super::common::{self, Found};
use super::super::head_branch::commit_of_own_ref;
use super::{conflict, short};
use crate::args::PrState;
use crate::cmd::support;

/// Where the next request puts what it sends.
#[derive(Debug, Clone, Copy)]
pub enum Goes {
    /// Into a review of its own, sent to everybody. Forgejo makes it part of a pending one instead
    /// when its author has one, and publishes that.
    Alone,
    /// Into a pending review that it starts.
    First,
    /// Into this pending review. One that was submitted takes it as well, and everybody sees it.
    Into(ReviewId),
}

/// Refuse the next request unless it still [`Goes`] where it is meant to: called right before
/// every one that can publish something, after all that takes time.
pub async fn look(api: &Api, found: &Found, goes: Goes) -> Result<()> {
    let n = found.pr.number;
    let id = match goes {
        Goes::Into(id) => id,
        Goes::Alone | Goes::First => {
            let Some(draft) = super::mine(api, found).await?.into_iter().next() else {
                return Ok(());
            };
            return Err(match goes {
                Goes::Alone => has_draft(found, &draft),
                _ => conflict(
                    format!("review {} on #{n}", draft.id),
                    "pending",
                    "you started another pending review meanwhile; nothing was added to it"
                        .to_owned(),
                ),
            });
        }
    };
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let (state, became) =
        match api.repo().get_pull_review(owner, name, found.index(), id.get()).await {
            Ok(review) if review.state == ReviewStateType::Pending => return Ok(()),
            Ok(review) => {
                (review.state.as_str().to_owned(), "submitted, so what is in it is public")
            }
            Err(e) if e.answered_not_found() => ("deleted".to_owned(), "deleted"),
            Err(e) => return Err(e),
        };
    let why = format!("your pending review {id} was {became}; nothing more was sent");
    Err(conflict(format!("review {id} on #{n}"), &state, why))
}

/// Why no other review is sent while its author has `draft`, a pending one: Forgejo makes any review
/// part of that one, so it would publish what was left for later.
pub fn has_draft(found: &Found, draft: &PullReview) -> Error {
    let (id, n) = (draft.id, found.pr.number.to_string());
    let submit = found.command("pr review submit").operand(&n);
    let delete = found.command("pr review delete").operand(&n);
    conflict(
        format!("review {id} on #{n}"),
        "pending",
        format!(
            "you have a pending review on #{n} already ({}), and Forgejo would publish it as part \
             of this one",
            super::inline(draft.comments_count),
        ),
    )
    .with_hint(format!(
        "finish it with `{submit}`, drop it with `{}`, or add to it with --pending",
        delete.flag_value("--review", &id.to_string()),
    ))
}

/// The head of a pull request in the two places Forgejo has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heads {
    /// The tip of the branch.
    pub branch: Option<String>,
    /// What `refs/pull/N/head` is at: the commit of the diff, and of a review submitted now.
    pub own: Option<String>,
    open: bool,
}

/// How often, and how many times, the two are read again while they differ: five seconds.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 500 });
const TIMES: u32 = 10;

impl Heads {
    pub async fn of(api: &Api, slug: &RepoSlug, pr: &PullRequest) -> Result<Self> {
        let own = commit_of_own_ref(api, slug, pr).await?;
        Ok(Self { branch: common::head_sha(pr), own, open: PrState::from(pr).is_open() })
    }

    /// Both, once Forgejo has caught up with the last push, or as they are after a few seconds.
    pub async fn settled(api: &Api, slug: &RepoSlug, pr: &PullRequest) -> Result<Self> {
        let mut heads = Self::of(api, slug, pr).await?;
        if !heads.differ() {
            return Ok(heads);
        }
        let (n, index) = (pr.number, pr.number.get());
        support::warn(&format!(
            "Forgejo has not caught up with the last push to #{n}; waiting a few seconds for it"
        ));
        for _ in 0..TIMES {
            tokio::time::sleep(AGAIN).await;
            let now = api.repo().get_pull_request(&slug.owner, &slug.name, index).await?;
            heads = Self::of(api, slug, &now).await?;
            if !heads.differ() {
                break;
            }
        }
        Ok(heads)
    }

    /// Whether the diff is not that of the head. The two go apart for good once a pull request is
    /// closed, and what counts is then its own ref.
    pub fn differ(&self) -> bool {
        self.open && self.branch != self.own
    }

    /// The commit that a verdict on #`n` is for, or why there is none to give now.
    pub fn for_a_verdict(&self, n: impl std::fmt::Display) -> Result<Option<&str>> {
        if !self.differ() {
            return Ok(self.own.as_deref());
        }
        let name = |sha: &Option<String>| {
            sha.as_deref().map_or_else(|| "nothing".to_owned(), |sha| short(sha).to_owned())
        };
        let why = format!(
            "the head of #{n} is {}, and Forgejo still has {} for its diff and its reviews; \
             nothing was sent",
            name(&self.branch),
            name(&self.own)
        );
        Err(conflict(format!("pull request #{n}"), "changed", why)
            .with_hint("it catches up by itself, as a rule in seconds: run this again then"))
    }
}
