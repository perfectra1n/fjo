//! `run logs`: the plain-text log of each job.

use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::JobId;
use forgejo_model::ActionRunJob;
use futures::{StreamExt, TryStreamExt};

use super::run_ref::repo_of;
use super::view::{chosen_job, fetch_view};
use super::{LOG_CONCURRENCY, LogsArgs};
use crate::args::ActionsOutcome;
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
    let here = &repo_of(rt, globals, &args.run)?;
    let (_, jobs) = fetch_view(api, here, &args.run).await?;
    let only = chosen_job(here, &jobs, &args.run, args.job.as_ref())?;
    print_logs(emit, api, &here.slug, &jobs, only, args.failed).await
}

/// Concatenate the per-job plaintext logs.
///
/// The run-level endpoint answers with a **zip**, which is useless on a terminal and cannot be
/// grepped. Walking the jobs and fetching each one's `text/plain` log costs one request per job
/// and produces something you can pipe into `grep -n`, which is the whole reason a porcelain
/// command exists here rather than `fjo raw repo get-action-run-logs`.
pub(crate) async fn print_logs(
    emit: &mut Emit,
    api: &Api,
    slug: &RepoSlug,
    jobs: &[ActionRunJob],
    only: Option<JobId>,
    failed_only: bool,
) -> Result<()> {
    let wanted = logged_jobs(jobs, only, failed_only);
    if wanted.is_empty() {
        let why = match (only, failed_only) {
            (Some(id), true) => format!("job {id} did not fail"),
            (Some(id), false) => format!("this run has no job {id}"),
            (None, true) => "no job in this run failed".to_owned(),
            (None, false) => "this run has no jobs yet".to_owned(),
        };
        let run = jobs.first().map(|j| j.run_id).unwrap_or_default();
        let list = support::command(&format!("run jobs {run}")).with_repo(slug);
        return Err(support::usage(format!("{why}; `{list}` lists the jobs and their ids")));
    }

    let logs = fetch_logs(api, slug, &wanted).await?;

    // A header per job, because a concatenation with no separators is unreadable once a run has
    // three jobs — and none for a run of one job, where it would only be noise above the log.
    let headed = jobs.len() > 1;
    let sections = wanted
        .iter()
        .zip(&logs)
        .map(|(job, text)| (headed.then(|| job_header(job)), text.as_str()));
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

/// Every wanted job's log, [`LOG_CONCURRENCY`] at a time, **in `wanted` order**.
///
/// Nothing is printed as the logs arrive — [`print_logs`] assembles one string and emits it once
/// — so the serial version was N round trips of pure waiting before a single byte could appear.
/// A twelve-job matrix build paid twelve of them, and these are large bodies, so the transfer
/// overlaps too and not merely the latency.
///
/// `buffered` rather than `buffer_unordered`: the logs are zipped straight back onto `wanted` to
/// build the output, and an unordered stream would file each job's log under a different job's
/// `==>` header. Peak memory is unchanged — the assembled string already held every log by the
/// end of the loop this replaced; it is only reached sooner.
pub(crate) async fn fetch_logs(
    api: &Api,
    slug: &RepoSlug,
    wanted: &[&ActionRunJob],
) -> Result<Vec<String>> {
    let q = query::RepoGetActionJobLogsQuery::default();
    // Both bound outside the closure: they are borrows of `api`, and a temporary of either would
    // be dropped before the futures the stream holds are polled.
    let repo = api.repo();
    futures::stream::iter(
        wanted
            .iter()
            .map(|job| repo.get_action_job_logs(&slug.owner, &slug.name, job.id.get(), &q)),
    )
    .buffered(LOG_CONCURRENCY)
    .try_collect()
    .await
}
