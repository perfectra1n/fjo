//! `run logs`: the plain-text log of each job.

use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{JobId, RunId};
use forgejo_model::ActionRunJob;
use futures::{StreamExt, TryStreamExt};

use super::follow::{Follow, Followed};
use super::log_shape::{LogShape, shape};
use super::pick::{Pickable, run_or_pick};
use super::view::{chosen_job, fetch_view};
use super::wait::Wait;
use super::{LOG_CONCURRENCY, LogsArgs};
use crate::args::{ActionsOutcome, RunStatus};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn logs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &LogsArgs,
) -> Result<()> {
    let (here, given) = &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Any).await?;
    let (run, jobs) = fetch_view(api, here, given).await?;
    let only = chosen_job(here, &jobs, given, args.job.as_ref())?;
    if args.follow {
        let follow = Follow { run: run.id, only, timestamps: args.shape.timestamps };
        let mut wait = Wait::start(api, here, args.interval, args.timeout)?;
        return match follow.print(emit, &mut wait, Some(jobs)).await? {
            Followed::Done(None) => Ok(()),
            Followed::Done(Some(no_log)) => Err(no_log),
            Followed::TimedOut(failed) => Err(follow.still_pending(&wait, failed)),
        };
    }
    let pick = Pick { only, failed: args.failed, shape: args.shape };
    print_logs(emit, api, here, run.id, &jobs, pick).await
}

/// Which jobs' logs to print, and how much of each.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pick {
    /// Only this job: `--job`, or a pasted job URL.
    pub(super) only: Option<JobId>,
    /// Only the jobs that failed, and of each the steps that failed: `--failed`, `--log-failed`.
    pub(super) failed: bool,
    pub(super) shape: LogShape,
}

/// Concatenate the per-job plaintext logs.
///
/// The run-level endpoint answers with a **zip**, which is useless on a terminal and cannot be
/// grepped. Walking the jobs and fetching each one's `text/plain` log costs one request per job
/// and produces something you can pipe into `grep -n`, which is the whole reason a porcelain
/// command exists here rather than `fjo raw repo get-action-run-logs`.
pub(super) async fn print_logs(
    emit: &mut Emit,
    api: &Api,
    here: &RepoContext,
    run: RunId,
    jobs: &[ActionRunJob],
    pick: Pick,
) -> Result<()> {
    let Pick { only, failed, shape } = pick;
    let wanted = logged_jobs(jobs, only, failed);
    if wanted.is_empty() {
        let why = match (only, failed) {
            (Some(id), true) => format!("job {id} did not fail"),
            (Some(id), false) => format!("this run has no job {id}"),
            (None, true) => "no job in this run failed".to_owned(),
            (None, false) => "this run has no jobs yet".to_owned(),
        };
        let list = here.command_with("run jobs", &[&run.to_string()]);
        return Err(support::usage(format!("{why}; `{list}` lists the jobs and their ids")));
    }

    let part = if failed { Part::FailedSteps } else { Part::Whole };
    let logs = fetch_logs(api, &here.slug, &wanted, part, shape).await?;

    // A header per job, because a concatenation with no separators is unreadable once a run has
    // three jobs — and none for a run of one job, where it would only be noise above the log.
    let headed = jobs.len() > 1;
    let sections = wanted
        .iter()
        .zip(&logs)
        .filter_map(|(job, text)| Some((headed.then(|| job_header(job)), text.as_deref()?)));
    emit.text(&concat_logs(sections))
}

/// The jobs whose logs `run logs` prints: `only` that one, and with `failed_only` just the ones
/// that ended badly — by the same rule that makes the run itself a failure.
pub(super) fn logged_jobs(
    jobs: &[ActionRunJob],
    only: Option<JobId>,
    failed_only: bool,
) -> Vec<&ActionRunJob> {
    jobs.iter()
        .filter(|j| only.is_none_or(|id| j.id == id))
        .filter(|j| !failed_only || j.run_status().is_failure())
        .collect()
}

/// `run logs`' per-job header: `==> build (job 11, failure)`. Prefixed with `==>` like `tail -f`
/// on several files.
pub(super) fn job_header(job: &ActionRunJob) -> String {
    format!("==> {} (job {}, {})", job.name, job.id, job.status)
}

