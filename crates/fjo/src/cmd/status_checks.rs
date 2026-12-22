//! A commit's status checks: read, rendered, and turned into an exit code.
//!
//! Shared by `fjo pr checks` (the checks on a pull request's head) and `fjo commit status` (the
//! checks on any commit), so the two cannot disagree about what "passed" means, how the table
//! looks, or which exit code a script sees. Everything here is about a [`CombinedStatus`]; what
//! it was asked about travels as a [`CheckSubject`].
//!
//! # The exit-code contract
//!
//! `gh pr checks` exits **0** when everything passed, **1** when something failed, and **8** when
//! checks are still running. That third code is the whole reason the command is scriptable:
//!
//! ```sh
//! fjo pr checks; case $? in 0) merge;; 8) sleep 60;; *) investigate;; esac
//! ```
//!
//! | exit | when | how |
//! | --- | --- | --- |
//! | 0 | every check passed (`success`, `skipped`, `warning`), or none reported | `Ok(())`, with a `no checks` note on a terminal |
//! | 1 | at least one check is `failure` or `error`, or a check the base branch requires is `warning`, which Forgejo does not merge on; a failure outranks a pending sibling | [`ErrorKind::ChecksFailed`] |
//! | 8 | nothing failed and at least one check is pending or queued, or one the base branch requires has not reported | [`ErrorKind::ChecksPending`] |
//!
//! `--json` gets the same exit code; its stdout is the [`CombinedStatus`] document alone.
//!
//! Both errors go through the taxonomy rather than around it: exit codes come from
//! [`ErrorKind::exit_code`] and from nowhere else, so the one table cannot drift from
//! `docs/output.md`. `ChecksPending` renders "nothing has failed — the checks simply have not
//! finished", with the still-running check names as facts. `ChecksFailed` used to be the last
//! `std::process::exit` in the tree, for want of a variant: `ChecksPending` is deliberately *not*
//! a flavour of "checks failed", and every other exit-1 variant would print advice about
//! something that did not happen — `Conflict` and `StateConflict` announce a server refusal that
//! never came, and `RunFailed` points at `fjo run view <run>`, which is wrong for any check
//! posted through the commit-status API by external CI. `ChecksFailed` adds no prose the table
//! did not already print; its whole job is that the exit code comes from
//! [`ErrorKind::exit_code`] like every other status, where a test can observe it without
//! spawning a process.
//!
//! # A commit with no CI at all
//!
//! There is a standing complaint that fetching a pull request's status errors out on repositories
//! with no CI. `GET /repos/{owner}/{repo}/commits/{sha}/status` on such a commit answers with an
//! object whose `state` is the empty string and whose `statuses` list is empty — which is not an
//! error, and must not be reported as a decode failure or as "checks failed". Here it is reported as
//! *no checks*, with exit 0, because a repository that runs no CI has not failed anything.
//!
//! # Using it
//!
//! A leaf resolves its subject to a commit and calls [`show`], which reads, prints and exits. One
//! that has read the checks itself (`pr checks --watch`) calls [`present`]. A view that only
//! summarises (`pr status`) calls [`combined`] and [`Reading::summary`].

use std::io::Write;
use std::ops::ControlFlow;

use forgejo_client::Api;
use forgejo_core::config::Instance;
use forgejo_core::error::{CheckSubject, FailedCheck};
use forgejo_core::types::{CommitSha, RepoRef, RepoSlug};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{Branch, CombinedStatus, CommitStatus, CommitStatusState};

use crate::cmd::protection::glob::Matcher;
use crate::cmd::run_ref::parse_run_url;
use crate::cmd::support::poll::Observation;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit};
use crate::output::Term;
use crate::output::table::Table;
use crate::runtime::Runtime;

/// Statuses asked for per page.
const STATUSES_PAGE_SIZE: i32 = 50;

/// What the checks add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    None,
    Passed,
    Pending,
    Failed,
}

impl Verdict {
    /// The word a table and a `checks` field say it in.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Passed => "passed",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }
}

/// How one check counts towards the summary line.
///
/// The same reading [`Reading::verdict`] uses, so the line can never disagree with the exit code:
/// `failure`/`error` failed, `pending` or empty (queued) is pending, `skipped` is skipped, and
/// everything else — `success`, `warning`, and any state a newer server invents — passed, unless
/// the base branch requires the check ([`Reading::checks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tally {
    Passed,
    Failed,
    Pending,
    Skipped,
}

/// How one check counts. An empty status is Forgejo's "queued but not started", so it is pending.
fn tally(check: &CommitStatus) -> Tally {
    match &check.status {
        CommitStatusState::Failure | CommitStatusState::Error => Tally::Failed,
        CommitStatusState::Pending => Tally::Pending,
        CommitStatusState::Unknown(s) if s.is_empty() => Tally::Pending,
        // Forgejo posts it for a skipped Actions job; its specification leaves the word out.
        CommitStatusState::Unknown(s) if s == "skipped" => Tally::Skipped,
        _ => Tally::Passed,
    }
}

