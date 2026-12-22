//! `run view`: a run, its jobs and why any of them waits.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::ids::JobId;
use forgejo_model::{ActionRun, ActionRunJob};

use super::log_shape::LogShape;
use super::logs::{Pick, print_logs};
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, JobRef, RunRef, job_at, resolve_job, resolve_run};
use super::runners::diagnose_waiting;
use super::{ViewArgs, duration, labels};
use crate::args::{ActionsOutcome, Verdict};
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ViewArgs,
) -> Result<()> {
    if !(args.log || args.log_failed) && args.shape != LogShape::default() {
        return Err(support::usage(
            "--timestamps and --tail are about a log; add --log or --log-failed",
        ));
    }
    let (here, given) = &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Any).await?;
    let slug = &here.slug;

    // `--web` is settled before anything overlaps, because it needs the run's URL and nothing
    // else: opening a browser tab should not also cost a job listing that is never read. Same
    // discipline `repo view` applies to its README.
    if args.web {
        support::left_behind(
            "run page",
            &[
                ("--log", args.log),
                ("--log-failed", args.log_failed),
                ("--job", args.job.is_some()),
                ("--no-jobs", args.no_jobs),
                ("--exit-status", args.exit_status),
            ],
        );
        let run = resolve_run(api, here, given, Fallback::ToNumber).await?;
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&run.html_url));
    }

    let (run, jobs) = if args.no_jobs {
        (resolve_run(api, here, given, Fallback::ToNumber).await?, Vec::new())
    } else {
        fetch_view(api, here, given).await?
    };

    if args.log || args.log_failed {
        let only = chosen_job(here, &jobs, given, args.job.as_ref())?;
        let pick = Pick { only, failed: args.log_failed, shape: args.shape };
        print_logs(emit, api, here, run.id, &jobs, pick).await?;
        return exit_status(args.exit_status, here, &run, &jobs);
    }

    let drawn = *emit.term();
    let mut rows = vec![
        ("title".to_owned(), run.title.clone()),
        ("status".to_owned(), support::render::state_cell(&drawn, &run.status)),
        ("workflow".to_owned(), run.workflow_id.clone()),
        ("event".to_owned(), run.event.clone()),
        ("ref".to_owned(), run.prettyref.clone()),
        ("commit".to_owned(), run.commit_sha.clone()),
        (
            "triggered by".to_owned(),
            run.trigger_user.as_ref().map(|u| u.login.clone()).unwrap_or_default(),
        ),
        ("started".to_owned(), support::render::ago(run.started.as_ref(), Blank::Empty)),
        ("duration".to_owned(), duration(run.duration)),
        ("id".to_owned(), run.id.to_string()),
        ("index".to_owned(), run.index_in_repo.to_string()),
        ("url".to_owned(), run.html_url.clone()),
    ];
    if run.need_approval {
        rows.push((
            "approval".to_owned(),
            "this run is from a fork and needs a maintainer's approval before it starts".to_owned(),
        ));
    }
    for job in &jobs {
        rows.push((
            format!("job {}", job.name),
            format!("{} (id {}, runs-on {})", job.status, job.id, labels(&job.runs_on)),
        ));
    }

    emit.detail(support::to_value(&run)?, rows)?;

    // Only when something is actually stuck, because it costs a request.
    if jobs.iter().any(|j| j.run_status().is_queued()) {
        for line in diagnose_waiting(api, slug, &jobs).await? {
            support::note(rt.term(), &line);
        }
    }
    exit_status(args.exit_status, here, &run, &jobs)
}

/// `--exit-status`: [`ErrorKind::RunFailed`] (exit 1, as `gh` exits) for a run whose [`Verdict`]
/// fails, the rule `fjo ci` exits by, naming the `jobs` that failed. `jobs` may be empty when the
/// caller did not fetch them; the advice then names the run alone.
pub(super) fn exit_status(
    wanted: bool,
    here: &RepoContext,
    run: &ActionRun,
    jobs: &[ActionRunJob],
) -> Result<()> {
    if !wanted {
        return Ok(());
    }
    match run.verdict() {
        Verdict::Passed => Ok(()),
        Verdict::Pending => Err(support::usage(format!(
            "run {} has not finished yet (status {}); --exit-status reports how it ended, so \
             either wait for it with `{}` or drop the flag",
            run.id,
            run.status,
            here.command_with(&format!("run watch {}", run.id), &[]).flag("--exit-status")
        ))),
        Verdict::Failed => Err(Error::new(ErrorKind::RunFailed {
            repo: Some(here.repo_ref()),
            run: run.id.to_string(),
            conclusion: run.status.clone(),
            failed_jobs: jobs
                .iter()
                .filter(|j| j.run_status().is_failure())
                .map(|j| j.name.clone())
                .collect(),
            url: Some(run.html_url.clone()).filter(|u| !u.is_empty()),
        })),
    }
}

/// The job a command should act on: `--job` when given, otherwise the job a pasted
/// `…/jobs/<n>` URL points at, otherwise none (every job).
///
/// `--job` wins over the URL because it is the more deliberate of the two: the URL is whatever
/// page happened to be open.
pub(super) fn chosen_job(
    here: &RepoContext,
    jobs: &[ActionRunJob],
    run: &RunRef,
    job: Option<&JobRef>,
) -> Result<Option<JobId>> {
    if let Some(j) = job {
        return resolve_job(jobs, j).map(|j| Some(j.id));
    }
    run.url_job(&here.host)?.map(|pos| job_at(jobs, pos).map(|j| j.id)).transpose()
}

/// The run a [`RunRef`] names, and its jobs — each fetched once.
///
/// When the reference is a bare id, the run is resolved and the jobs of that id are read
/// **concurrently**, since the id is very likely right. Only when resolution fell back to a run
/// *number* — so the resolved id differs from the one guessed — are the guessed jobs discarded
/// and the real run's read. `#N` and a URL carry a number, not an id, so there is nothing to
/// guess and they resolve first.
///
/// `join!` rather than `try_join!` — and then unwrapped in a fixed order. `try_join!` returns
/// whichever error *arrived* first, so a run that is both gone and unreadable would report a
/// different reason depending on the network; unwrapping `run` first keeps the message stable.
/// Split out from [`view`] so a `FakeTransport` test can assert the requests without a
/// [`Runtime`].
pub(crate) async fn fetch_view(
    api: &Api,
    here: &RepoContext,
    r: &RunRef,
) -> Result<(ActionRun, Vec<ActionRunJob>)> {
    let slug = &here.slug;
    let RunRef::Bare(guess) = *r else {
        let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
        let jobs = api.run().jobs(&slug.owner, &slug.name, run.id.get()).await?;
        return Ok((run, jobs));
    };
    // Bound rather than called inline: `api.run()` returns a borrow of `api`, and a temporary of
    // it does not outlive the `join!` that awaits both futures.
    let runs = api.run();
    let (run, jobs) = futures::join!(
        resolve_run(api, here, r, Fallback::ToNumber),
        runs.jobs(&slug.owner, &slug.name, guess.get())
    );
    let run = run?;
    if run.id == guess {
        return Ok((run, jobs?));
    }
    let jobs = runs.jobs(&slug.owner, &slug.name, run.id.get()).await?;
    Ok((run, jobs))
}
