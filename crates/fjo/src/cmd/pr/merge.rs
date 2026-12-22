//! `fjo pr merge` — one style enum, and the server's own reason when it says no.
//!
//! # One enum, not three booleans
//!
//! `gh` has `--merge`, `--squash` and `--rebase` as three independent booleans, and then has to
//! reject two of them together. Forgejo's API takes a single `Do` field whose value is one of
//! `merge`, `rebase`, `rebase-merge`, `squash`, `fast-forward-only`, `manually-merged` — so `-s`
//! takes that value directly and cannot express a contradiction. `--merge`, `--squash` and
//! `--rebase` are kept as aliases because the muscle memory is real, and they are `conflicts_with`
//! each other so the contradiction is still a usage error rather than a coin toss.
//!
//! `fast-forward-only` has no `gh` equivalent at all. It is the option for a repository that wants a
//! linear history with no merge commit and no rewriting, and it is worth knowing exists.
//!
//! # The refusal
//!
//! **Forgejo answers an un-mergeable pull request with HTTP 405** and a body explaining why: the
//! branch is behind, a required check has not passed, a review is missing, the pull request is a
//! draft. `tea`'s single worst bug is printing `failed to merge PR, is it still open?` for every one
//! of those.
//!
//! Nothing in this module is needed to avoid it any more. `forgejo_core`'s classifier splits a 405
//! on its body: an HTML page or an empty body really is a missing route and stays
//! `RouteNotFound`, while a 405 that carries words becomes `ErrorKind::StateConflict`, which names
//! the resource (`pull request 4212`) and prints the server's own reason. So the merge goes
//! through the typed client like every other call, and the reason survives because the taxonomy
//! has somewhere to put it.

use clap::Args as ClapArgs;
use forgejo_core::context::git::{Checkout, FetchSpec, GitCtx};
use forgejo_core::types::{AbbrevSha, CommitSha, RepoSlug};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{MergePullRequestOption, MergeStyle, PullRequest};

use super::common;
use crate::args::{PrSelector, known_enum};
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Merge a pull request.

Select a merge style with -s, including fast-forward-only. --merge, --rebase,
and --squash are also accepted. If merging is refused, the server's reason is shown.

-s manually-merged records a pull request whose change already reached the base
branch outside Forgejo; --commit names the commit that landed it. The repository
must allow it first: fjo raw repo edit --allow-manual-merge

  fjo pr merge
  fjo pr merge 42 --squash -d
  fjo pr merge -s fast-forward-only
  fjo pr merge --auto --squash
  fjo pr merge 42 -s manually-merged --commit \"$(git rev-parse origin/main)\"")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Merge style
    #[arg(short = 's', long, value_name = "STYLE", value_parser = known_enum::<MergeStyle>())]
    pub style: Option<MergeStyle>,

    /// Alias for `-s merge`
    #[arg(long, conflicts_with_all = ["style", "rebase", "squash", "rebase_merge", "fast_forward_only"])]
    pub merge: bool,
    /// Alias for `-s rebase`
    #[arg(long, conflicts_with_all = ["style", "squash", "rebase_merge", "fast_forward_only"])]
    pub rebase: bool,
    /// Alias for `-s squash`
    #[arg(long, conflicts_with_all = ["style", "rebase_merge", "fast_forward_only"])]
    pub squash: bool,
    /// Alias for `-s rebase-merge`
    #[arg(long, conflicts_with_all = ["style", "fast_forward_only"])]
    pub rebase_merge: bool,
    /// Alias for `-s fast-forward-only`
    #[arg(long, conflicts_with = "style")]
    pub fast_forward_only: bool,

    /// Merge as soon as every required check has passed
    #[arg(long)]
    pub auto: bool,

    /// Delete the head branch afterwards
    #[arg(short = 'd', long)]
    pub delete_branch: bool,

    /// Merge commit subject. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub subject: Option<String>,

    /// Merge commit body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// The commit on the base branch that already contains this pull request's changes
    /// (required with -s manually-merged)
    #[arg(value_parser = crate::args::refusing::<AbbrevSha>, long, value_name = "SHA")]
    pub commit: Option<AbbrevSha>,
}