/// The combined status of `sha`, treating "this repository has no CI" as an empty result.
///
/// Forgejo's own 404 on the status endpoint means the *commit* is not known to the instance — which happens for
/// an AGit pull request whose commits have been garbage-collected, and for a fork whose objects were
/// never mirrored. Neither is a check failure, so both come back as an empty status rather than as an
/// error the user cannot act on. A caller that needs the commit to exist checks that first, and asks
/// [`known`].
///
/// Every page of `statuses` is read: the route pages them, and a verdict over the first page alone
/// passes a commit whose failed check is on the second. The walk ends once the route's
/// `x-total-count` statuses were read, else on a page with nothing new. The body's `total_count`
/// is the size of the page it came with, so it cannot end the walk; when more than one page held
/// statuses, its `state` and `total_count` are recomputed over all of them ([`combined_state`]).
pub async fn combined(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<CombinedStatus> {
    read(api, slug, sha, Unknown::HasNoChecks).await
}

/// [`combined`] of a commit the server has, where a 404 is an error: "no checks" would be a green
/// answer to a question nobody answered.
pub async fn known(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<CombinedStatus> {
    read(api, slug, sha, Unknown::IsAnError).await
}

/// What a commit is that the status route answers with a 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unknown {
    HasNoChecks,
    IsAnError,
}

async fn read(
    api: &Api,
    slug: &RepoSlug,
    sha: &CommitSha,
    unknown: Unknown,
) -> Result<CombinedStatus> {
    let mut first: Option<CombinedStatus> = None;
    let mut statuses: Vec<CommitStatus> = Vec::new();
    let mut pages = 0_u32;
    let walked = support::envelope(
        None,
        async |page| {
            let query = forgejo_client::query::RepoGetCombinedStatusByRefQuery::default()
                .with_limit(STATUSES_PAGE_SIZE)
                .with_page(page);
            let (mut got, info) =
                api.combined_status_page(&slug.owner, &slug.name, sha.as_str(), &query).await?;
            let items = std::mem::take(&mut got.statuses);
            first.get_or_insert(got);
            let total = info.total_count.and_then(|n| i64::try_from(n).ok()).unwrap_or(i64::MAX);
            Ok((items, total))
        },
        |items| {
            let before = statuses.len();
            for item in items {
                if !statuses.iter().any(|s| s.id == item.id) {
                    statuses.push(item);
                }
            }
            if statuses.len() == before {
                return ControlFlow::Break(());
            }
            pages += 1;
            ControlFlow::Continue(())
        },
    )
    .await;
    let none = || CombinedStatus { sha: sha.to_string(), ..CombinedStatus::default() };
    match walked {
        Ok(_) => Ok(match first {
            Some(mut status) => {
                if status.sha.is_empty() {
                    // A commit with no CI is answered with a zero-valued document.
                    status.sha = sha.to_string();
                }
                status.statuses = statuses;
                if pages > 1 {
                    if let Some(state) = combined_state(&status) {
                        status.state = state;
                    }
                    status.total_count = i64::try_from(status.statuses.len()).unwrap_or(i64::MAX);
                }
                status
            }
            None => none(),
        }),
        // Only on the first page: a 404 on a later one must not throw away what was read.
        Err(e) if unknown == Unknown::HasNoChecks && first.is_none() && e.answered_not_found() => {
            Ok(none())
        }
        Err(e) => Err(e),
    }
}

/// The combined state of statuses read over several pages, by the precedence Forgejo combines one
/// page's with, so the answer does not depend on how many pages the statuses took: `failure`,
/// which an `error` is reported as, then `warning`, `pending` (Forgejo's empty "queued" state too,
/// as [`tally`] reads it), `success`, `skipped`. `None` with no statuses.
fn combined_state(status: &CombinedStatus) -> Option<CommitStatusState> {
    let strongest = status.statuses.iter().map(|c| &c.status).min_by_key(|s| precedence(s))?;
    Some(match strongest {
        CommitStatusState::Error => CommitStatusState::Failure,
        CommitStatusState::Unknown(s) if s.is_empty() => CommitStatusState::Pending,
        other => other.clone(),
    })
}

/// How strongly one state colours the combined one, strongest first. A state this build does
/// not know ranks last.
fn precedence(state: &CommitStatusState) -> u8 {
    match state {
        CommitStatusState::Error | CommitStatusState::Failure => 0,
        CommitStatusState::Warning => 1,
        CommitStatusState::Pending => 2,
        CommitStatusState::Unknown(s) if s.is_empty() => 2,
        CommitStatusState::Success => 3,
        CommitStatusState::Unknown(s) if s == "skipped" => 4,
        _ => 5,
    }
}

/// The checks a branch protection rule wants before a merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Required {
    /// No rule, or one that asks for none.
    #[default]
    Nothing,
    /// The checks these contexts, or globs, stand for, each of them at least once. With no
    /// context Forgejo wants every check that reports to pass, and at least one to report.
    Contexts(Vec<String>),
}

impl Required {
    /// What `branch`'s protection asks of the checks.
    pub fn of(branch: &Branch) -> Self {
        if branch.enable_status_check {
            Self::Contexts(branch.status_check_contexts.clone())
        } else {
            Self::Nothing
        }
    }

    /// The contexts Forgejo can read, with what each matches. It leaves out the others, and with
    /// none left it looks at every status.
    fn globs(&self) -> Vec<(&str, Matcher)> {
        let Self::Contexts(contexts) = self else { return Vec::new() };
        contexts.iter().filter_map(|c| Some((c.as_str(), Matcher::of_context(c)?))).collect()
    }
}

/// A required check no status was posted for: it blocks the merge like a pending one, but no
/// status says so.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unreported {
    /// The required context or glob; empty for "any check at all".
    context: String,
    why: &'static str,
}

impl Unreported {
    fn named(&self) -> String {
        if self.context.is_empty() {
            self.why.to_owned()
        } else {
            format!("{} ({})", self.context, self.why)
        }
    }

    /// The row `--required` lists it as.
    fn row(self) -> CommitStatus {
        CommitStatus {
            context: self.context,
            description: self.why.to_owned(),
            status: CommitStatusState::Pending,
            ..CommitStatus::default()
        }
    }
}

/// Which checks a leaf shows and judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    /// Those the base branch requires, a missing one as a pending row.
    Required,
}

/// A commit's checks, read against what its base branch requires: the one place that says what
/// each check counts as and what they add up to.
#[derive(Debug, Clone)]
pub struct Reading {
    status: CombinedStatus,
    /// Which of `status.statuses` are required, by position.
    required: Vec<bool>,
    unreported: Vec<Unreported>,
}

impl Reading {
    pub fn new(status: CombinedStatus, required: &Required, scope: Scope) -> Self {
        let globs = required.globs();
        let every = *required != Required::Nothing && globs.is_empty();
        let matches = |glob: &Matcher, s: &CommitStatus| glob.overlaps(&Matcher::name(&s.context));
        let wanted = status
            .statuses
            .iter()
            .map(|s| every || globs.iter().any(|(_, glob)| matches(glob, s)))
            .collect();
        let mut unreported: Vec<_> = globs
            .iter()
            .filter(|(_, glob)| !status.statuses.iter().any(|s| matches(glob, s)))
            .map(|(context, _)| Unreported {
                context: (*context).to_owned(),
                why: "required, not reported yet",
            })
            .collect();
        // Looking at every status, Forgejo wants the strongest of them to be a success: none, or
        // only skipped ones, is not. A skipped check passes the context that names it.
        if every && status.statuses.is_empty() {
            unreported.push(Unreported {
                context: String::new(),
                why: "any check (one is required, none has reported yet)",
            });
        } else if every && status.statuses.iter().all(|s| tally(s) == Tally::Skipped) {
            unreported.push(Unreported {
                context: String::new(),
                why: "any check (one has to pass, all were skipped)",
            });
        }
        let reading = Self { status, required: wanted, unreported };
        match scope {
            Scope::All => reading,
            Scope::Required => reading.only_required(),
        }
    }