/// Join job logs into one text stream, each under its header line when it has one.
///
/// Every log is made to end in a newline, so the next header always starts a line of its own
/// even when a step's last output had none. Split out of [`print_logs`] so `fjo ci logs`, whose
/// header also names the workflow (`==> ci.yml / build (run 6442, job 11) <==`), shares the
/// assembly and differs only in the words.
pub(crate) fn concat_logs<'a>(
    sections: impl IntoIterator<Item = (Option<String>, &'a str)>,
) -> String {
    let mut out = String::new();
    for (header, text) in sections {
        if let Some(h) = header {
            out.push_str(&h);
            out.push('\n');
        }
        out.push_str(text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// How much of a job's log to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Whole,
    /// Only what the failed steps wrote.
    FailedSteps,
}

/// Every wanted job's log, [`LOG_CONCURRENCY`] at a time, **in `wanted` order**; `None` for a job
/// that has none, which is said on stderr.
///
/// Nothing is printed as the logs arrive — [`print_logs`] assembles one string and emits it once
/// — so the serial version was N round trips of pure waiting before a single byte could appear.
/// A twelve-job matrix build paid twelve of them, and these are large bodies, so the transfer
/// overlaps too and not merely the latency.
///
/// `buffered` rather than `buffer_unordered`: the logs are zipped straight back onto `wanted` to
/// build the output, and an unordered stream would file each job's log under a different job's
/// `==>` header.
///
/// Forgejo answers 404 for the log of a job no runner took (`needs:` that failed, an `if:` that
/// was false) and for one it has deleted since. One such job among several must not cost the logs
/// of the others; when no job has a log, that 404 is the answer.
pub(crate) async fn fetch_logs(
    api: &Api,
    slug: &RepoSlug,
    wanted: &[&ActionRunJob],
    part: Part,
    how: LogShape,
) -> Result<Vec<Option<String>>> {
    let read: Vec<std::result::Result<String, Error>> =
        futures::stream::iter(wanted.iter().map(|job| one_log(api, slug, job, part)))
            .buffered(LOG_CONCURRENCY)
            .try_collect()
            .await?;
    let mut logs = Vec::with_capacity(read.len());
    let mut missing = None;
    for (job, log) in wanted.iter().zip(read) {
        logs.push(match log {
            Ok(text) => Some(shape(&text, how)),
            Err(e) => {
                support::warn(&no_log(job));
                missing.get_or_insert(e);
                None
            }
        });
    }
    match missing {
        Some(e) if logs.iter().all(Option::is_none) => Err(e),
        Some(_) | None => Ok(logs),
    }
}

/// Why `job` has no log, as far as its status tells.
fn no_log(job: &ActionRunJob) -> String {
    let why = if job.run_status().is_finished() {
        "it never ran, or Forgejo has deleted its log"
    } else {
        "it has not started"
    };
    format!("{} (job {}, {}) has no log: {why}", job.name, job.id, job.status)
}

/// One job's log, or the 404 that says it has none.
async fn one_log(
    api: &Api,
    slug: &RepoSlug,
    job: &ActionRunJob,
    part: Part,
) -> Result<std::result::Result<String, Error>> {
    if part == Part::FailedSteps
        && let Some(text) = failed_steps_log(api, slug, job).await?
    {
        return Ok(Ok(text));
    }
    match job_log(api, slug, job.id, None).await {
        Err(e) if e.answered_not_found() => Ok(Err(e)),
        Ok(text) => Ok(Ok(text)),
        Err(e) => Err(e),
    }
}

/// What the failed steps of `job` wrote, or `None` when that cannot be told apart from the rest
/// of its log, which is then printed whole: hiding why a job failed is worse than printing too
/// much. So it is for a job that failed outside its steps (its container did not start), or was
/// cancelled before one wrote anything, and for a Forgejo that has no route for a job.
///
/// Only `GET …/actions/jobs/{id}` names the steps; the run's job listing leaves them out.
async fn failed_steps_log(
    api: &Api,
    slug: &RepoSlug,
    job: &ActionRunJob,
) -> Result<Option<String>> {
    let known = match api.repo().get_action_job(&slug.owner, &slug.name, job.id.get()).await {
        Ok(known) => known,
        Err(e) if e.not_found().is_some() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut parts: Vec<String> = Vec::new();
    for step in known.steps.iter().filter(|s| RunStatus::from(s.status.as_str()).is_failure()) {
        let Ok(number) = i32::try_from(step.number) else { return Ok(None) };
        match job_log(api, slug, job.id, Some(number)).await {
            Ok(text) if text.is_empty() => {}
            // A server that does not know `step` answers each time with the whole log.
            Ok(text) if parts.contains(&text) => {}
            Ok(text) => parts.push(text),
            Err(e) if e.not_found().is_some() => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.concat()))
}

/// The log of `job`, or of its step `step` alone.
pub(super) async fn job_log(
    api: &Api,
    slug: &RepoSlug,
    job: JobId,
    step: Option<i32>,
) -> Result<String> {
    let q = query::RepoGetActionJobLogsQuery { step, ..Default::default() };
    api.repo().get_action_job_logs(&slug.owner, &slug.name, job.get(), &q).await
}