/// What the merge request asks the server to do, resolved and checked before any request.
///
/// Two shapes, because Forgejo's handler has two paths (`routers/api/v1/repo/pull.go`,
/// `MergePullRequest`). A real merge is checked, can be scheduled with `--auto`, and deletes the
/// head branch itself with `-d` (retargeting pull requests stacked on it first). `manually-merged`
/// skips every check, records the pull request as merged by the commit in `MergeCommitID`, and
/// returns — before the auto-merge schedule and before the branch deletion and its retargeting,
/// reading neither the merge commit's subject nor its body (there is no merge commit to write
/// them on). So the commit lives only in that variant, and "when", the message and `-d` only in
/// the other: "manually merged with no commit", "squash with a commit", "manually merged once
/// checks pass", "manually merged with a subject" and "manually merged, deleting the head" cannot
/// be represented past this point.
///
/// `C` is the commit as far as it is known: an [`AbbrevSha`] as typed, then a [`CommitSha`]
/// after [`Strategy::expand`]. Only a `Strategy<CommitSha>` can become a request body, so an
/// abbreviated id can never be sent (see [`CommitSha`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Strategy<C = CommitSha> {
    /// The server merges, with this style.
    Merge { style: MergeStyle, when: When, message: Message, delete_head: bool },
    /// The change already landed on the base branch, in this commit; the server only records it.
    ManuallyMerged(C),
}

/// `--subject` and `--body`: the merge commit's message, when the server writes one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Message {
    subject: Option<String>,
    body: Option<String>,
}

/// When the server merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    Now,
    /// `--auto`: once every required check has passed.
    ChecksPass,
}

impl Strategy<AbbrevSha> {
    /// `-s` or its alias, `--commit`, `--auto`, `--subject` and `--body` as one value — or a
    /// usage error naming the fix.
    fn resolve(args: &Args) -> Result<Self> {
        match (style_of(args), &args.commit) {
            (MergeStyle::ManuallyMerged, _) if args.auto => Err(support::usage(
                "--auto does not apply to -s manually-merged: the change is already on the base \
                 branch, so there is nothing to wait for; drop --auto",
            )),
            (MergeStyle::ManuallyMerged, _) if args.subject.is_some() || args.body.is_some() => {
                Err(support::usage(
                    "--subject and --body do not apply to -s manually-merged: Forgejo writes no \
                     merge commit for it, so there is no message to set; drop them",
                ))
            }
            // fjo does not delete the branch in Forgejo's place: the server's own deletion also
            // retargets pull requests stacked on the head branch, and deleting it any other way
            // closes them.
            (MergeStyle::ManuallyMerged, _) if args.delete_branch => Err(support::usage(
                "-d does not apply to -s manually-merged: Forgejo deletes no branch on that \
                     path, and deleting it from here would close any pull request based on it; \
                     drop -d, retarget those, then delete the head branch yourself, with \
                     `git push REMOTE --delete BRANCH` for one",
            )),
            (MergeStyle::ManuallyMerged, Some(commit)) => Ok(Self::ManuallyMerged(commit.clone())),
            (MergeStyle::ManuallyMerged, None) => Err(support::usage(
                "-s manually-merged needs --commit: the commit on the base branch that already \
                 contains the change; `git rev-parse origin/BASE` prints it",
            )),
            (style, Some(_)) => Err(support::usage(format!(
                "--commit only applies to -s manually-merged, not -s {style}; drop --commit to \
                 merge with {style}"
            ))),
            (style, None) => Ok(Self::Merge {
                style,
                when: if args.auto { When::ChecksPass } else { When::Now },
                message: Message { subject: args.subject.clone(), body: args.body.clone() },
                delete_head: args.delete_branch,
            }),
        }
    }

    /// Replace the typed commit with the full id it names in `slug`.
    async fn expand(self, api: &forgejo_client::Api, slug: &RepoSlug) -> Result<Strategy> {
        match self {
            Self::Merge { style, when, message, delete_head } => {
                Ok(Strategy::Merge { style, when, message, delete_head })
            }
            Self::ManuallyMerged(typed) => {
                Ok(Strategy::ManuallyMerged(full_commit(api, slug, &typed).await?))
            }
        }
    }
}

/// Whether the only thing wrong with a manual merge is that it is to delete the head branch.
fn deletes_a_head_by_hand(args: &Args) -> bool {
    let otherwise = args.auto || args.subject.is_some() || args.body.is_some();
    args.delete_branch && !otherwise && style_of(args) == MergeStyle::ManuallyMerged
}

/// The command that deletes the head branch of `pr` on `host`: the
/// repository the branch is in, a fork's for a pull request from one, and the branch by name.
/// `None` when the pull request does not say, or has no branch.
fn delete_head_command(
    reach: &support::Reach<'_>,
    pr: &PullRequest,
    host: &str,
) -> Option<forgejo_core::error::render::Command> {
    let head = pr.head.as_ref()?;
    let slug: RepoSlug = head.repo.as_ref()?.full_name.parse().ok()?;
    let branch = forgejo_core::http::encode::seg(&head.r#ref).ok()?;
    if branch.is_empty() || head.r#ref.starts_with("refs/") {
        return None;
    }
    let path = format!("repos/{slug}/branches/{branch}");
    Some(reach.command("api -X DELETE").operand(&path).with_host(host))
}