    /// The required checks alone, as a document whose `state` and `total_count` are about those.
    fn only_required(mut self) -> Self {
        let mut required = self.required.iter();
        self.status.statuses.retain(|_| required.next() == Some(&true));
        self.required = vec![true; self.status.statuses.len()];
        for missing in std::mem::take(&mut self.unreported) {
            self.status.statuses.push(missing.row());
            self.required.push(true);
        }
        self.status.state = match self.verdict() {
            // Nothing stands in the way of a merge.
            Verdict::None | Verdict::Passed => CommitStatusState::Success,
            Verdict::Pending => CommitStatusState::Pending,
            Verdict::Failed => CommitStatusState::Failure,
        };
        self.status.total_count = i64::try_from(self.status.statuses.len()).unwrap_or(i64::MAX);
        self
    }

    /// Each check with how it counts. A required one passes only as a success or, where a context
    /// names it, skipped: Forgejo refuses the merge on a `warning`, and on a state it does not
    /// know.
    fn checks(&self) -> impl Iterator<Item = (&CommitStatus, Tally)> {
        self.status.statuses.iter().zip(&self.required).map(|(check, required)| {
            let counts = match tally(check) {
                Tally::Passed if *required && check.status != CommitStatusState::Success => {
                    Tally::Failed
                }
                counts => counts,
            };
            (check, counts)
        })
    }

    fn count(&self, counts: Tally) -> usize {
        self.checks().filter(|(_, t)| *t == counts).count()
    }

    /// Decide from the individual statuses, not from `state`.
    ///
    /// `CombinedStatus.state` is one value, and on a repository with no CI it is the empty
    /// string, which no enum arm means. Reading the statuses list is unambiguous: any failure is
    /// `Failed` (it outranks a pending sibling, because waiting for a run that already failed is
    /// a wasted loop), any pending or missing required one is `Pending`, nothing there is `None`,
    /// otherwise `Passed`.
    pub fn verdict(&self) -> Verdict {
        if self.count(Tally::Failed) > 0 {
            Verdict::Failed
        } else if self.count(Tally::Pending) > 0 || !self.unreported.is_empty() {
            Verdict::Pending
        } else if self.status.statuses.is_empty() {
            Verdict::None
        } else {
            Verdict::Passed
        }
    }

    /// The checks that failed, with their own URLs — what `ChecksFailed` prints.
    fn failed(&self) -> Vec<FailedCheck> {
        self.checks()
            .filter(|(_, t)| *t == Tally::Failed)
            .map(|(c, _)| FailedCheck::new(display_name(c), Some(c.target_url.clone())))
            .collect()
    }

    /// The checks still to come, by name — what `ChecksPending` prints under `still running`.
    pub fn pending(&self) -> Vec<String> {
        self.checks()
            .filter(|(_, t)| *t == Tally::Pending)
            .map(|(c, _)| display_name(c))
            .chain(self.unreported.iter().map(Unreported::named))
            .collect()
    }

    /// Each check and its state, as [`changes`](support::poll::changes) compares them.
    pub fn observations(&self) -> Vec<Observation<String>> {
        self.status
            .statuses
            .iter()
            .map(|c| Observation {
                key: display_name(c),
                name: display_name(c),
                outcome: state_word(c),
            })
            .collect()
    }

    /// The checks in a few words, for a summary view: `all 5 passed`, `2 of 5 still running`,
    /// `1 of 5 failed`, `none configured`, `1 required not reported yet`.
    pub fn summary(&self) -> String {
        let total = self.status.statuses.len();
        match self.verdict() {
            Verdict::None => "none configured".to_owned(),
            Verdict::Passed => format!("all {total} passed"),
            Verdict::Failed => format!("{} of {total} failed", self.count(Tally::Failed)),
            Verdict::Pending => {
                let running = self.count(Tally::Pending);
                let running = (running > 0).then(|| format!("{running} of {total} still running"));
                let missing = self.unreported.iter().map(Unreported::named);
                running.into_iter().chain(missing).collect::<Vec<_>>().join(", ")
            }
        }
    }
}

/// Where a set of checks lives and what it was asked about: everything [`show`], [`report`] and
/// [`finish`] need besides the status itself.
#[derive(Debug, Clone)]
pub struct Checked<'a> {
    /// The instance the command talks to: a run on any other is not one `fjo ci` can follow,
    /// and the hint and the advice name it with `--host`.
    pub host: &'a Instance,
    /// The repository the commit lives in.
    pub slug: &'a RepoSlug,
    /// The commit whose checks these are.
    pub sha: &'a CommitSha,
    /// What the user asked about; the error's headline and advice name it.
    pub subject: CheckSubject,
}

impl Checked<'_> {
    /// The repository on its instance, as the hint and the advice name it: `--host <saved name>
    /// -R owner/name`, always, so either reaches these checks from wherever it is pasted.
    fn repo(&self) -> RepoRef {
        RepoRef { host: Some(self.host.key().into()), slug: self.slug.clone() }
    }
}

/// The whole read-print-exit path of a checks leaf: fetch the combined status of `at.sha`, print
/// it (the document under `--json`, the table, summary and hint otherwise), and turn the
/// [`Verdict`] into the exit-code contract the module docs describe.
pub async fn show(rt: &Runtime, emit: &mut Emit, api: &Api, at: Checked<'_>) -> Result<()> {
    let status = match at.subject {
        CheckSubject::Commit { .. } => known(api, at.slug, at.sha).await?,
        CheckSubject::PullRequest { .. } => combined(api, at.slug, at.sha).await?,
    };
    present(rt, emit, &Reading::new(status, &Required::Nothing, Scope::All), at)
}

/// [`show`], of checks that were read already.
pub fn present(rt: &Runtime, emit: &mut Emit, checks: &Reading, at: Checked<'_>) -> Result<()> {
    print(rt, emit, checks, &at)?;
    finish(checks, &at.repo(), at.subject)
}

/// What [`present`] prints, for a caller with a result of its own.
pub fn print(rt: &Runtime, emit: &mut Emit, checks: &Reading, at: &Checked<'_>) -> Result<()> {
    print_checks(emit, checks, at, &mut crate::output::stderr())?;
    if checks.verdict() == Verdict::None && !emit.machine() {
        support::empty_note(rt.term(), "checks");
    }
    Ok(())
}

