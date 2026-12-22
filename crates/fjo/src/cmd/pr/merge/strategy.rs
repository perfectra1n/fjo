//! What the flags of `fjo pr merge` ask for, as one value: every contradiction is refused here,
//! before the first request.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::types::{AbbrevSha, CommitSha, RepoSlug};
use forgejo_model::{MergePullRequestOption, MergeStyle, PullRequest, Repository};

use super::message::Message;
use super::{Args, not_now};
use crate::cmd::support;

/// What the merge request asks the server to do.
///
/// Forgejo's handler has separate paths (`routers/api/v1/repo/pull.go`, `MergePullRequest`), and
/// each ignores without a word what only another one reads. So each has a variant with exactly
/// what it takes: "manually merged with no commit", "squash with a commit" and "manually merged,
/// deleting the head" cannot be represented past this point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Strategy {
    /// The server merges, now or later.
    Merge(Merge),
    /// The change already landed on the base branch, in this commit; the server only records it.
    ManuallyMerged(AbbrevSha),
    /// `--disable-auto`: take back a merge that `--auto` scheduled.
    CancelAuto,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    pub style: MergeStyle,
    pub when: When,
    /// `-d`.
    pub delete_head: bool,
    /// `--match-head-commit`.
    pub head: Option<AbbrevSha>,
}

/// When the server merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Now {
        /// `--admin`: though the base branch's protection rule is not met.
        over_the_rule: bool,
    },
    /// `--auto`: once every required check has passed.
    ChecksPass,
}

impl Strategy {
    /// `-s` or its alias and the flags that go with it, or a usage error naming the fix.
    pub fn resolve(args: &Args) -> Result<Self> {
        let refused = |why: &str| Err(support::usage(why));
        let message = args.subject.is_some() || args.body.given();
        if args.disable_auto {
            return Ok(Self::CancelAuto);
        }
        if args.subject.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return refused(
                "--subject is empty, for which Forgejo would write its own; drop it for that",
            );
        }
        let style = style_of(args);
        if style != MergeStyle::ManuallyMerged {
            if args.commit.is_some() {
                return Err(support::usage(format!(
                    "--commit only applies to -s manually-merged, not -s {style}; drop --commit to \
                     merge with {style}"
                )));
            }
            if message && !writes_a_merge_commit(&style) {
                return Err(support::usage(format!(
                    "--subject and the body do not apply to -s {style}: Forgejo keeps the commits' \
                     own messages and writes no merge commit; drop them"
                )));
            }
            if args.auto && args.match_head_commit.is_some() {
                return refused(
                    "--match-head-commit does not apply to --auto: Forgejo merges whatever the \
                     head is once the checks pass, also a later push; wait for them first (pr \
                     checks --watch), then merge with --match-head-commit",
                );
            }
            return Ok(Self::Merge(Merge {
                style,
                when: if args.auto {
                    When::ChecksPass
                } else {
                    When::Now { over_the_rule: args.admin }
                },
                delete_head: args.delete_branch,
                head: args.match_head_commit.clone(),
            }));
        }
        if args.auto {
            return refused(
                "--auto does not apply to -s manually-merged: the change is already on the base \
                 branch, so there is nothing to wait for; drop --auto",
            );
        }
        if message {
            return refused(
                "--subject and --body do not apply to -s manually-merged: Forgejo writes no \
                 merge commit for it, so there is no message to set; drop them",
            );
        }
        if args.admin || args.match_head_commit.is_some() {
            return refused(
                "--admin and --match-head-commit do not apply to -s manually-merged: Forgejo \
                 checks nothing but --commit for it; drop them",
            );
        }
        // fjo does not delete the branch in Forgejo's place: the server's own deletion also
        // retargets pull requests stacked on the head branch, and deleting it any other way
        // closes them.
        if args.delete_branch {
            return refused(
                "-d does not apply to -s manually-merged: Forgejo deletes no branch on that \
                 path, and deleting it from here would close any pull request based on it; \
                 drop -d, retarget those, then delete the head branch yourself, with \
                 `git push REMOTE --delete BRANCH` for one",
            );
        }
        match &args.commit {
            Some(commit) => Ok(Self::ManuallyMerged(commit.clone())),
            None => refused(
                "-s manually-merged needs --commit: the commit on the base branch that already \
                 contains the change; `git rev-parse origin/BASE` prints it",
            ),
        }
    }
}

/// Whether Forgejo writes a commit of its own, the one a message can be for. A rebase replays the
/// commits as they are, and so does a fast-forward (`services/pull/merge_rebase.go` and
/// `merge_ff_only.go`).
fn writes_a_merge_commit(style: &MergeStyle) -> bool {
    !matches!(style, MergeStyle::Rebase | MergeStyle::FastForwardOnly | MergeStyle::ManuallyMerged)
}

impl Merge {
    /// The request for it. `head` is the head as it was read, which Forgejo compares with the
    /// branch before an immediate merge, so that a push in between is not merged unseen; it does
    /// not look at it when it schedules one. `deletes` is whether it is to delete the branch.
    pub fn body(&self, message: &Message, head: &str, deletes: bool) -> MergePullRequestOption {
        let (auto, admin) = match self.when {
            When::Now { over_the_rule } => (false, over_the_rule),
            When::ChecksPass => (true, false),
        };
        MergePullRequestOption {
            r#do: self.style.clone(),
            merge_title_field: message.subject.clone(),
            merge_message_field: message.body.clone(),
            delete_branch_after_merge: Some(deletes),
            merge_when_checks_succeed: Some(auto),
            force_merge: admin.then_some(true),
            head_commit_id: (!auto && !head.is_empty()).then(|| head.to_owned()),
            ..MergePullRequestOption::default()
        }
    }

