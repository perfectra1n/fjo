//! `run rerun`, and the walk over failed jobs that `fjo ci rerun` shares.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{JobId, RunId};
use forgejo_model::{ActionRun, ActionRunJob};

use super::RerunArgs;
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, RunRef, resolve_run};
use super::view::chosen_job;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::steps::Steps;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn rerun(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RerunArgs,
) -> Result<()> {
    let (here, given) =
        &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Finished).await?;
    let (run, what) = rerun_run(api, here, given, args).await?;
    let watch = here.command(&format!("run watch {run}"));
    support::note(rt.term(), &format!("requested a rerun of {what}; follow it with `{watch}`"));
    Ok(())
}

/// Resolve the run (and the job, when one was named) and ask for the rerun.
///
/// [`Fallback::Never`]: a rerun acts, so a bare id that is not a run must not quietly become the
/// run *numbered* that. Split from [`rerun`] so a `FakeTransport` test can assert that no `POST`
/// is ever sent for such an id.
pub(super) async fn rerun_run(
    api: &Api,
    here: &RepoContext,
    given: &RunRef,
    args: &RerunArgs,
) -> Result<(RunId, String)> {
    let slug = &here.slug;
    let run = resolve_run(api, here, given, Fallback::Never).await?;
    // `--failed` is explicit, so it outranks a job URL; `--job` cannot be combined with it.
    let scope = if args.failed {
        Rerun::Failed
    } else if args.job.is_some() || given.url_job(&here.host)?.is_some() {
        let jobs = api.run().jobs(&slug.owner, &slug.name, run.id.get()).await?;
        chosen_job(here, &jobs, given, args.job.as_ref())?.map_or(Rerun::All, Rerun::Job)
    } else {
        Rerun::All
    };
    let what = request_rerun(api, here, &run, scope).await?;
    Ok((run.id, what))
}

/// Which part of a finished run to run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rerun {
    /// The whole run: `POST …/actions/runs/{id}/rerun`.
    All,
    /// Only the jobs that failed or were cancelled, and the jobs that depend on them. Forgejo has
    /// no route for this; see [`rerun_failed_jobs`]. What `fjo ci rerun` asks for.
    Failed,
    /// One job, and the jobs that depend on it: `POST …/actions/jobs/{id}/rerun`.
    Job(JobId),
}

/// Ask for the rerun, and describe what was asked for.
pub(crate) async fn request_rerun(
    api: &Api,
    here: &RepoContext,
    run: &ActionRun,
    scope: Rerun,
) -> Result<String> {
    let slug = &here.slug;
    Ok(match scope {
        Rerun::All => {
            api.run().rerun(&slug.owner, &slug.name, run.id.get()).await?;
            format!("run {}", run.id)
        }
        Rerun::Job(job) => {
            api.repo().rerun_action_job(&slug.owner, &slug.name, job.get()).await?;
            format!("job {job} of run {}", run.id)
        }
        Rerun::Failed => {
            let FailedRerun { reran, error } = rerun_failed_jobs(api, slug, run).await?;
            if let Some(e) = error {
                let mut steps = Steps::default();
                for job in &reran {
                    steps.done(format!("job {job} of run {} was rerun", run.id));
                }
                // A job already rerun is no longer a failed one, so this leaves it alone.
                let retry = here.command_with("run rerun", &[&run.id.to_string()]).flag("--failed");
                return Err(steps.failed("rerun the other failed jobs", e, [retry.into()]));
            }
            if reran.is_empty() {
                return Err(support::usage(format!(
                    "run {} ({}) has no failed or cancelled job to rerun; `{}` reruns \
                     every job",
                    run.id,
                    run.status,
                    here.command(&format!("run rerun {}", run.id))
                )));
            }
            format!("the failed jobs of run {}: {}", run.id, reran.join(", "))
        }
    })
}