/// What a checks leaf prints: the selected document alone, or the table with its summary and hint,
/// which go to `stderr` when stdout is not a terminal ([`report`]).
fn print_checks(
    emit: &mut Emit,
    checks: &Reading,
    at: &Checked<'_>,
    stderr: &mut impl Write,
) -> Result<()> {
    if emit.machine() {
        return emit.json(&checks.status);
    }
    let (out, err) = report(checks, emit.term(), at);
    emit.text(&out)?;
    stderr.write_all(err.as_bytes())?;
    stderr.flush()?;
    Ok(())
}

/// What a checks leaf prints for a human, as `(stdout, stderr)`: the table, the summary line and
/// the `next:` hint.
///
/// The summary and the hint are human output only: under `--json` the command emits the combined
/// status alone, so a script parsing it sees exactly the document it always did.
///
/// Where the summary and hint go depends on the layout, the same switch that makes the table TSV:
/// on a terminal they follow the table on stdout; piped, stdout stays pure TSV (`fjo pr checks |
/// cut -f2` keeps working, as it does with `gh`) and they go to stderr instead, which an agent
/// capturing both streams still reads.
fn report(checks: &Reading, term: &Term, at: &Checked<'_>) -> (String, String) {
    let mut out = table(&checks.status, term);
    let footer = footer(checks, at);
    if term.tty {
        out.push_str(&footer);
        (out, String::new())
    } else {
        // No blank separator line on stderr: there is no table above it to set the summary off from.
        (out, footer.trim_start_matches('\n').to_owned())
    }
}

/// Turn a verdict into this command's result.
///
/// Pending is an `Err(ChecksPending)`, which exits 8 through
/// [`forgejo_core::ErrorKind::exit_code`] like every other status in the tool, and carries the
/// names of the checks still running so the message can say what is being waited on.
///
/// Failed is an `Err(ChecksFailed)`, which exits 1 the same way, and carries the checks that
/// failed with their own `target_url`s — the only remedy a status check can offer, since anything
/// holding a token can post one and there is no run id to point at.
///
/// Neither arm prints anything itself. The table rendered directly above already names every
/// check; the error's job is that the exit code comes from the one table in
/// [`forgejo_core::ErrorKind::exit_code`], where a unit test can read it without spawning a
/// process.
fn finish(checks: &Reading, repo: &RepoRef, subject: CheckSubject) -> Result<()> {
    let repo = Some(repo.clone());
    match checks.verdict() {
        // Nothing to wait for and nothing broken.
        Verdict::None | Verdict::Passed => Ok(()),
        Verdict::Pending => {
            Err(Error::new(ErrorKind::ChecksPending { repo, subject, pending: checks.pending() }))
        }
        Verdict::Failed => {
            Err(Error::new(ErrorKind::ChecksFailed { repo, subject, failed: checks.failed() }))
        }
    }
}

/// The checks as a table, one row per check, or nothing at all when no check reported (an empty
/// table reads as a truncated one).
fn table(status: &CombinedStatus, term: &Term) -> String {
    if status.statuses.is_empty() {
        return String::new();
    }
    let mut t = Table::new(term);
    t.headers(["CHECK", "STATE", "AGE", "DETAILS"]);
    for check in &status.statuses {
        t.row([
            display_name(check),
            support::render::state_cell(term, state_word(check)),
            support::render::ago(check.updated_at.as_ref(), Blank::Empty),
            details(check),
        ]);
    }
    t.render_to_string()
}

/// Where to read more about a check, or else what its poster says of it: a required check that has
/// not reported has no page.
fn details(check: &CommitStatus) -> String {
    let said = !check.context.trim().is_empty() && check.target_url.is_empty();
    if said { check.description.clone() } else { check.target_url.clone() }
}

/// Whether a check is a Forgejo Actions run of `slug` on `host` — the only kind `fjo ci` can
/// follow.
///
/// Parsed with the same function `RunRef` uses, so the checks view and `ci` cannot disagree about
/// which URLs are runs. A run of a *different* repository (a fork's, or a reusable workflow
/// elsewhere) is not this commit's CI as `fjo ci` sees it, and neither is a run of
/// the same `owner/name` on another instance, which `fjo ci` would look up here as some other
/// run.
fn is_own_actions_run(check: &CommitStatus, host: &Instance, slug: &RepoSlug) -> bool {
    parse_run_url(&check.target_url)
        .and_then(|u| u.on(host).ok())
        .is_some_and(|u| u.slug.same_repo(slug))
}

/// What the human view prints after the table: the summary line and, when `fjo ci` can help,
/// one `next:` line pointing it at the subject's [`CheckSubject::ci_target`].
///
/// On a terminal this follows the table on stdout; piped, [`report`] sends it to stderr so
/// stdout stays pure TSV. Printed before [`finish`] turns the verdict into an error, so a pending
/// or failed run still shows it. Empty when there are no checks, which keeps that path's output
/// as it was.
///
/// The hint is only for checks posted by this repository's Actions. A failure from external CI
/// has nothing `fjo ci logs` could print, and pointing at it would send someone to an empty page.
fn footer(checks: &Reading, at: &Checked<'_>) -> String {
    if checks.status.statuses.is_empty() {
        return String::new();
    }
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    let mut pending = checks.unreported.len();
    let (mut actions_failed, mut actions_pending) = (false, false);
    for (check, t) in checks.checks() {
        match t {
            Tally::Passed => passed += 1,
            Tally::Failed => failed += 1,
            Tally::Pending => pending += 1,
            Tally::Skipped => skipped += 1,
        }
        let own = is_own_actions_run(check, at.host, at.slug);
        actions_failed |= own && t == Tally::Failed;
        actions_pending |= own && t == Tally::Pending;
    }
    let mut out =
        format!("\n{passed} passed, {failed} failed, {pending} pending, {skipped} skipped\n");
    let verb = if actions_failed {
        "logs"
    } else if actions_pending {
        "watch"
    } else {
        return out;
    };
    // `--host`, as saved, and `-R`, always, as the `ChecksFailed`/`ChecksPending` advice under
    // it names them: one rule for both, and a command that reaches these checks from
    // wherever it is pasted.
    let next = forgejo_core::error::render::ci_command(
        verb,
        Some(at.subject.ci_target()),
        None,
        Some(&at.host.to_string()),
        Some(at.slug),
    );
    out.push_str(&format!("next: {next}\n"));
    out
}