    /// `--match-head-commit`, if given, against `head`, the commit #N is or was at.
    pub fn check_head(&self, n: impl std::fmt::Display, head: Option<&str>) -> Result<()> {
        let Some(typed) = &self.head else { return Ok(()) };
        let head = head.and_then(|h| h.parse::<CommitSha>().ok());
        let why = match &head {
            Some(head) if typed.is_prefix_of(head) => return Ok(()),
            Some(head) => format!("the head of #{n} is {}, not {typed}", head.short()),
            None => format!("the head of #{n} could not be read, to compare it with {typed}"),
        };
        Err(not_now(n, None, why))
    }

    /// Refuses a style the repository does not allow. Forgejo does so itself only for an immediate
    /// merge: one it has scheduled would never happen, and nobody would be told.
    pub fn check_style(&self, pr: &PullRequest) -> Result<()> {
        let Some(repo) = pr.base.as_ref().and_then(|b| b.repo.as_ref()) else { return Ok(()) };
        let allowed = allowed_styles(repo);
        // None at all is an answer without these fields.
        if allowed.is_empty() || allowed.contains(&self.style) {
            return Ok(());
        }
        let flags: Vec<String> = allowed.iter().map(|s| format!("-s {s}")).collect();
        Err(not_now(
            pr.number,
            None,
            format!(
                "{} does not allow -s {}; it allows {}",
                repo.full_name,
                self.style,
                flags.join(", ")
            ),
        ))
    }
}

fn allowed_styles(repo: &Repository) -> Vec<MergeStyle> {
    [
        (repo.allow_merge_commits, MergeStyle::Merge),
        (repo.allow_rebase, MergeStyle::Rebase),
        (repo.allow_rebase_explicit, MergeStyle::RebaseMerge),
        (repo.allow_squash_merge, MergeStyle::Squash),
        (repo.allow_fast_forward_only_merge, MergeStyle::FastForwardOnly),
    ]
    .into_iter()
    .filter_map(|(allowed, style)| allowed.then_some(style))
    .collect()
}

/// `-s`, or whichever alias was given, or `merge`.
///
/// `do` is a required field of the merge request, so something has to be sent; `merge` is the
/// value the API itself documents as the default.
pub fn style_of(args: &Args) -> MergeStyle {
    if let Some(style) = &args.style {
        return style.clone();
    }
    [
        (args.merge, MergeStyle::Merge),
        (args.rebase, MergeStyle::Rebase),
        (args.squash, MergeStyle::Squash),
        (args.rebase_merge, MergeStyle::RebaseMerge),
        (args.fast_forward_only, MergeStyle::FastForwardOnly),
    ]
    .into_iter()
    .find_map(|(given, style)| given.then_some(style))
    // `merge` is Forgejo's own default for the field, and `MergeStyle::default()` says so.
    .unwrap_or_default()
}

/// Hex digits in a full SHA-1 id; anything shorter is an abbreviation.
const FULL_SHA1: usize = 40;

/// The full id of `typed` in `slug`, asked of the server with
/// `GET /repos/{owner}/{repo}/git/commits/{sha}`, which resolves an abbreviation on every Forgejo
/// version and needs no local checkout.
///
/// Every time, even for 40 digits: in a SHA-256 repository 40 digits are an abbreviation, and
/// telling which kind of repository this is would cost a request anyway. The lookup is the
/// cheap form (no stats, no verification, no file list), and it also confirms the commit exists
/// before anything is recorded.
///
/// The answer is checked to start with what was typed, because that route resolves any revision:
/// a branch or tag that happens to be named `abc1234` would otherwise stand in for the commit.
pub async fn full_commit(api: &Api, slug: &RepoSlug, typed: &AbbrevSha) -> Result<CommitSha> {
    let found = match support::resolve::server_commit(api, slug, typed.as_str()).await {
        Ok(found) => found,
        Err(e) if e.ctx.status == Some(404) => {
            return Err(support::usage(format!(
                "--commit {typed} is not a commit in {slug}; push it first, or pass the full id \
                 from `git rev-parse {typed}`"
            )));
        }
        // Forgejo answers an abbreviation that matches several objects with an internal error
        // rather than a 404, so that is the likely cause; more digits settle it either way. Only
        // a 500, and only for an abbreviation (a full SHA-1 id cannot be ambiguous): a 502, 503
        // or 504, or a 500 on a full id, is the server failing, and keeps its own error and exit
        // code.
        Err(e) if e.ctx.status == Some(500) && typed.as_str().len() < FULL_SHA1 => {
            return Err(support::usage(format!(
                "{slug} could not resolve --commit {typed}, which may match more than one commit; \
                 pass the full id from `git rev-parse {typed}`"
            )));
        }
        Err(e) => return Err(e),
    };
    match found.parse::<CommitSha>() {
        Ok(full) if typed.is_prefix_of(&full) => Ok(full),
        _ => Err(support::usage(format!(
            "--commit {typed} resolved to {:?} in {slug}, which is not a commit starting with \
             {typed} (a branch or tag of that name?); pass the full id from `git rev-parse`",
            found
        ))),
    }
}

/// The request that records `commit` as the merge: Forgejo's manual path reads nothing else.
pub fn manual_body(commit: &CommitSha) -> MergePullRequestOption {
    MergePullRequestOption {
        r#do: MergeStyle::ManuallyMerged,
        merge_commit_id: Some(commit.to_string()),
        ..MergePullRequestOption::default()
    }
}
