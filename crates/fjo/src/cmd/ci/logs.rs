//! `fjo ci logs` — the logs of a target's failed jobs, across every run of the commit.
//!
//! The command an agent reaches for after `fjo ci` says something is red, so its default is the
//! answer to "why": only the jobs that failed, each under a header naming its workflow, run and
//! job. `--job` matches a name across *every* run's jobs, and because a push typically starts
//! several workflows that each have a `build`, an ambiguous name is refused with the candidates
//! labelled by workflow rather than guessed.

use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_core::types::{RepoRef, RepoSlug};
use forgejo_model::{ActionRun, ActionRunJob};
use futures::{StreamExt, TryStreamExt};

use super::target::{self, Resolved};
use super::view::{self, RunView};
use super::{FollowUp, LogsArgs, no_runs, repo_flag, select};
use crate::args::{ActionsOutcome, Verdict};
use crate::cmd::run::{LOG_CONCURRENCY, Part, concat_logs, fetch_logs};
use crate::cmd::run_ref::{JobRef, pick_job};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// A job, with the run it belongs to.
pub(crate) type Picked<'a> = (&'a ActionRun, ActionRunJob);

pub(super) async fn run(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &LogsArgs,
) -> Result<()> {
    crate::cmd::workflow::note_other_directory(args.workflow.as_deref());
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, false, args.workflow.as_deref());
    if selected.is_empty() {
        no_runs(api, &resolved, &runs, args.workflow.as_deref()).await?;
        return emit.nothing();
    }
    let picked = pick(api, &resolved.slug, &selected, args.all, args.job.as_ref()).await?;
    if picked.is_empty() {
        let repo = repo_flag(&resolved, globals, FollowUp::Run);
        support::warn(&nothing_to_print(&resolved, &selected, args.all, repo.as_ref()));
        let advice = repo_flag(&resolved, globals, FollowUp::Ci);
        emit.nothing()?;
        return view::verdict(&resolved, &bare(&selected), advice, args.workflow.as_deref());
    }
    let wanted: Vec<&ActionRunJob> = picked.iter().map(|(_, j)| j).collect();
    let logs = fetch_logs(api, &resolved.slug, &wanted, Part::Whole, args.shape).await?;
    emit.text(&assemble(&picked, &logs))
}

fn bare<'a>(selected: &[&'a ActionRun]) -> Vec<RunView<'a>> {
    selected.iter().map(|r| RunView::bare(r)).collect()
}

/// Every log there is under its header: `==> ci.yml / build (run 6442, job 11) <==`.
///
/// Always headed, even for one job: the header is the only place the output says which
/// workflow and run the log came from, and with several workflows per push that is not obvious.
pub(crate) fn assemble(picked: &[Picked<'_>], logs: &[Option<String>]) -> String {
    concat_logs(picked.iter().zip(logs).filter_map(|((run, job), text)| {
        let header =
            format!("==> {} / {} (run {}, job {}) <==", run.workflow_id, job.name, run.id, job.id);
        Some((Some(header), text.as_deref()?))
    }))
}

/// The jobs whose logs to print, in run order then job order.
///
/// Jobs are fetched for the failed runs only by default — a green run cannot hold a failed job —
/// and for every selected run with `--all` or `--job`, whose answer can be anywhere.
pub(crate) async fn pick<'a>(
    api: &Api,
    slug: &RepoSlug,
    selected: &[&'a ActionRun],
    all: bool,
    job: Option<&JobRef>,
) -> Result<Vec<Picked<'a>>> {
    let scope: Vec<&ActionRun> = if all || job.is_some() {
        selected.to_vec()
    } else {
        selected.iter().copied().filter(|r| r.verdict() == Verdict::Failed).collect()
    };
    let searched = scope.len();
    // Bound outside the closure: a borrow of `api`, and a temporary of it would be dropped
    // before the futures the stream holds are polled.
    let runs = api.run();
    let jobs: Vec<Vec<ActionRunJob>> =
        futures::stream::iter(scope.iter().map(|r| runs.jobs(&slug.owner, &slug.name, r.id.get())))
            .buffered(LOG_CONCURRENCY)
            .try_collect()
            .await?;
    let mut pairs: Vec<Picked<'a>> = scope
        .into_iter()
        .zip(jobs)
        .flat_map(|(run, jobs)| jobs.into_iter().map(move |j| (run, j)))
        .collect();
    match job {
        Some(r) => Ok(vec![pick_job(&pairs, searched, job_of, describe, r)?.clone()]),
        None if all => Ok(pairs),
        None => {
            pairs.retain(|(_, j)| j.run_status().is_failure());
            Ok(pairs)
        }
    }
}

fn job_of<'x>(p: &'x Picked<'_>) -> &'x ActionRunJob {
    &p.1
}

/// A `--job` candidate, labelled with its workflow so two `build` jobs can be told apart.
fn describe(p: &Picked<'_>) -> String {
    format!("{} / {} (id {})", p.0.workflow_id, p.1.name, p.1.id)
}

/// Why there is nothing to print. The exit code is [`view::verdict`]'s, so a run that failed
/// without a failed job (cancelled before any job ran) still exits 1, and a pending one 8.
///
/// The `fjo run view` it names always carries `--host` and carries `-R repo` when
/// [`repo_flag`] gives one, so it runs as printed from wherever the user is.
pub(super) fn nothing_to_print(
    resolved: &Resolved,
    selected: &[&ActionRun],
    all: bool,
    repo: Option<&RepoRef>,
) -> String {
    let sha = resolved.sha.short();
    let count = |s: Verdict| selected.iter().filter(|r| r.verdict() == s).count();
    if all {
        format!("the runs for {sha} have no jobs yet")
    } else if let Some(r) = selected.iter().find(|r| r.verdict() == Verdict::Failed) {
        let view = forgejo_core::error::render::command(
            &format!("run view {}", r.id),
            Some(&resolved.host.to_string()),
            repo.map(|r| &r.slug),
        );
        format!(
            "{} (run {}) ended {} but no job in it failed; `{view}` shows why",
            r.workflow_id, r.id, r.status
        )
    } else if count(Verdict::Pending) > 0 {
        format!(
            "nothing has failed for {sha} yet; {} run(s) still running",
            count(Verdict::Pending)
        )
    } else {
        format!("no job failed for {sha}; --all prints every job")
    }
}