/// The check's name, which is `context` — `description` is prose about the run.
fn display_name(check: &CommitStatus) -> String {
    if check.context.trim().is_empty() { check.description.clone() } else { check.context.clone() }
}

/// The state as a word `render::state_cell` colours.
fn state_word(check: &CommitStatus) -> String {
    match tally(check) {
        // An empty status is Forgejo's "queued but not started", and printing nothing there makes
        // the row look truncated.
        Tally::Pending => CommitStatusState::Pending.to_string(),
        Tally::Passed | Tally::Failed | Tally::Skipped => check.status.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    fn check(context: &str, state: &str) -> CommitStatus {
        CommitStatus {
            context: context.to_owned(),
            status: CommitStatusState::from(state),
            target_url: format!("https://ci.example.org/{context}"),
            ..CommitStatus::default()
        }
    }

    /// The checks with nothing required.
    fn all(status: &CombinedStatus) -> Reading {
        Reading::new(status.clone(), &Required::Nothing, Scope::All)
    }

    fn verdict(status: &CombinedStatus) -> Verdict {
        all(status).verdict()
    }

    fn summary(status: &CombinedStatus) -> String {
        all(status).summary()
    }

    fn status(checks: Vec<CommitStatus>) -> CombinedStatus {
        CombinedStatus {
            sha: "deadbeef".to_owned(),
            total_count: checks.len() as i64,
            statuses: checks,
            ..CombinedStatus::default()
        }
    }

    /// Bug this prevents: a commit with more statuses than one page exiting 0 because the
    /// failed check was on page 2. Every page is read before the verdict.
    #[tokio::test]
    async fn every_page_of_statuses_is_read() {
        use crate::cmd::support::testing as t;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            let page = c.query_param("page").and_then(|p| p.parse::<u32>().ok()).unwrap_or(1);
            // Forgejo's body counts the page it came with, not the collection; a page past the end
            // is empty.
            let body = match page {
                1 => r#"[{"id":1,"context":"build","status":"success"}]"#,
                2 => r#"[{"id":2,"context":"lint","status":"failure"}]"#,
                _ => "[]",
            };
            let count = u32::from(page <= 2);
            forgejo_core::http::transport::Canned::json(
                200,
                format!(
                    r#"{{"sha":"{id}","state":"success","total_count":{count},"statuses":{body}}}"#
                ),
            )
        }));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 2, "{got:?}");
        assert_eq!(verdict(&got), Verdict::Failed);
        assert_eq!((got.state, got.total_count), (CommitStatusState::Failure, 2), "--json agrees");
        assert_eq!(t::calls(&fake, "GET", &path).len(), 3, "until an empty page");
    }

    /// Bug this prevents: every commit costing two requests, the second only to find an empty
    /// page. The route's `x-total-count` says when every status was read.
    #[tokio::test]
    async fn the_total_ends_the_walk_without_an_empty_page() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let body = format!(
            r#"{{"sha":"{sha}","state":"success","statuses":[{{"id":1,"status":"success"}},{{"id":2,"status":"success"}}]}}"#
        );
        let fake = std::sync::Arc::new(t::on(
            t::transport(),
            "GET",
            &path,
            Canned::json(200, body).with_header("x-total-count", "2"),
        ));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 2);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 1);
    }

    /// Bug this prevents: a 404 on page 2 read as "this commit has no checks", throwing away the
    /// failure page 1 held and exiting 0.
    #[tokio::test]
    async fn a_404_after_the_first_page_is_an_error_not_no_checks() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            match c.query_param("page") {
                Some("1") | None => Canned::json(
                    200,
                    format!(
                        r#"{{"sha":"{id}","statuses":[{{"id":1,"context":"ci","status":"failure"}}]}}"#
                    ),
                ),
                Some(_) => Canned::json(404, r#"{"message":"not found"}"#),
            }
        }));
        let api = t::api_at(t::EXAMPLE, fake);
        assert!(combined(&api, &RepoSlug::new("them", "proj"), &sha).await.is_err());
    }

    /// Bug this prevents: "no checks", exit 0, when something before Forgejo answered with a page of
    /// its own. Forgejo's own 404 says that it does not have the commit.
    #[tokio::test]
    async fn only_forgejos_own_404_means_no_checks() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        for (answer, none) in [
            (Canned::json(404, r#"{"message":"not found"}"#), true),
            (Canned::html(404, "<html>404</html>"), false),
        ] {
            let fake = std::sync::Arc::new(t::on(t::transport(), "GET", &path, answer));
            let api = t::api_at(t::EXAMPLE, fake);
            let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await;
            assert_eq!(got.is_ok(), none, "{got:?}");
        }
    }

    /// Several pages combine by Forgejo's precedence, with the empty "queued" state as pending, so
    /// `--json state` agrees with the exit code and with what one page would have said.
    #[test]
    fn several_pages_combine_by_forgejo_precedence() {
        let state = |checks: Vec<CommitStatus>| combined_state(&status(checks));
        assert_eq!(
            state(vec![check("a", "success"), check("b", "")]),
            Some(CommitStatusState::Pending)
        );
        assert_eq!(
            state(vec![check("a", "warning"), check("b", "success")]),
            Some(CommitStatusState::Warning)
        );
        assert_eq!(
            state(vec![check("a", "skipped"), check("b", "skipped")]),
            Some(CommitStatusState::from("skipped"))
        );
        assert_eq!(
            state(vec![check("a", "failure"), check("b", "error")]),
            Some(CommitStatusState::Failure)
        );
        assert_eq!(state(Vec::new()), None);
    }

    /// A commit with no CI, which Forgejo answers with a zero-valued document, still names its
    /// commit, and costs one request: an empty page ends the walk.
    #[tokio::test]
    async fn an_empty_answer_keeps_the_sha_and_ends_the_walk() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let settings = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = std::sync::Arc::new(t::on(
            settings,
            "GET",
            &path,
            Canned::json(200, r#"{"sha":"","state":"","total_count":0,"statuses":[]}"#),
        ));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.sha, sha.to_string());
        assert_eq!(verdict(&got), Verdict::None);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 1);
    }

    /// **The exit-code test.** `gh pr checks` exits 8 while checks are running, and every wrapper
    /// script written against `gh` branches on it. This asserts the whole path end to end —
    /// verdict, error variant, and the code `crate::exit` would produce from it — because the
    /// value scripts depend on is the *process status*, not the enum.
    #[test]
    fn pending_checks_map_to_exit_eight() {
        let pending = status(vec![check("build", "pending"), check("test", "success")]);
        assert_eq!(verdict(&pending), Verdict::Pending);

        let err =
            finish(&all(&pending), &repo(), pr42()).expect_err("pending checks are not a success");
        assert_eq!(err.exit_code(), 8, "gh's code for `still running`");

        let ErrorKind::ChecksPending { repo: named, subject, pending } = err.kind() else {
            panic!("pending checks must not be reported as a rate limit: {:?}", err.kind())
        };
        assert_eq!(named.as_ref(), Some(&repo()));
        assert_eq!(subject, &pr42());
        // Only the ones actually still running: naming a check that already passed would send
        // someone looking at the wrong job.
        assert_eq!(pending, &["build"]);

        // A failure outranks a pending sibling: waiting for a run that already failed is a loop
        // that will never go green.
        let mixed = status(vec![check("build", "pending"), check("test", "failure")]);
        assert_eq!(verdict(&mixed), Verdict::Failed);
    }

    /// The bug this exists to prevent, now that a variant exists: a failed check leaving through
    /// `std::process::exit`, where the exit code is a second source of truth for
    /// `ErrorKind::exit_code`'s table and no unit test can see it at all. The names and URLs the
    /// error carries are the ones the table printed, so the two cannot disagree.
    #[test]
    fn a_green_run_is_success_and_a_red_one_is_exit_one() {
        assert_eq!(verdict(&status(vec![check("build", "success")])), Verdict::Passed);
        let red = status(vec![check("build", "success"), check("test", "error")]);
        assert_eq!(verdict(&red), Verdict::Failed);

        let err = finish(&all(&red), &repo(), pr42()).unwrap_err();
        assert_eq!(err.exit_code(), 1, "gh exits 1 for a failed check");
        let ErrorKind::ChecksFailed { repo: named, subject, failed } = &*err.kind else {
            panic!("a failed check must be ChecksFailed, not {:?}", err.kind())
        };
        assert_eq!(named.as_ref(), Some(&repo()));
        assert_eq!(subject, &pr42());
        // Only the ones that actually failed: naming a check that passed sends someone to the
        // wrong job, exactly as it would for `ChecksPending`.
        assert_eq!(failed.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["test"]);
    }

    /// Bug this prevents — the one there is an open upstream complaint about. A repository with no CI
    /// answers with an empty `statuses` list and an empty `state`, and reading `state` would produce
    /// either a decode error or a bogus "pending" that never resolves. It is exit 0: nothing failed.
    #[test]
    fn a_pull_request_with_no_ci_is_not_a_failure_and_not_pending() {
        let none = status(Vec::new());
        assert_eq!(verdict(&none), Verdict::None);
        let slug = repo();
        assert!(finish(&all(&none), &slug, pr42()).is_ok(), "no checks must exit 0");
        assert!(
            finish(&all(&status(vec![check("build", "success")])), &slug, pr42()).is_ok(),
            "and neither is a green run"
        );
        assert_eq!(table(&none, &Term::tty(80)), "", "and print no empty table");
        assert_eq!(summary(&none), "none configured");
    }

    /// A queued check arrives with an *empty* state rather than `pending`. Rendering that as a blank
    /// cell makes the row look truncated, and counting it as passed would be wrong.
    #[test]
    fn an_empty_state_is_treated_and_shown_as_pending() {
        let queued = status(vec![check("build", "")]);
        assert_eq!(verdict(&queued), Verdict::Pending);
        assert_eq!(state_word(&check("build", "")), "pending");
    }

    fn requiring(contexts: &[&str]) -> Required {
        Required::Contexts(contexts.iter().map(|c| (*c).to_owned()).collect())
    }

    #[test]
    fn a_required_check_no_status_was_posted_for_is_named() {
        let of = |contexts: &[&str], reported: &[&str]| {
            let status = status(reported.iter().map(|c| check(c, "success")).collect());
            let read = Reading::new(status, &requiring(contexts), Scope::All);
            assert_eq!(read.verdict() == Verdict::Pending, !read.pending().is_empty());
            read.pending().join(", ")
        };
        assert_eq!(of(&["ci/build"], &["ci/lint"]), "ci/build (required, not reported yet)");
        assert_eq!(of(&["ci/*", "docs"], &["ci/a/b"]), "docs (required, not reported yet)");
        assert_eq!(of(&["ci/build"], &["ci/build", "ci/lint"]), "");
        // No context, or none that can be read: whatever reports has to pass, and something must.
        for contexts in [&[][..], &["ci["]] {
            let any = "any check (one is required, none has reported yet)";
            assert_eq!(of(contexts, &[]), any);
            assert_eq!(of(contexts, &["ci/lint"]), "");
        }
        assert_eq!(verdict(&status(Vec::new())), Verdict::None);
    }

    /// Bug this prevents: `pr checks && pr merge` going on with a required check that Forgejo
    /// will not merge on, as its `warning` is no failure of a check nothing requires.
    #[test]
    fn a_required_check_passes_only_as_forgejo_lets_it() {
        let of = |contexts: &[&str], checks: &[(&str, &str)]| {
            let status = status(checks.iter().map(|(c, s)| check(c, s)).collect());
            let read = |scope| Reading::new(status.clone(), &requiring(contexts), scope).verdict();
            assert_eq!(read(Scope::All), read(Scope::Required), "{contexts:?} {checks:?}");
            read(Scope::All)
        };
        for (state, verdict) in [
            ("success", Verdict::Passed),
            ("skipped", Verdict::Passed),
            ("warning", Verdict::Failed),
            ("error", Verdict::Failed),
            ("new-state", Verdict::Failed),
            ("", Verdict::Pending),
        ] {
            assert_eq!(of(&["ci/*"], &[("ci/build", state)]), verdict, "{state:?}");
        }
        // Looking at every status, Forgejo needs one success among them.
        assert_eq!(of(&["ci["], &[("a", "skipped")]), Verdict::Pending);
        assert_eq!(of(&["ci["], &[("a", "skipped"), ("b", "success")]), Verdict::Passed);
        assert_eq!(of(&[], &[("a", "success"), ("b", "warning")]), Verdict::Failed);
    }

    /// Bug this prevents: a script reading `--required --json` seeing the state of checks nothing
    /// requires, or no sign of the required one that is missing.
    #[test]
    fn only_the_required_checks_are_a_document_of_their_own() {
        let mut all = status(vec![check("lint", "failure"), check("ci/build", "success")]);
        all.state = CommitStatusState::Failure;
        let read = Reading::new(all.clone(), &requiring(&["ci/*"]), Scope::Required);
        assert_eq!((read.verdict(), read.status.total_count), (Verdict::Passed, 1));
        assert_eq!(read.status.state, CommitStatusState::Success);
        assert_eq!(read.status.statuses[0].context, "ci/build");

        let read = Reading::new(all, &requiring(&["ci/*", "docs"]), Scope::Required);
        assert_eq!(read.pending(), ["docs"]);
        assert_eq!(read.status.state, CommitStatusState::Pending);
        let row = &read.status.statuses[1];
        assert_eq!((row.context.as_str(), &row.status), ("docs", &CommitStatusState::Pending));
        assert_eq!(read.summary(), "1 of 2 still running");
        insta::assert_snapshot!(table(&read.status, &Term::tty(90)));
    }

    #[test]
    fn check_table_snapshots_for_a_terminal_and_a_pipe() {
        let s = status(vec![
            check("build", "success"),
            check("test", "failure"),
            check("lint", "pending"),
        ]);
        let mut report = String::from("== tty\n");
        report.push_str(&table(&s, &Term::tty(90)));
        report.push_str("== piped\n");
        report.push_str(&table(&s, &Term::piped()));
        insta::assert_snapshot!(report);
    }

    #[test]
    fn the_summary_line_counts_what_matters() {
        assert_eq!(
            summary(&status(vec![check("a", "success"), check("b", "success")])),
            "all 2 passed"
        );
        assert_eq!(
            summary(&status(vec![check("a", "success"), check("b", "pending")])),
            "1 of 2 still running"
        );
        assert_eq!(
            summary(&status(vec![check("a", "failure"), check("b", "success")])),
            "1 of 2 failed"
        );
    }

    /// The name column is `context`, not `description`: `description` is prose about the run
    /// ("Build finished in 4m") and makes a useless column header value.
    #[test]
    fn the_name_column_is_the_check_context() {
        let mut c = check("build / linux", "success");
        c.description = "finished in 4m".to_owned();
        assert_eq!(display_name(&c), "build / linux");
        // ...unless there is no context at all, in which case anything beats an empty cell.
        c.context = String::new();
        assert_eq!(display_name(&c), "finished in 4m");
    }

    /// A check posted by this repository's own Actions for a job of run number `run` — with the
    /// path-only `target_url` Forgejo 16.0.5 really posts
    /// (`/owner/name/actions/runs/<run number>/jobs/<job position>`, measured). The fixture used
    /// to carry a full URL, which no Actions status has, and so hid that the parser required a
    /// scheme and recognised no real check.
    fn actions(context: &str, state: &str, run: i64) -> CommitStatus {
        CommitStatus {
            target_url: format!("/them/proj/actions/runs/{run}/jobs/0"),
            ..check(context, state)
        }
    }

    fn pr42() -> CheckSubject {
        CheckSubject::PullRequest { index: "42".into() }
    }

    fn sha() -> CommitSha {
        SHA.parse().expect("a full id")
    }

    fn on_main() -> CheckSubject {
        CheckSubject::Commit { rev: "main".into(), sha: sha() }
    }

    /// `f` given the checks of `subject` in `them/proj` on [`host`].
    fn about<T>(subject: CheckSubject, f: impl FnOnce(&Checked<'_>) -> T) -> T {
        let (host, slug, sha) = (host(), RepoSlug::new("them", "proj"), sha());
        f(&Checked { host: &host, slug: &slug, sha: &sha, subject })
    }

    /// `them/proj` on [`host`], as `finish` is handed it.
    fn repo() -> RepoRef {
        RepoRef { host: Some(host().key().into()), slug: RepoSlug::new("them", "proj") }
    }

    /// The instance the pull request is on.
    fn host() -> Instance {
        Instance::alone("forgejo.example.org").expect("a host")
    }

    /// The human view exactly as `pr checks` writes it to a terminal (no colour): stdout, and
    /// stderr, which must stay empty there.
    fn human(s: &CombinedStatus) -> String {
        let (out, err) = streams(s, &Term::tty(120));
        assert_eq!(err, "", "on a terminal the summary and hint belong on stdout");
        out
    }

    /// `(stdout, stderr)` of the human path under `term`, for pull request 42 of `them/proj`.
    fn streams(s: &CombinedStatus, term: &Term) -> (String, String) {
        about(pr42(), |at| report(&all(s), term, at))
    }

    /// Bug this prevents: `fjo pr checks | cut -f2` choking on a summary line that is not TSV.
    /// Piped, stdout is exactly the table it was before the summary existed, and the summary and
    /// hint move to stderr, where an agent capturing both streams still finds them.
    #[test]
    fn piped_stdout_stays_pure_tsv_and_the_footer_goes_to_stderr() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "failure", 6442),
            check("lint", "pending"),
        ]);
        let (out, err) = streams(&s, &Term::piped());
        assert_eq!(
            out,
            table(&s, &Term::piped()),
            "stdout must be the pre-change TSV, byte for byte"
        );
        assert!(
            out.lines().all(|l| l.split('\t').count() == 4),
            "every stdout line is a row: {out:?}"
        );
        insta::assert_snapshot!(format!("== stdout\n{out}== stderr\n{err}"));
    }

    /// Piped with nothing to hint at: the summary alone, still on stderr.
    #[test]
    fn piped_all_green_puts_only_the_summary_on_stderr() {
        let s = status(vec![check("lint", "success")]);
        let (out, err) = streams(&s, &Term::piped());
        assert_eq!(out, table(&s, &Term::piped()));
        assert_eq!(err, "1 passed, 0 failed, 0 pending, 0 skipped\n");
    }

    /// A failed Actions job is something `fjo ci logs` can print, so the output says so — on
    /// stdout, after the table, where an agent reading the result will see it.
    #[test]
    fn a_failed_actions_check_points_at_ci_logs() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "failure", 6442),
            check("external", "pending"),
            check("docs", "skipped"),
        ]);
        insta::assert_snapshot!(human(&s));
    }

    #[test]
    fn a_pending_actions_check_points_at_ci_watch() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "pending", 6442),
            actions("ci / queued", "", 6443),
        ]);
        insta::assert_snapshot!(human(&s));
    }

    /// Bug this prevents: `next: fjo ci logs 42` for a failure posted by external CI, which has
    /// no Actions run — `fjo ci logs` would find nothing failed and the hint would be a dead end.
    /// The same goes for a run URL of some *other* repository.
    #[test]
    fn an_external_failure_gets_a_summary_but_no_hint() {
        let mut elsewhere = actions("fork / test", "failure", 7);
        elsewhere.target_url = "https://forgejo.example.org/someone/fork/actions/runs/7".to_owned();
        let s = status(vec![check("jenkins", "failure"), elsewhere, check("lint", "success")]);
        let out = human(&s);
        assert!(!out.contains("next:"), "external CI has nothing for fjo ci to show: {out}");
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: a failed run of `them/proj` on another instance read as a run of this
    /// pull request's `them/proj`, and a `next: fjo ci logs` hint that would look its id up
    /// here, where it is some other run. A full URL on this instance is still this one's run.
    #[test]
    fn a_run_on_another_instance_is_not_this_pull_requests_ci() {
        for (url, own) in [
            ("https://other.example/them/proj/actions/runs/7", false),
            ("//other.example/them/proj/actions/runs/7", false),
            ("https://forgejo.example.org:3000/them/proj/actions/runs/7", false),
            ("https://FORGEJO.example.org:443/them/proj/actions/runs/7", true),
            ("/them/proj/actions/runs/7", true),
        ] {
            let mut c = actions("ci / test", "failure", 7);
            c.target_url = url.to_owned();
            assert_eq!(
                is_own_actions_run(&c, &host(), &RepoSlug::new("them", "proj")),
                own,
                "{url}"
            );
            let out = human(&status(vec![c]));
            assert_eq!(out.contains("next: fjo ci logs 42"), own, "{url}: {out}");
        }
    }

    #[test]
    fn an_all_green_run_gets_a_summary_and_no_hint() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            check("lint", "success"),
            check("style", "warning"),
        ]);
        let out = human(&s);
        assert!(!out.contains("next:"));
        insta::assert_snapshot!(out);
    }

    /// A failure outranks a pending sibling, as it does in [`verdict`]: watching a run whose
    /// sibling already failed is a wait that ends red. The hint carries `-R` with the host, as
    /// saved, or it reaches whichever host the place it is pasted in does.
    #[test]
    fn logs_outranks_watch_and_the_hint_carries_the_repo() {
        let s = status(vec![actions("a", "pending", 1), actions("b", "error", 2)]);
        let out = human(&s);
        assert!(
            out.ends_with("next: fjo ci logs 42 --host forgejo.example.org -R them/proj\n"),
            "{out}"
        );
    }

    /// Bug this prevents: inside the checkout, `next: fjo ci logs 42` above a failure whose
    /// advice says `fjo ci logs 42 --host forgejo.example.org -R them/proj` — two rules for one
    /// command, and the bare one reaches whichever repository the place it is pasted in names.
    /// The `next:` line always carries `--host` and `-R`, as the advice under it does.
    #[test]
    fn the_hint_and_the_failure_under_it_name_the_same_command() {
        let s = status(vec![actions("ci / test", "failure", 6442)]);
        let out = human(&s);
        let next = out.lines().find_map(|l| l.strip_prefix("next: ")).expect("a next: line");
        assert_eq!(next, "fjo ci logs 42 --host forgejo.example.org -R them/proj");
        let err = finish(&all(&s), &repo(), pr42()).unwrap_err();
        let advice =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(advice.lines().any(|l| l.trim() == next), "{advice}");
    }

    /// `--json` is a contract with scripts: the summary line and the hint are human output, and
    /// the machine output is the selected document and nothing else, on either stream.
    #[test]
    fn json_output_carries_no_summary_and_no_hint() {
        let s = status(vec![actions("ci / test", "failure", 6442), check("lint", "pending")]);
        let fields = support::FieldTable::Model(forgejo_client::fields::FIELDS_COMBINED_STATUS);
        let globals = support::testing::json_globals("state,statuses");
        for term in [Term::piped(), Term::tty(120)] {
            let mut stderr = Vec::new();
            let text = support::testing::emitted(&globals, fields, &term, |emit| {
                about(pr42(), |at| print_checks(emit, &all(&s), at, &mut stderr))
            });
            assert!(stderr.is_empty(), "--json writes no summary or hint to stderr either");
            let document: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(document, serde_json::json!({"state": s.state, "statuses": s.statuses}));
        }
    }

    /// No checks keeps printing nothing on stdout: the "no checks" note is stderr's job.
    #[test]
    fn no_checks_prints_no_summary() {
        assert_eq!(human(&status(Vec::new())), "");
        assert_eq!(streams(&status(Vec::new()), &Term::piped()), (String::new(), String::new()));
    }

    /// Bug this prevents: `fjo commit status main` pending, and the advice telling the reader to
    /// run `fjo pr checks main` (a branch's pull request, maybe none) or to enable an automatic
    /// merge of a pull request that does not exist.
    #[test]
    fn commit_subject_advises_commit_status_not_pr_checks() {
        let pending = status(vec![check("build", "pending")]);
        let err = finish(&all(&pending), &repo(), on_main()).expect_err("pending");
        assert_eq!(err.exit_code(), 8);
        let text =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(text.contains("checks are pending on commit main"), "{text}");
        assert!(
            text.contains("fjo commit status main --host forgejo.example.org -R them/proj"),
            "{text}"
        );
        assert!(!text.contains("--auto") && !text.contains("fjo pr"), "{text}");
    }

    /// Bug this prevents: `next: fjo ci logs main` for a commit asked about as `main`, which
    /// `fjo ci` reads as the branch's open pull request — a different commit. A commit's hint
    /// names the commit.
    #[test]
    fn a_commit_hint_names_the_commit_not_the_branch() {
        let s = status(vec![actions("ci / test", "failure", 6442)]);
        let (out, _) = about(on_main(), |at| report(&all(&s), &Term::tty(120), at));
        assert!(
            out.ends_with(&format!(
                "next: fjo ci logs {SHA} --host forgejo.example.org -R them/proj\n"
            )),
            "{out}"
        );
    }
}