/// The command that deletes the local branch `branch`, which git lets hold `;`, `&` and `$`.
fn delete_by_hand(branch: &str) -> String {
    format!("git branch -D {}", forgejo_core::dry_run::shell_word(branch))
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
async fn full_commit(
    api: &forgejo_client::Api,
    slug: &RepoSlug,
    typed: &AbbrevSha,
) -> Result<CommitSha> {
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

/// The request body for `strategy` and the remaining flags.
///
/// A manual merge sends only `Do` and `MergeCommitID`: Forgejo's manual path reads nothing else.
fn merge_body(strategy: &Strategy) -> MergePullRequestOption {
    match strategy {
        Strategy::Merge { style, when, message, delete_head } => MergePullRequestOption {
            r#do: style.clone(),
            merge_title_field: message.subject.clone(),
            merge_message_field: message.body.clone(),
            delete_branch_after_merge: Some(*delete_head),
            merge_when_checks_succeed: Some(*when == When::ChecksPass),
            ..MergePullRequestOption::default()
        },
        Strategy::ManuallyMerged(commit) => MergePullRequestOption {
            r#do: MergeStyle::ManuallyMerged,
            merge_commit_id: Some(commit.to_string()),
            ..MergePullRequestOption::default()
        },
    }
}

/// Say why Forgejo refused a manual merge's commit.
///
/// The id exists (it was just looked up), so a 409 on this path means one thing: the commit is not
/// on the base branch (`services/pull/merge_manual.go`). The server says so in a Go `error` it
/// encodes as `{}`, so the reason has to be supplied here.
fn explain_refused_commit(e: Error, strategy: &Strategy, pr: &PullRequest) -> Error {
    let Strategy::ManuallyMerged(commit) = strategy else { return e };
    if !matches!(e.kind(), ErrorKind::Conflict { .. }) {
        return e;
    }
    let base = pr.base.as_ref().map_or("the base branch", |b| b.r#ref.as_str());
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request {}", pr.number)),
        state: None,
        server_message: format!("commit {commit} is not on {base}"),
    })
    .with_ctx(*e.ctx)
}

/// The merge the flags ask for, resolved before the runtime exists, so a contradiction is refused
/// without a credential lookup or a request.
pub struct Requested(Strategy<AbbrevSha>);

impl Requested {
    /// Resolve the flags into one strategy, or a usage error naming the fix.
    pub fn check(globals: &GlobalOpts, args: &Args) -> Result<Self> {
        match Strategy::resolve(args) {
            Ok(strategy) => Ok(Self(strategy)),
            // How to delete that branch by hand takes the pull request to say.
            Err(refused) if deletes_a_head_by_hand(args) => {
                Err(crate::runtime::block_on_value(async {
                    let Ok(rt) = Runtime::new(globals) else { return refused };
                    let api = support::api(&rt);
                    let found = common::find(&rt, globals, &api, args.pr.as_ref()).await;
                    let host = rt.host().to_string();
                    match found.ok().and_then(|f| {
                        delete_head_command(&support::Reach::of(globals), &f.pr, &host)
                    }) {
                        Some(command) => refused.with_hint(format!("to delete it: `{command}`")),
                        None => refused,
                    }
                }))
            }
            Err(e) => Err(e),
        }
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    Requested(strategy): Requested,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    // Before the merge request: an unknown or ambiguous id is refused with nothing recorded.
    let strategy = strategy.expand(&api, &found.slug).await?;
    if let Strategy::ManuallyMerged(commit) = &strategy {
        rt.trace(&format!("MergeCommitID {commit}"));
    }

    // Said before the request, because the server's refusal for a draft is technically correct
    // and completely unhelpful ("Not mergeable") when the cause is a `WIP:` prefix the user
    // forgot about. Not for a manual merge: Forgejo skips every check on that path, the draft
    // one included, so there is no refusal to explain.
    if found.pr.draft && matches!(strategy, Strategy::Merge { .. }) {
        support::note(
            rt.term(),
            &format!(
                "#{} is a draft ({:?}). Mark it ready with `{}` before merging.",
                found.pr.number,
                found.pr.title,
                support::Reach::of(globals)
                    .command("pr ready")
                    .operand(&found.pr.number.to_string())
                    .with_repo(&found.slug)
            ),
        );
    }

    let body = merge_body(&strategy);
    api.repo()
        .merge_pull_request(&found.slug.owner, &found.slug.name, found.index(), &body)
        .await
        .map_err(|e| explain_refused_commit(e, &strategy, &found.pr))?;

    let number = found.pr.number;
    match &strategy {
        Strategy::Merge { style, when: When::ChecksPass, .. } => support::note(
            rt.term(),
            &format!("#{number} will be merged with {style} once its checks pass"),
        ),
        Strategy::Merge { style, when: When::Now, delete_head, .. } => {
            support::note(rt.term(), &format!("Merged #{number} with {style}"));
            if *delete_head {
                let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten();
                prune_local(rt.git(), rt.term(), &found, remote.as_deref());
            }
        }
        Strategy::ManuallyMerged(commit) => {
            support::note(rt.term(), &format!("Marked #{number} as merged by {commit}"));
        }
    }
    Ok(())
}

/// `-s`, or whichever alias was given, or `merge`.
///
/// `do` is a required field of the merge request, so something has to be sent; `merge` is the
/// value the API itself documents as the default.
pub(crate) fn style_of(args: &Args) -> MergeStyle {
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

/// After a merge with `-d`, tidy up locally too.
///
/// Best-effort: the merge is done, and failing the command because a
/// local checkout could not be switched away from would be reporting a failure for something
/// that succeeded. An AGit pull request has no head branch at all, so there is nothing to do.
///
/// The local branch is force-deleted (`-D`, since a squash or rebase leaves it "unmerged" as far
/// as git can tell) only when its tip is the pull request's head commit or an ancestor of it —
/// that is, when everything on it reached the server. The head commit is fetched from `remote`
/// (as `refs/pull/<n>/head`) when this clone does not have it. Commits made locally and never
/// pushed keep the branch, with a warning; so does a head commit that cannot be had to compare
/// against, with a warning that says so instead. Nothing is switched or deleted in either case.
fn prune_local(git: &dyn GitCtx, term: &Term, found: &common::Found, remote: Option<&str>) {
    let pr = &found.pr;
    // Only a head branch in this repository has a local namesake worth pruning. For a fork's
    // pull request (or AGit's, which has no branch), a local branch of the same name — `main`,
    // say — is somebody else's work that merely shares the name.
    if !common::head_in_repo(&found.slug, pr) {
        return;
    }
    let Some(head) = pr.head.as_ref() else { return };
    let branch = head.r#ref.as_str();
    let local = format!("refs/heads/{branch}");
    if !git.rev_exists(&local).unwrap_or(false) {
        return;
    }
    // Not a clone of this repository at all (no remote points at it) and without the head
    // commit: there is nothing to compare against, and the same-named branch here is most likely
    // unrelated. Leave it, and say nothing — advising `git branch -D` would be advising a guess.
    if remote.is_none() && !head_commit_available(git, pr, None) {
        return;
    }
    if !head_commit_available(git, pr, remote) {
        support::warn(&format!(
            "warning: kept local branch {branch}: could not fetch the pull request's head commit \
             to check it against; delete it with `{}` if nothing on it is unpushed",
            delete_by_hand(branch)
        ));
        return;
    }
    if !git.is_ancestor(&local, &head.sha).unwrap_or(false) {
        support::warn(&format!(
            "warning: kept local branch {branch}: it has commits that are not in the merged pull \
             request; delete it with `{}` once they are safe",
            delete_by_hand(branch)
        ));
        return;
    }

    if git.current_branch().ok().flatten().as_deref() == Some(branch) {
        // Switching away first, because git refuses to delete the branch you are on — and the base
        // branch is where the user wants to be after a merge anyway.
        let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
        let switched =
            !base.is_empty() && git.try_checkout(&Checkout::Rev(base.clone())).unwrap_or(false);
        if switched {
            support::note(term, &format!("switched to {base}"));
        } else {
            support::note(
                term,
                &format!("you are on {branch}, which was merged; switch away to delete it locally"),
            );
            return;
        }
    }
    if git.delete_branch(branch, true).unwrap_or(false) {
        support::note(term, &format!("deleted local branch {branch}"));
    }
}

/// Whether the pull request's head commit is in this clone, fetching it from `remote` first when
/// it is not. `<sha>^{commit}` rather than the bare id, because `rev-parse --verify` accepts any
/// well-formed full id without looking for the object.
fn head_commit_available(git: &dyn GitCtx, pr: &PullRequest, remote: Option<&str>) -> bool {
    let Some(sha) = pr.head.as_ref().map(|h| h.sha.as_str()).filter(|s| !s.is_empty()) else {
        return false;
    };
    let present = || git.rev_exists(&format!("{sha}^{{commit}}")).unwrap_or(false);
    if present() {
        return true;
    }
    let Some(remote) = remote else { return false };
    let pull_ref = format!("refs/pull/{}/head", pr.number.get());
    git.fetch(&FetchSpec::new(remote).with_refspec(pull_ref).quiet()).is_ok() && present()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::ErrorKind;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use support::testing;

    use super::*;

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

    /// Bug this prevents: advice that, pasted, runs what somebody called a branch.
    #[test]
    fn the_advised_branch_deletion_is_one_word_for_the_branch() {
        assert_eq!(delete_by_hand("fix/7"), "git branch -D fix/7");
        assert_eq!(delete_by_hand("x;reboot"), "git branch -D 'x;reboot'");
    }

    /// Bug this prevents: `--squash` being accepted and ignored, so a repository's history gains a
    /// merge commit somebody explicitly asked not to have.
    #[test]
    fn the_gh_shaped_aliases_all_map_onto_the_style_enum() {
        assert_eq!(style_of(&args(&["fjo", "--squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["fjo", "--rebase"])), MergeStyle::Rebase);
        assert_eq!(style_of(&args(&["fjo", "--merge"])), MergeStyle::Merge);
        assert_eq!(style_of(&args(&["fjo", "--rebase-merge"])), MergeStyle::RebaseMerge);
        assert_eq!(style_of(&args(&["fjo", "--fast-forward-only"])), MergeStyle::FastForwardOnly);
        // `-s` and the aliases agree, and `-s` wins when it is the one given.
        assert_eq!(style_of(&args(&["fjo", "-s", "squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["fjo"])), MergeStyle::Merge);
    }

    /// Two styles at once is a contradiction, and picking one silently would produce a history the
    /// user did not ask for.
    #[test]
    fn two_styles_at_once_are_refused() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["fjo", "--squash", "--rebase"][..],
            &["fjo", "--merge", "--squash"][..],
            &["fjo", "-s", "squash", "--rebase"][..],
            &["fjo", "--fast-forward-only", "--merge"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }

    /// Every style the API knows must be accepted by `-s`, or a spec bump leaves a value reachable
    /// through `fjo raw` and not through here.
    #[test]
    fn every_style_the_api_knows_is_accepted() {
        for style in MergeStyle::KNOWN {
            assert_eq!(style_of(&args(&["fjo", "-s", style])).as_str(), *style);
        }
        assert!(MergeStyle::KNOWN.contains(&"fast-forward-only"), "the one gh does not have");
    }

    /// **The headline test of this module.** `tea` answers every refusal with `failed to merge PR,
    /// is it still open?`, discarding the actual reason. Forgejo sends that reason in the body of
    /// a **405**, so this goes through the real request path — typed client, real classifier —
    /// and asserts the server's words reach the rendered error.
    ///
    /// This used to be a unit test of a local helper that read the 405 body itself, because the
    /// classifier mapped every 405 to `RouteNotFound`, which has nowhere to put a message. The
    /// classifier now splits on the body, so the helper is gone and the property is asserted where
    /// it actually has to hold.
    #[tokio::test]
    async fn a_refused_merge_carries_the_servers_own_reason() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::json(405, r#"{"message":"Please rebase your branch onto main first"}"#),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is a refusal");

        let rendered =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(rendered.contains("Please rebase your branch onto main first"), "{rendered}");
        // ...and it names what was refused, which `RouteNotFound` could not.
        assert!(rendered.contains("pull request 42"), "{rendered}");
        // Not a usage error: the user typed nothing wrong.
        assert_eq!(err.exit_code(), 1);
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{:?}", err.kind());
    }

    /// The other half of the split, and the reason the 405 arm is not simply "always a refusal":
    /// a 405 whose body is an HTML page from a reverse proxy carries no reason to relay, and
    /// really does mean this instance has no such route. Reporting it as a merge refusal would
    /// invent a cause.
    #[tokio::test]
    async fn a_405_with_no_message_is_reported_as_a_missing_route() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::new(405)
                .with_header("content-type", "text/html")
                .with_body("<html>405 Not Allowed</html>"),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is not a success");
        assert!(matches!(err.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", err.kind());
    }

    /// `--auto` and `-d` are independent, and both have to reach the wire under their Forgejo
    /// names — which are neither of the flag names.
    #[test]
    fn auto_and_delete_branch_use_the_apis_field_names() {
        let body = MergePullRequestOption {
            r#do: MergeStyle::Squash,
            delete_branch_after_merge: Some(true),
            merge_when_checks_succeed: Some(true),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["Do"], "squash", "the field is capitalised `Do` on the wire");
        assert_eq!(json["delete_branch_after_merge"], true);
        assert_eq!(json["merge_when_checks_succeed"], true);
    }

    #[test]
    fn a_subject_and_body_reach_the_merge_commit_fields() {
        let body = MergePullRequestOption {
            merge_title_field: Some("Merge the thing".to_owned()),
            merge_message_field: Some("because".to_owned()),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["MergeTitleField"], "Merge the thing");
        assert_eq!(json["MergeMessageField"], "because");
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// `Strategy::resolve` then, for a full `--commit`, the expansion that needs no request.
    fn resolved(a: &Args) -> Strategy {
        match Strategy::resolve(a).expect("valid") {
            Strategy::Merge { style, when, message, delete_head } => {
                Strategy::Merge { style, when, message, delete_head }
            }
            Strategy::ManuallyMerged(typed) => {
                Strategy::ManuallyMerged(typed.as_str().parse().expect("tests pass a full id here"))
            }
        }
    }

    /// Bug this prevents: `-s manually-merged` reaching the server with no `MergeCommitID`,
    /// which Forgejo refuses — the style was unusable from `fjo`.
    #[tokio::test]
    async fn manually_merged_sends_merge_commit_id() {
        let strategy = resolved(&args(&["fjo", "7", "-s", "manually-merged", "--commit", SHA]));
        assert_eq!(strategy, Strategy::ManuallyMerged(SHA.parse().expect("a full sha")));

        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            testing::empty(),
        ));
        testing::api_at(testing::EXAMPLE, t.clone())
            .repo()
            .merge_pull_request("them", "proj", 7, &merge_body(&strategy))
            .await
            .expect("the canned merge succeeds");
        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/pulls/7/merge");
        assert_eq!(sent["Do"], "manually-merged");
        assert_eq!(sent["MergeCommitID"], SHA);
    }

    /// Without a commit there is nothing for the server to record; refused locally, exit 2.
    #[test]
    fn manually_merged_without_commit_is_a_usage_error_and_sends_nothing() {
        let err =
            Strategy::resolve(&args(&["fjo", "-s", "manually-merged"])).expect_err("no commit");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--commit")), "{err:?}");
        assert_eq!(err.exit_code(), 2);
    }

    /// Bug this prevents: `--commit` silently ignored by a squash, so the user believes they
    /// recorded something they did not.
    #[test]
    fn commit_with_another_style_is_a_usage_error() {
        for words in [
            &["fjo", "--squash", "--commit", SHA][..],
            &["fjo", "-s", "rebase", "--commit", SHA][..],
            &["fjo", "--commit", SHA][..],
        ] {
            let err = Strategy::resolve(&args(words)).expect_err("a commit with no manual merge");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("manually-merged")),
                "{words:?}: {err:?}"
            );
        }
    }

    /// A branch name is refused by clap, before the runtime exists: Forgejo would resolve it to
    /// wherever the branch points now, which is not what a manual merge should record.
    #[test]
    fn a_branch_name_is_refused_as_a_commit_at_parse_time() {
        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let err = <Harness as clap::Parser>::try_parse_from([
            "fjo",
            "-s",
            "manually-merged",
            "--commit",
            "main",
        ])
        .expect_err("a branch is not a commit id");
        assert!(err.to_string().contains("git rev-parse"), "{err}");
    }

    /// Bug this prevents: `-s manually-merged --auto` printing "will be merged once its checks
    /// pass" about a pull request Forgejo had already recorded as merged — its manual path returns
    /// before the auto-merge schedule is ever consulted.
    #[test]
    fn auto_with_a_manual_merge_is_refused() {
        let err =
            Strategy::resolve(&args(&["fjo", "-s", "manually-merged", "--commit", SHA, "--auto"]))
                .expect_err("nothing to wait for");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--auto")), "{err:?}");
        assert_eq!(
            Strategy::resolve(&args(&["fjo", "--squash", "--auto"])).expect("a scheduled squash"),
            Strategy::Merge {
                style: MergeStyle::Squash,
                when: When::ChecksPass,
                message: Message::default(),
                delete_head: false,
            }
        );
    }

    /// A manual merge sends what Forgejo's manual path reads and nothing it would ignore.
    #[test]
    fn a_manual_merge_body_carries_no_flags_the_server_ignores() {
        let a = args(&["fjo", "-s", "manually-merged", "--commit", SHA]);
        let json = serde_json::to_value(merge_body(&resolved(&a))).expect("serialisable");
        assert_eq!(json["Do"], "manually-merged");
        for ignored in
            ["delete_branch_after_merge", "merge_when_checks_succeed", "merge_title_field"]
        {
            assert!(json.get(ignored).is_none_or(serde_json::Value::is_null), "{ignored}: {json}");
        }
    }

    #[test]
    fn an_ordinary_merge_sends_no_merge_commit_id() {
        let a = args(&["fjo", "--squash"]);
        let body = merge_body(&resolved(&a));
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["Do"], "squash");
        assert!(json.get("MergeCommitID").is_none_or(serde_json::Value::is_null), "{json}");
    }

    /// Bug this prevents: `--subject`/`--body` silently dropped by a manual merge, which writes
    /// no merge commit to put them on.
    #[test]
    fn a_message_with_a_manual_merge_is_refused() {
        for flag in ["--subject", "--body"] {
            let err = Strategy::resolve(&args(&[
                "fjo",
                "-s",
                "manually-merged",
                "--commit",
                SHA,
                flag,
                "x",
            ]))
            .expect_err("no merge commit to write it on");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--subject")),
                "{err:?}"
            );
        }
    }

    const COMMIT_ROUTE: &str = "/api/v1/repos/them/proj/git/commits/0123456";

    async fn expand_with(reply: Canned) -> (Result<Strategy>, Arc<FakeTransport>) {
        let t = Arc::new(testing::on(testing::transport(), "GET", COMMIT_ROUTE, reply));
        let api = testing::api_at(testing::EXAMPLE, t.clone());
        let a = args(&["fjo", "-s", "manually-merged", "--commit", "0123456"]);
        let strategy = Strategy::resolve(&a).expect("valid");
        (strategy.expand(&api, &RepoSlug::new("them", "proj")).await, t)
    }

    /// Bug this prevents: recording a manual merge under an abbreviated id. It is expanded
    /// through the server first.
    #[tokio::test]
    async fn an_abbreviated_commit_is_expanded_to_the_full_id_before_it_is_sent() {
        let (expanded, t) = expand_with(Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#))).await;
        assert_eq!(
            expanded.expect("resolved"),
            Strategy::ManuallyMerged(SHA.parse().expect("full"))
        );
        let call = &testing::calls(&t, "GET", COMMIT_ROUTE)[0];
        assert_eq!(call.query_param("stat"), Some("false"), "the cheap form");
    }

    /// Bug this prevents: a 40-digit `--commit` treated as full in a SHA-256 repository, where it
    /// is an abbreviation of a 64-digit id. Forty digits are resolved like any other.
    #[tokio::test]
    async fn forty_digits_are_resolved_too_and_may_name_a_sha256_commit() {
        let full = format!("{SHA}{}", "ab".repeat(12));
        let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
        let reply = Canned::json(200, format!(r#"{{"sha":"{full}"}}"#));
        let t = Arc::new(testing::on(testing::transport(), "GET", &route, reply));
        let api = testing::api_at(testing::EXAMPLE, t.clone());
        let a = args(&["fjo", "-s", "manually-merged", "--commit", SHA]);
        let slug = RepoSlug::new("them", "proj");
        let expanded = Strategy::resolve(&a).expect("valid").expand(&api, &slug).await;
        assert_eq!(
            expanded.expect("resolved"),
            Strategy::ManuallyMerged(full.parse().expect("64"))
        );
        assert_eq!(testing::calls(&t, "GET", &route).len(), 1);
    }

    /// Only a 500 reads as "possibly ambiguous". A gateway error is an outage, and keeps the
    /// classifier's own error and exit code rather than a usage error blaming the input.
    #[tokio::test]
    async fn a_gateway_error_during_expansion_is_not_called_ambiguous() {
        for status in [502, 503, 504] {
            let (expanded, _) =
                expand_with(Canned::json(status, r#"{"message":"bad gateway"}"#)).await;
            let err = expanded.expect_err("an outage");
            assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{status}: {err:?}");
            assert_ne!(err.exit_code(), 2, "{status}");
        }
    }

    /// An unknown id, an ambiguous one (Forgejo answers a 500), and an answer that is not the
    /// commit typed (a branch named like an id) are all refused, with nothing merged.
    #[tokio::test]
    async fn an_unknown_ambiguous_or_mismatched_commit_is_refused() {
        for (reply, says) in [
            (Canned::json(404, r#"{"message":"commit doesn't exist"}"#), "is not a commit"),
            (Canned::json(500, r#"{"message":"internal"}"#), "more than one commit"),
            (Canned::json(200, format!(r#"{{"sha":"{}"}}"#, "f".repeat(40))), "branch or tag"),
        ] {
            let (expanded, _) = expand_with(reply).await;
            let err = expanded.expect_err(says);
            assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains(says)), "{err:?}");
        }
    }

    /// Bug this prevents: `-d` on a manual merge deleting the head branch outside Forgejo's own
    /// post-merge path, which retargets pull requests stacked on that branch — deleted any other
    /// way, they are closed. Refused before any request, naming how to do it by hand.
    #[test]
    fn delete_branch_with_a_manual_merge_is_refused() {
        let err =
            Strategy::resolve(&args(&["fjo", "-s", "manually-merged", "--commit", SHA, "-d"]))
                .expect_err("no deletion on the manual path");
        assert_eq!(err.exit_code(), 2);
        let ErrorKind::Usage(m) = err.kind() else { panic!("{err:?}") };
        assert!(m.contains("git push REMOTE --delete BRANCH`"), "{m}");
        let Strategy::Merge { delete_head, .. } =
            Strategy::resolve(&args(&["fjo", "--squash", "-d"])).expect("a real merge")
        else {
            panic!("a real merge")
        };
        assert!(delete_head, "-d still reaches a real merge");
    }

    /// Bug this prevents: `fjo api -X DELETE repos/{owner}/{repo}/branches/<head>` advised, which
    /// deletes from whatever repository it is pasted in, and not from the fork the head is in.
    #[test]
    fn the_command_to_delete_a_head_names_its_repository_branch_and_host() {
        let pull =
            r#"{"number":7,"head":{"ref":"feat/a b","sha":"1","repo":{"full_name":"fork/proj"}}}"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/them/proj/pulls/7",
            Canned::json(200, pull),
        ));
        let argv =
            ["pr", "merge", "7", "-R", "them/proj", "-s", "manually-merged", "--commit", SHA, "-d"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let hint = err.ctx.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains(
                "fjo api -X DELETE repos/fork/proj/branches/feat%2Fa%20b --host forge.test"
            ),
            "{hint}"
        );
        assert!(fake.calls().iter().all(|c| c.method == *"GET"), "{:?}", fake.calls());
    }

    const HEAD_SHA: &str = "1111111111111111111111111111111111111111";

    /// A merged pull request whose head `topic` lives in `head_repo`, into `them/proj`.
    fn merged_from(head_repo: &str) -> common::Found {
        use forgejo_model::{PrBranchInfo, Repository};
        common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: PullRequest {
                number: forgejo_core::types::ids::IssueIndex::new(7),
                head: Some(PrBranchInfo {
                    r#ref: "topic".into(),
                    label: "topic".into(),
                    sha: HEAD_SHA.into(),
                    repo: Some(Repository { full_name: head_repo.into(), ..Repository::default() }),
                    ..PrBranchInfo::default()
                }),
                base: Some(PrBranchInfo { r#ref: "main".into(), ..PrBranchInfo::default() }),
                ..PullRequest::default()
            },
        }
    }

    fn merged_pr() -> common::Found {
        merged_from("them/proj")
    }

    fn deleted(git: &forgejo_core::context::git::FakeGit) -> bool {
        git.action_starting_with(&["branch", "-D", "topic"]).is_some()
    }

    /// The local branch goes when everything on it reached the server: its tip is the pull
    /// request's head commit, or an ancestor of it.
    #[test]
    fn a_local_branch_with_nothing_unpushed_is_deleted() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"))
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(deleted(&git), "{:?}", git.command_lines());
    }

    /// Bug this prevents: `pr merge -d` force-deleting a local branch that carried commits never
    /// pushed — they were in no merge, and `-D` threw them away.
    #[test]
    fn a_local_branch_with_unpushed_commits_is_kept() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_branch("topic")
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"));
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(!deleted(&git), "{:?}", git.command_lines());
        assert!(
            git.action_starting_with(&["checkout"]).is_none(),
            "nothing switched either: {:?}",
            git.command_lines()
        );
    }

    /// Bug this prevents: a head commit this clone never fetched read as "the branch has unpushed
    /// commits". It is fetched as the pull ref first; when it still cannot be had, the branch is
    /// kept without deleting anything, and the warning says the check could not be made.
    #[test]
    fn a_head_commit_missing_locally_is_fetched_before_judging() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(
            git.action_starting_with(&["fetch"])
                .is_some_and(|a| a.line().contains("refs/pull/7/head")),
            "{:?}",
            git.command_lines()
        );
        assert!(!deleted(&git), "not verified, so kept: {:?}", git.command_lines());

        assert!(!head_commit_available(&git, &merged_pr().pr, None), "no remote to fetch from");
    }

    /// Bug this prevents: `pr merge -d` on a fork's pull request force-deleting the local branch
    /// that merely shares the head's name — `main`, typically — which is not the head at all.
    #[test]
    fn a_forks_head_never_touches_a_local_branch_of_the_same_name() {
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"))
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_from("alice/proj"), Some("origin"));
        assert!(git.actions().is_empty(), "nothing even looked at: {:?}", git.command_lines());
    }

    /// A 500 on a full id is the server failing, not an ambiguous abbreviation.
    #[tokio::test]
    async fn a_500_on_a_full_id_keeps_the_server_error() {
        let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
        let t = Arc::new(testing::on(
            testing::transport(),
            "GET",
            &route,
            Canned::json(500, r#"{"message":"internal"}"#),
        ));
        let api = testing::api_at(testing::EXAMPLE, t);
        let a = args(&["fjo", "-s", "manually-merged", "--commit", SHA]);
        let slug = RepoSlug::new("them", "proj");
        let err = Strategy::resolve(&a).expect("valid").expand(&api, &slug).await.expect_err("500");
        assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{err:?}");
        assert_eq!(err.exit_code(), 7);
    }

    /// Bug this prevents: in a checkout that is not a clone of this repository, `pr merge -d`
    /// warning about a same-named local branch and suggesting `git branch -D` for it. With no
    /// remote and no head commit there is nothing to judge by, so nothing is said or done.
    #[test]
    fn outside_a_clone_of_the_repository_the_branch_is_left_quietly() {
        let git = forgejo_core::context::git::FakeGit::repo().with_rev("refs/heads/topic");
        prune_local(&git, &testing::term(), &merged_pr(), None);
        assert!(!deleted(&git), "{:?}", git.command_lines());
        assert!(git.action_starting_with(&["fetch"]).is_none(), "{:?}", git.command_lines());
    }
}