/// What [`rerun_failed_jobs`] did: the jobs it asked for, and the error that stopped it partway,
/// if one did. Kept apart so a caller can report the reruns that went through even then.
pub(crate) struct FailedRerun {
    pub(crate) reran: Vec<String>,
    pub(crate) error: Option<Error>,
}

/// Rerun every job of `run` that failed or was cancelled.
///
/// Gitea does this in one request; Forgejo has no such route, only "rerun this job and the jobs
/// that depend on it", so each failed job is asked for in turn, in [`rerun_order`]. Order matters:
/// Forgejo starts the job it is asked to rerun as `waiting` even when it has `needs`, so a
/// dependent rerun before its dependency could start on stale inputs. That is a real case, not a
/// corner: cancelling a run cancels its blocked jobs too, so dependent and dependency are both
/// `cancelled`.
///
/// The listing is a snapshot from before any rerun, so each job is re-read just before its
/// request. A job an earlier rerun already reset, because it depends on the one rerun before it,
/// has a newer `attempt` (or is no longer finished) and is skipped: asking again would be refused
/// while it waits, or run it twice once it is done.
///
/// Only the listing's own failure is an `Err`. A refusal partway (a disabled workflow, say) ends
/// the walk and comes back in [`FailedRerun::error`] beside what had already been rerun.
///
/// A dry run's withheld request does not end it: the preview goes on to the other failed jobs,
/// leaving out those that need one already previewed, which Forgejo would reset by itself.
pub(crate) async fn rerun_failed_jobs(
    api: &Api,
    slug: &RepoSlug,
    run: &ActionRun,
) -> Result<FailedRerun> {
    let jobs = api.run().jobs(&slug.owner, &slug.name, run.id.get()).await?;
    let failed: Vec<&ActionRunJob> = jobs.iter().filter(|j| j.run_status().is_failure()).collect();
    let mut reran = Vec::new();
    let mut withheld: Option<Error> = None;
    let mut previewed: Vec<&str> = Vec::new();
    for job in rerun_order(failed) {
        if job.needs.iter().any(|n| previewed.iter().any(|p| p.eq_ignore_ascii_case(n))) {
            previewed.push(&job.name);
            continue;
        }
        let step = async {
            let now = api.repo().get_action_job(&slug.owner, &slug.name, job.id.get()).await?;
            if now.attempt != job.attempt || !now.run_status().is_finished() {
                return Ok(false);
            }
            api.repo().rerun_action_job(&slug.owner, &slug.name, job.id.get()).await?;
            Ok::<_, Error>(true)
        };
        match step.await {
            Ok(true) => reran.push(job.name.clone()),
            Ok(false) => {}
            Err(e) if forgejo_core::dry_run::withheld(&e) => {
                previewed.push(&job.name);
                withheld.get_or_insert(e);
            }
            Err(e) => return Ok(FailedRerun { reran, error: Some(e) }),
        }
    }
    Ok(FailedRerun { reran, error: withheld })
}

/// `failed` in an order that puts a job after the failed jobs it needs.
///
/// A job's `needs` are workflow job ids, which the API does not expose; its `name` is that id
/// unless the workflow gives it a `name:`. Matched case-insensitively, that orders the usual
/// workflow correctly, and a job with no `needs` is always first. Where names do not resolve the
/// question (a custom `name:`, or a cycle in what matched), the rest keep their listing order and
/// the re-read in [`rerun_failed_jobs`] is what remains.
pub(super) fn rerun_order(mut pending: Vec<&ActionRunJob>) -> Vec<&ActionRunJob> {
    let mut ordered = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let waits = |j: &ActionRunJob| {
            j.needs
                .iter()
                .any(|n| pending.iter().any(|p| p.id != j.id && p.name.eq_ignore_ascii_case(n)))
        };
        let (ready, rest): (Vec<_>, Vec<_>) = pending.iter().copied().partition(|j| !waits(j));
        if ready.is_empty() {
            ordered.extend(rest);
            break;
        }
        ordered.extend(ready);
        pending = rest;
    }
    ordered
}
