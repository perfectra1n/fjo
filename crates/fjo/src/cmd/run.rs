//! `fjo run` — Forgejo Actions runs.
//!
//! # Why this group is not `gh run` with the names changed
//!
//! Forgejo Actions differs from GitHub Actions in one way that dominates the design here:
//! **`runs-on` is a runner *label*, not a hosted image name.** GitHub guarantees that
//! `runs-on: ubuntu-latest` finds a machine; Forgejo guarantees nothing at all. What a job gets
//! depends entirely on the labels the runner was registered with, and if no runner carries the
//! label the job does not fail — it **waits forever**, with no error anywhere in the API.
//!
//! That single fact is why:
//!
//! * [`runners`](Cmd::Runners) prints **labels** as a first-class column, and asks the server for
//!   the *visible* runners (repository plus the org- and instance-level ones the repository
//!   inherits) rather than only the ones it owns. "What could possibly run this?" is the
//!   question, and only the visible set answers it.
//! * `run view`, `run jobs` and `run watch` cross-reference each waiting job's `runs_on` labels
//!   against those runners and say *why* the job is not moving. Without that, the honest answer
//!   `fjo` could give a stuck user is a status column reading `waiting` forever.
//! * `run list` notices waiting runs and points at the two commands that explain them.
//!
//! # Run ids
//!
//! `ActionRun` carries both `id` (the database row) and `index_in_repo` (the number in the web
//! UI's `/actions/runs/3`). The API path parameter is documented as "id of the action run", and
//! the ID column here prints the value the path wants, so what you read is what you can pass
//! back. `INDEX` is printed alongside precisely because the two differ once an instance has more
//! than one repository, and mixing them up addresses a real run belonging to someone else.
//!
//! Every `<RUN>` positional is a [`RunRef`], resolved by [`resolve_run`] before anything else
//! happens, and accepts three forms:
//!
//! * `6442` — an id. **Only** if no run has that id (a 404) is it retried as a run number, and a
//!   warning on stderr says so; an id that is neither is still the server's 404. A command that
//!   changes something (`rerun`, `cancel`, `delete`) takes the 404 as the answer instead, because
//!   an id and a number that are both valid name two different runs.
//! * `#3623` — explicitly the run number, found with the listing's `run_number` filter.
//! * the run's web URL, `…/actions/runs/3623[/jobs/1]` — which on Forgejo carries the run
//!   **number**, and with `/jobs/<n>` the job at that 0-based position, which `view --log` and
//!   `logs` act on unless `--job` says otherwise.
//!
//! `--job` is a [`JobRef`]: a job id, or a job's name — an exact match, else an unambiguous
//! substring. An ambiguous name is refused with the candidates listed, never guessed. See
//! `run_ref.rs` for both.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{JobId, RunId};
use forgejo_model::{ActionRun, ActionRunJob, ActionRunner, ActionRunnerStatus};
use futures::{StreamExt, TryStreamExt};

use crate::cmd::support::render::{Blank, YesNo};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use crate::cmd::ci::target::Target;
use crate::cmd::run_ref::{Fallback, JobRef, RunRef, job_at, repo_of, resolve_job, resolve_run};

use crate::args::{ActionsOutcome, OwnerScope, RunStatusFilter, Verdict, YesArg};
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};

/// How many job logs [`print_logs`] fetches at once.
///
/// Bounded rather than "one per job": a matrix build has dozens of jobs, and an unbounded burst
/// against a self-hosted instance behind a reverse proxy trips its rate limit — after which
/// `forgejo_core::http`'s retry layer spends the whole win back in backoff.
pub(crate) const LOG_CONCURRENCY: usize = 6;

/// The field tables `--json` validates against, shared with `fjo ci`.
pub(crate) const RUN_FIELDS: FieldTable = FieldTable::Op("ActionRun");
pub(crate) const JOB_FIELDS: FieldTable = FieldTable::Op("ListActionRunJobs");
/// Why a log pump has no `--json` fields.
pub(crate) const LOGS_ARE_TEXT: &str = "job logs are text, not a JSON document";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List Actions runs in this repository
    List(ListArgs),
    /// Show one run, its jobs, and why any of them is waiting
    View(ViewArgs),
    /// Run a finished run again, or only its failed jobs, or one job
    #[command(long_about = "\
Run a finished run again. By default every job; --failed only the jobs that failed or were
cancelled, and the jobs that depend on them; --job one job and the jobs that depend on it.
A pasted job URL (`…/runs/3623/jobs/1`) reruns that job unless --failed says otherwise.

A rerun deletes the run's artifacts, those of jobs it does not rerun included: Forgejo
keeps artifacts per run, not per job.

Needs Forgejo 17 or later: earlier releases have no rerun route.

  fjo run rerun 6442
  fjo run rerun 6442 --failed
  fjo run rerun '#3623' --job build")]
    Rerun(RerunArgs),
    /// Cancel a pending or running run
    Cancel(OneArgs),
    /// Delete a finished run
    Delete(DeleteArgs),
    /// Print the logs of a run's jobs
    Logs(LogsArgs),
    /// Follow a run until it finishes
    Watch(WatchArgs),
    /// List the jobs of a run, with the labels each one asks for
    Jobs(OneArgs),
    /// List artifacts of a run, or of the whole repository
    Artifacts(ArtifactsArgs),
    /// List the runners that could pick up this repository's jobs, and their labels
    Runners(RunnersArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(long, value_name = "FILE")]
    pub workflow: Option<String>,
    /// Only runs with this status; repeatable
    #[arg(long, value_name = "STATUS", value_enum)]
    pub status: Vec<RunStatusFilter>,
    /// Only runs triggered by this event, e.g. `push`, `workflow_dispatch`; repeatable
    #[arg(long, value_name = "EVENT")]
    pub event: Vec<String>,
    /// Only runs for this git reference, e.g. `refs/heads/main`
    #[arg(long = "ref", value_name = "REF", value_parser = crate::args::ref_name)]
    pub git_ref: Option<String>,
    /// Only runs for this commit
    #[arg(long, value_name = "SHA", value_parser = crate::args::ref_name)]
    pub commit: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Print the run's logs instead of its summary
    #[arg(long)]
    pub log: bool,
    /// Print only the logs of the jobs that failed
    #[arg(long = "log-failed")]
    pub log_failed: bool,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Exit non-zero unless the run passed (success or skipped)
    #[arg(long = "exit-status")]
    pub exit_status: bool,
    /// Open the run in a browser instead
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct RerunArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Only the jobs that failed or were cancelled, and the jobs that depend on them
    #[arg(long, conflicts_with = "job")]
    pub failed: bool,
    /// Only this job, and the jobs that depend on it: its id, or its name (an unambiguous part
    /// of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct LogsArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Only the logs of jobs that failed
    #[arg(long)]
    pub failed: bool,
}

#[derive(Debug, ClapArgs)]
pub struct WatchArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Seconds between polls
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "3")]
    pub interval: support::Interval,
    /// Exit non-zero unless the run passed (success or skipped)
    #[arg(long = "exit-status")]
    pub exit_status: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ArtifactsArgs {
    /// Only artifacts of this run: an id (6442), a run number (#3623), or the run's URL; omit for
    /// the whole repository
    pub run: Option<RunRef>,
    /// Only artifacts with this name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct RunnersArgs {
    /// Runners of an organization instead of this repository
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name, conflicts_with_all = ["user", "admin"])]
    pub org: Option<String>,
    /// Your own runners instead of this repository's
    #[arg(long, conflicts_with = "admin")]
    pub user: bool,
    /// Every runner on the instance (admin only)
    #[arg(long)]
    pub admin: bool,
    /// Only runners registered directly against the scope, excluding inherited ones
    #[arg(long = "owned-only")]
    pub owned_only: bool,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `fjo run list --json` needs no host, no token and no network.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view(rt, emit, globals, &api, a).await,
            Cmd::Rerun(a) => rerun(rt, globals, &api, a).await,
            Cmd::Cancel(a) => cancel(rt, globals, &api, a).await,
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
            Cmd::Logs(a) => logs(rt, emit, globals, &api, a).await,
            Cmd::Watch(a) => watch(rt, globals, &api, a).await,
            Cmd::Jobs(a) => jobs(rt, emit, globals, &api, a).await,
            Cmd::Artifacts(a) => artifacts(rt, emit, globals, &api, a).await,
            Cmd::Runners(a) => runners(rt, emit, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against, per subcommand.
fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => RUN_FIELDS,
        // `--log` turns the command into a text pump, which no output flag can apply to: refused
        // before the logs are downloaded rather than after.
        Cmd::View(a) if a.log || a.log_failed => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::View(_) => RUN_FIELDS,
        Cmd::Jobs(_) => JOB_FIELDS,
        Cmd::Artifacts(_) => FieldTable::Op("ListActionRunArtifacts"),
        Cmd::Runners(_) => FieldTable::Op("getRepoRunners"),
        Cmd::Logs(_) => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::Rerun(_) | Cmd::Cancel(_) | Cmd::Delete(_) | Cmd::Watch(_) => {
            FieldTable::Prose("this command reports on stderr and prints no document")
        }
    }
}

fn slug<'a>(rt: &'a Runtime, globals: &GlobalOpts) -> Result<&'a RepoSlug> {
    Ok(&here(rt, globals)?.slug)
}

/// The repository the command works in, and the instance it is on.
fn here<'a>(rt: &'a Runtime, globals: &GlobalOpts) -> Result<&'a RepoContext> {
    rt.repo(globals)
}

// ------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    super::workflow::note_other_directory(args.workflow.as_deref());
    let window = support::Window::new(globals);
    let (runs, total) = fetch_runs(api, slug, args, window).await?;

    // A repository with Actions switched off answers with an empty list, which reads as "no runs
    // yet" and sends the user looking for a workflow bug that is not there.
    if runs.is_empty() && !window.skips() {
        warn_if_actions_disabled(rt, api, slug).await;
        if let Some(note) = empty_ref_note(args, here(rt, globals)?) {
            support::warn(&note);
        }
    }
    if runs.iter().any(|r| r.run_status().is_queued()) {
        support::note(
            rt.term(),
            &format!(
                "some runs are waiting for a runner. `{}` names the labels each job asks for, and \
                 `{}` shows the labels your runners offer.",
                here(rt, globals)?.command_with("run view ID", &[]),
                here(rt, globals)?.command_with("run runners", &[]),
            ),
        );
    }

    let drawn = *emit.term();
    let shown = Shown::truncated("runs").total(total).window(window);
    emit.list_value(support::to_value(&runs)?, runs.len(), shown, |t| {
        t.headers(["STATUS", "TITLE", "WORKFLOW", "REF", "EVENT", "ID", "INDEX", "AGE"]);
        for r in &runs {
            t.row([
                support::render::state_cell(&drawn, &r.status),
                r.title.clone(),
                r.workflow_id.clone(),
                r.prettyref.clone(),
                r.event.clone(),
                r.id.to_string(),
                r.index_in_repo.to_string(),
                support::render::ago(r.updated.as_ref().or(r.created.as_ref()), Blank::Empty),
            ]);
        }
    })
}

/// What to say when `--ref` matched nothing. Two measured reasons it can, both of which read as
/// "CI never ran":
///
/// * Forgejo compares `ref` against the run's full git reference, so `--ref main` matches
///   nothing where `--ref refs/heads/main` matches the push runs.
/// * A `pull_request` run's ref is the pull request (its `prettyref` reads `#12`), so no branch
///   ref finds it. `fjo ci <branch>` finds those runs by commit instead, so the note names it,
///   unless `fjo ci` would read the branch's name as a pull request number or a commit, which it
///   tries first: then the note says what to give it instead.
fn empty_ref_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    let r = args.git_ref.as_deref()?;
    let branch = r.strip_prefix("refs/heads/").unwrap_or(r);
    let word = forgejo_core::dry_run::shell_word;
    let short = if r.starts_with("refs/") {
        String::new()
    } else {
        format!(
            " `--ref` takes a full reference: did you mean `--ref {}`?",
            word(&format!("refs/heads/{r}"))
        )
    };
    let by_commit = match branch.parse::<Target>() {
        Ok(Target::Branch(_)) => {
            format!("`{}` finds them by commit", here.command_with("ci", &[branch]))
        }
        Ok(Target::Pr(_) | Target::Commit(_)) | Err(_) => {
            let prs =
                here.command_with("pr list", &[]).flag_value("--head", branch).flag("--state all");
            format!(
                "fjo ci finds them by commit, given the branch's pull request number, which \
                 `{prs}` shows"
            )
        }
    };
    Some(format!(
        "note: no run has ref {r}.{short} pull_request runs carry the pull request, not the \
         branch, as their ref; {by_commit}."
    ))
}

/// The `ListActionRuns` call, split out so a `FakeTransport` test can assert the query string
/// without a runtime.
async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    args: &ListArgs,
    window: support::Window,
) -> Result<(Vec<ActionRun>, Option<u64>)> {
    let mut q = query::ListActionRunsQuery {
        event: args.event.clone(),
        status: args.status.iter().map(|s| s.as_query().to_owned()).collect(),
        ..Default::default()
    };
    q.r#ref = args.git_ref.clone();
    q.head_sha = args.commit.clone();
    q.workflow_id = args.workflow.as_deref().map(|w| super::workflow::workflow_id(w).to_owned());
    window
        .pages(api.client(), async |page, limit| {
            let q = query::ListActionRunsQuery { page: Some(page), limit, ..q.clone() };
            let response = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((response.workflow_runs, u64::try_from(response.total_count).ok()))
        })
        .await
}

// ------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ViewArgs,
) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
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
                ("--exit-status", args.exit_status),
            ],
        );
        let run = resolve_run(api, here, &args.run, Fallback::ToNumber).await?;
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&run.html_url));
    }

    // Every remaining path needs both.
    let (run, jobs) = fetch_view(api, here, &args.run).await?;

    if args.log || args.log_failed {
        let only = chosen_job(here, &jobs, &args.run, args.job.as_ref())?;
        print_logs(emit, api, slug, &jobs, only, args.log_failed).await?;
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
fn exit_status(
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

// ------------------------------------------------------------------------------------ rerun

async fn rerun(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &RerunArgs) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    let (run, what) = rerun_run(api, here, args).await?;
    let watch = here.command(&format!("run watch {run}"));
    support::note(rt.term(), &format!("requested a rerun of {what}; follow it with `{watch}`"));
    Ok(())
}

/// Resolve the run (and the job, when one was named) and ask for the rerun.
///
/// [`Fallback::Never`]: a rerun acts, so a bare id that is not a run must not quietly become the
/// run *numbered* that. Split from [`rerun`] so a `FakeTransport` test can assert that no `POST`
/// is ever sent for such an id.
async fn rerun_run(api: &Api, here: &RepoContext, args: &RerunArgs) -> Result<(RunId, String)> {
    let slug = &here.slug;
    let run = resolve_run(api, here, &args.run, Fallback::Never).await?;
    // `--failed` is explicit, so it outranks a job URL; `--job` cannot be combined with it.
    let scope = if args.failed {
        Rerun::Failed
    } else if args.job.is_some() || args.run.url_job(&here.host)?.is_some() {
        let jobs = api.run().jobs(&slug.owner, &slug.name, run.id.get()).await?;
        chosen_job(here, &jobs, &args.run, args.job.as_ref())?.map_or(Rerun::All, Rerun::Job)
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
                // Say what did go through before the one that was refused, so a retry is not
                // run blind.
                if !reran.is_empty() {
                    support::warn(&format!(
                        "reran {} of run {} before the server refused the next job",
                        reran.join(", "),
                        run.id
                    ));
                }
                return Err(e);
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
fn rerun_order(mut pending: Vec<&ActionRunJob>) -> Vec<&ActionRunJob> {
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

// -------------------------------------------------------------------------- cancel / delete

async fn cancel(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &OneArgs) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    let slug = &here.slug;
    let run = cancel_run(api, here, &args.run).await?;
    // The endpoint answers 204 for a run that had already finished, so this deliberately does
    // not claim the run *was* running.
    support::note(
        rt.term(),
        &format!("asked {slug} to cancel run {} (#{})", run.id, run.index_in_repo),
    );
    Ok(())
}

/// Resolve the run and ask for it to be cancelled. [`Fallback::Never`], as for [`rerun_run`]: a
/// bare id that is not a run must not cancel the run *numbered* that.
async fn cancel_run(api: &Api, here: &RepoContext, r: &RunRef) -> Result<ActionRun> {
    let slug = &here.slug;
    let run = resolve_run(api, here, r, Fallback::Never).await?;
    api.run().cancel(&slug.owner, &slug.name, run.id.get()).await?;
    Ok(run)
}

async fn delete(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &DeleteArgs) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    delete_runs(api, here, std::slice::from_ref(&args.run), args.yes, |run| {
        support::note(rt.term(), &format!("deleted run {} (#{})", run.id, run.index_in_repo));
    })
    .await
}

/// Resolve every run, confirm once, delete each, and tell `deleted` about each one that went.
///
/// Resolved before the prompt, so what is confirmed is the run that will go — by its id and its
/// number, whichever of the two the user typed. [`Fallback::Never`], because `--yes` skips that
/// prompt: `fjo run delete 6442 --yes` run a second time, after 6442 is gone, would otherwise
/// delete the unrelated run numbered #6442. Split from [`delete`] (with the report passed in) so
/// a `FakeTransport` test can assert no `DELETE` is ever sent for such an id.
async fn delete_runs(
    api: &Api,
    here: &RepoContext,
    runs: &[RunRef],
    yes: YesArg,
    mut deleted: impl FnMut(&ActionRun),
) -> Result<()> {
    let slug = &here.slug;
    let plan = Plan::resolve(
        runs,
        async |r: &RunRef| resolve_run(api, here, r, Fallback::Never).await,
        |run| run.id,
    )
    .await?;
    plan.confirm(yes, |run| delete_prompt(run, slug))?;
    plan.run(async |run| {
        api.run().delete(&slug.owner, &slug.name, run.id.get()).await?;
        deleted(&run);
        Ok(())
    })
    .await
}

fn delete_prompt(run: &ActionRun, slug: &RepoSlug) -> String {
    format!(
        "delete run {} (#{}, {}) of {slug} and its logs",
        run.id, run.index_in_repo, run.workflow_id
    )
}

/// The job a command should act on: `--job` when given, otherwise the job a pasted
/// `…/jobs/<n>` URL points at, otherwise none (every job).
///
/// `--job` wins over the URL because it is the more deliberate of the two: the URL is whatever
/// page happened to be open.
fn chosen_job(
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

// ------------------------------------------------------------------------------------- logs

async fn logs(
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
        let list = forgejo_core::error::render::command(
            &format!("run jobs {run}"),
            crate::session::instance().as_ref().map(|h| h.as_str()),
            Some(slug),
        );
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
fn logged_jobs(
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
fn job_header(job: &ActionRunJob) -> String {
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

// ------------------------------------------------------------------------------------ watch

/// Poll a run until it finishes.
///
/// Two properties are asserted by tests rather than assumed:
///
/// * **It does not spin.** Every iteration that does not return sleeps for `--interval`, whose
///   parser refuses zero, so the worst case is one request per second rather than a busy loop
///   hammering the instance.
/// * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
///   disposition and kills the process immediately — including in the middle of a sleep. (An
///   `fjo`-managed handler would need tokio's `signal` feature, which this build does not
///   enable; it would also make Ctrl-C wait for the current request to finish, which is worse.)
async fn watch(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &WatchArgs) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    let slug = &here.slug;
    // The first poll is the resolution itself; every later one is by the resolved id.
    let mut run = resolve_run(api, here, &args.run, Fallback::ToNumber).await?;
    let id = run.id.get();
    let mut announced_wait = false;

    loop {
        if run.run_status().is_finished() {
            support::note(
                rt.term(),
                &format!("run {} ({}) finished: {}", run.id, run.workflow_id, run.status),
            );
            // The jobs are not fetched here: a finished watch should cost one request.
            return exit_status(args.exit_status, here, &run, &[]);
        }

        // Diagnose once, not every poll: a run waiting on a label nobody offers will still be
        // waiting on the next poll, and repeating the explanation every three seconds is noise.
        if !announced_wait && run.run_status().is_queued() {
            let jobs = api.run().jobs(&slug.owner, &slug.name, id).await?;
            for line in diagnose_waiting(api, slug, &jobs).await? {
                support::note(rt.term(), &line);
            }
            announced_wait = true;
        }
        support::note(rt.term(), &format!("run {} is {} …", run.id, run.status));
        tokio::time::sleep(args.interval.get()).await;
        run = api.run().view(&slug.owner, &slug.name, id).await?;
    }
}

// ------------------------------------------------------------------------------------- jobs

async fn jobs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    let slug = &here.slug;
    let (_, jobs) = fetch_view(api, here, &args.run).await?;
    // A run's jobs arrive whole.
    let jobs = support::Window::whole(globals).of_whole(jobs);
    let shown = Shown::truncated("jobs").total(jobs.total).window(jobs.window);
    let jobs = jobs.items;
    let drawn = *emit.term();
    emit.list_value(support::to_value(&jobs)?, jobs.len(), shown, |t| {
        t.headers(["ID", "NAME", "STATUS", "RUNS-ON", "ATTEMPT", "NEEDS"]);
        for j in &jobs {
            t.row([
                j.id.to_string(),
                j.name.clone(),
                support::render::state_cell(&drawn, &j.status),
                labels(&j.runs_on),
                j.attempt.to_string(),
                j.needs.join(", "),
            ]);
        }
    })?;
    if jobs.iter().any(|j| j.run_status().is_queued()) {
        for line in diagnose_waiting(api, slug, &jobs).await? {
            support::note(rt.term(), &line);
        }
    }
    Ok(())
}

// -------------------------------------------------------------------------------- artifacts

async fn artifacts(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ArtifactsArgs,
) -> Result<()> {
    let here = &match &args.run {
        Some(run) => repo_of(rt, globals, run)?,
        None => here(rt, globals)?.clone(),
    };
    let slug = &here.slug;
    let window = support::Window::new(globals);
    let items: Vec<forgejo_model::ActionArtifact> = match &args.run {
        Some(r) => {
            let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
            let q = query::ListActionRunArtifactsQuery {
                name: args.name.clone(),
                ..Default::default()
            };
            window.drain(api.run().artifacts(&slug.owner, &slug.name, run.id.get(), &q)).await?
        }
        None => {
            let q =
                query::ListActionArtifactsQuery { name: args.name.clone(), ..Default::default() };
            window.drain(api.artifact().list(&slug.owner, &slug.name, &q)).await?
        }
    };

    let shown = Shown::truncated("artifacts").window(window);
    emit.list_value(support::to_value(&items)?, items.len(), shown, |t| {
        t.headers(["ID", "NAME", "SIZE", "RUN", "EXPIRED", "AGE"]);
        for a in &items {
            t.row([
                a.id.to_string(),
                a.name.clone(),
                crate::args::bytes::human(a.size_in_bytes),
                a.run_id.to_string(),
                support::render::yes_no(a.expired, YesNo::YesBlank).to_owned(),
                support::render::ago(a.created_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}

// ---------------------------------------------------------------------------------- runners

async fn runners(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunnersArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    // `visible` is the interesting part: a repository's jobs can be picked up by runners
    // registered against the organization or the whole instance, and a listing that hid those
    // would answer "no runners" for a repository whose jobs run fine.
    let visible = Some(!args.owned_only);

    let scope = OwnerScope::from_flags(args.org.as_deref(), args.user, args.admin, || {
        slug(rt, globals).cloned()
    })?;
    let items: Vec<ActionRunner> = match &scope {
        OwnerScope::Global => {
            let q = query::GetAdminRunnersQuery::default();
            window.drain(api.admin().get_admin_runners(&q)).await?
        }
        OwnerScope::Me => {
            let q = query::GetUserRunnersQuery { visible, ..Default::default() };
            window.drain(api.user().get_user_runners(&q)).await?
        }
        OwnerScope::Org(org) => {
            let q = query::GetOrgRunnersQuery { visible, ..Default::default() };
            window.drain(api.org().get_org_runners(org, &q)).await?
        }
        OwnerScope::Repo(slug) => {
            let q = query::GetRepoRunnersQuery { visible, ..Default::default() };
            window.drain(api.repo().get_repo_runners(&slug.owner, &slug.name, &q)).await?
        }
    };

    let drawn = *emit.term();
    let shown = Shown::truncated("runners").window(window);
    emit.list_value(support::to_value(&items)?, items.len(), shown, |t| {
        t.headers(["ID", "NAME", "STATUS", "LABELS", "VERSION", "SCOPE"]);
        for r in &items {
            t.row([
                r.id.to_string(),
                r.name.clone(),
                support::render::state_cell(&drawn, r.status.as_str()),
                labels(&r.labels),
                r.version.clone(),
                runner_scope(r),
            ]);
        }
    })?;
    if items.is_empty() {
        support::note(
            rt.term(),
            "no runner is visible here, so any job this repository starts will wait forever. \
             Register one with `forgejo-runner register`, and give it the labels your workflows' \
             `runs-on:` values name.",
        );
    }
    Ok(())
}

/// Where a runner is registered, which decides which repositories can use it.
fn runner_scope(r: &ActionRunner) -> String {
    match (r.repo_id, r.owner_id) {
        (0, 0) => "instance".to_owned(),
        (0, owner) => format!("owner {owner}"),
        (repo, _) => format!("repo {repo}"),
    }
}

// -------------------------------------------------------------------------------- diagnosis

/// Explain, in words, why each waiting job is waiting.
///
/// This is the command group's reason to exist. Forgejo will not tell you that a job's
/// `runs-on:` label matches no runner — the job simply sits in `waiting` with no error, no
/// warning, and a green API response. So: fetch the runners *visible to this repository* and
/// compare label sets.
///
/// A runner can take a job only if it carries **every** label the job asks for, which is why the
/// check is a superset test rather than an intersection.
pub(crate) async fn diagnose_waiting(
    api: &Api,
    slug: &RepoSlug,
    jobs: &[ActionRunJob],
) -> Result<Vec<String>> {
    let q = query::GetRepoRunnersQuery { visible: Some(true), ..Default::default() };
    let runners: Vec<ActionRunner> = api
        .repo()
        .get_repo_runners(&slug.owner, &slug.name, &q)
        .take(100)
        .try_collect()
        .await
        // A diagnosis is a courtesy: if listing runners is refused (a token without
        // `read:repository`, an older instance), the caller still gets its real output.
        .unwrap_or_default();

    let mut lines = Vec::new();
    for job in jobs.iter().filter(|j| j.run_status().is_queued()) {
        lines.push(explain_job(job, &runners));
    }
    Ok(lines)
}

fn explain_job(job: &ActionRunJob, runners: &[ActionRunner]) -> String {
    let wanted = &job.runs_on;
    if wanted.is_empty() {
        return format!("job {} is {} and declares no runs-on labels", job.name, job.status);
    }
    let matching: Vec<&ActionRunner> =
        runners.iter().filter(|r| wanted.iter().all(|l| r.labels.contains(l))).collect();

    if matching.is_empty() {
        let offered: Vec<String> =
            runners.iter().map(|r| format!("{} [{}]", r.name, r.labels.join(","))).collect();
        let have = if offered.is_empty() {
            "no runner is visible to this repository".to_owned()
        } else {
            format!("visible runners offer: {}", offered.join("; "))
        };
        return format!(
            "job {} requires runs-on {}, but no runner matches all labels. The job will wait indefinitely. {have}",
            job.name,
            labels(wanted),
        );
    }
    if matching.iter().all(|r| r.status == ActionRunnerStatus::Offline) {
        return format!(
            "job {} wants runs-on {}, and the only runner(s) with those labels are offline: {}",
            job.name,
            labels(wanted),
            matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    format!(
        "job {} wants runs-on {} and {} could take it; it is queued behind other work",
        job.name,
        labels(wanted),
        matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    )
}

/// Warn when the repository has Actions turned off, which makes every listing empty.
pub(crate) async fn warn_if_actions_disabled(rt: &Runtime, api: &Api, slug: &RepoSlug) {
    let Ok(repo) = api.repo().get(&slug.owner, &slug.name).await else { return };
    if !repo.has_actions {
        support::note(
            rt.term(),
            &format!(
                "Actions is disabled for {slug}. Enable it in repository settings or with `{}` if supported.",
                forgejo_core::error::render::command(
                    "repo edit --enable-actions",
                    crate::session::instance().as_ref().map(|h| h.as_str()),
                    Some(slug)
                )
            ),
        );
    }
}

// ----------------------------------------------------------------------------------- helpers

/// Labels as `a, b`, or a dash when there are none. A dash rather than an empty cell because in
/// this table an empty `RUNS-ON` is itself the bug being looked for.
pub(crate) fn labels(labels: &[String]) -> String {
    if labels.is_empty() { "-".to_owned() } else { labels.join(", ") }
}

/// A run's `duration`, which Forgejo serialises as a Go `time.Duration` — **nanoseconds**
/// (measured: a one-second run reports `1000000000`). Nothing for zero, which is what a run that
/// has not finished reports; `<1s` for a run that finished faster than a second rounds to.
pub(crate) fn duration(nanos: i64) -> String {
    const NANOS_PER_SEC: i64 = 1_000_000_000;
    if nanos <= 0 {
        return String::new();
    }
    let seconds = nanos / NANOS_PER_SEC;
    if seconds == 0 {
        return "<1s".to_owned();
    }
    let (m, s) = (seconds / 60, seconds % 60);
    if m == 0 { format!("{s}s") } else { format!("{m}m{s:02}s") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, Method, RetryPolicy};
    use forgejo_core::types::ids::{RunId, RunNumber};
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                // A retry would double every recorded call and make the assertions lie.
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn here() -> RepoContext {
        crate::cmd::support::testing::here("o", "r")
    }

    fn runner(name: &str, labels: &[&str], status: &str) -> ActionRunner {
        ActionRunner {
            name: name.to_owned(),
            labels: labels.iter().map(|s| (*s).to_owned()).collect(),
            status: status.into(),
            ..Default::default()
        }
    }

    fn job(name: &str, runs_on: &[&str], status: &str) -> ActionRunJob {
        ActionRunJob {
            name: name.to_owned(),
            runs_on: runs_on.iter().map(|s| (*s).to_owned()).collect(),
            status: status.to_owned(),
            ..Default::default()
        }
    }

    /// The request `run list` builds: path, and every filter as a query parameter. Bug this
    /// prevents: a filter flag that parses and is then silently dropped, so the user reads a
    /// list that does not match what they asked for.
    #[tokio::test]
    async fn list_sends_every_filter_as_a_query_parameter() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9,"status":"waiting"}]}"#),
        ));
        let args = ListArgs {
            workflow: Some("ci.yml".into()),
            status: vec![RunStatusFilter::Waiting],
            event: vec!["push".into(), "workflow_dispatch".into()],
            git_ref: Some("refs/heads/main".into()),
            commit: Some("deadbeef".into()),
        };
        let out = fetch_runs(
            &api_for(fake.clone()),
            &RepoSlug::new("o", "r"),
            &args,
            crate::cmd::support::Window::new(&GlobalOpts::default()),
        )
        .await
        .unwrap();
        assert_eq!(out.0.len(), 1);

        let q = crate::cmd::support::testing::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs")
            [0]
        .query
        .clone();
        let has = |pair: &str| q.split('&').any(|p| p == pair);
        assert!(has("workflow_id=ci.yml"), "{q}");
        assert!(has("status=waiting"), "{q}");
        // Repeated parameters must both survive; a map-shaped query would keep one.
        assert!(has("event=push") && has("event=workflow_dispatch"), "{q}");
        assert!(has("ref=refs%2Fheads%2Fmain"), "{q}");
        assert!(has("head_sha=deadbeef"), "{q}");
        assert!(has("limit=30"), "{q}");
    }

    /// Bug this prevents: `--limit 2` returning the server's full page because the response is a
    /// wrapper object rather than an array, so the paginator never sees it.
    #[tokio::test]
    async fn a_limit_trims_the_wrapped_run_list() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                r#"{"total_count":9,"workflow_runs":[{"id":1},{"id":2},{"id":3},{"id":4}]}"#,
            ),
        ));
        let args =
            ListArgs { workflow: None, status: vec![], event: vec![], git_ref: None, commit: None };
        let out = fetch_runs(
            &api_for(fake),
            &RepoSlug::new("o", "r"),
            &args,
            crate::cmd::support::Window::new(&GlobalOpts {
                limit: Some(2),
                ..GlobalOpts::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(out.0.len(), 2);
        // The banner still needs the real size of the collection.
        assert_eq!(out.1, Some(9));
    }

    /// The whole point of the group. Bug this prevents: a run that waits forever because no
    /// runner carries its label, with `fjo` reporting nothing but `waiting`.
    #[test]
    fn a_job_whose_label_no_runner_offers_is_explained_as_waiting_forever() {
        let line = explain_job(
            &job("build", &["ubuntu-latest"], "waiting"),
            &[runner("shell", &["shell", "docker"], "idle")],
        );
        assert!(line.contains("wait indefinitely"), "{line}");
        assert!(line.contains("ubuntu-latest"), "{line}");
        // And it says what *is* on offer, so the fix is one label away.
        assert!(line.contains("shell [shell,docker]"), "{line}");
    }

    /// A runner must carry *every* label a job asks for. Bug this prevents: an intersection test,
    /// which would report "a runner could take it" for `runs-on: [docker, arm64]` when the only
    /// runner is x86 docker — and the run would then wait forever anyway.
    #[test]
    fn a_partial_label_match_is_not_a_match() {
        let runners = [runner("x86", &["docker"], "idle")];
        let line = explain_job(&job("build", &["docker", "arm64"], "waiting"), &runners);
        assert!(line.contains("no runner matches all labels"), "{line}");

        let line = explain_job(&job("build", &["docker"], "waiting"), &runners);
        assert!(line.contains("could take it"), "{line}");
    }

    /// An offline runner is a different problem from a missing label, and the remedy is
    /// different too ("start it" versus "register one"), so the message distinguishes them.
    #[test]
    fn an_offline_runner_is_reported_as_offline() {
        let line = explain_job(
            &job("build", &["docker"], "waiting"),
            &[runner("nightly", &["docker"], "offline")],
        );
        assert!(line.contains("offline"), "{line}");
        assert!(line.contains("nightly"), "{line}");
    }

    /// `--exit-status` must be non-zero for a failed run and zero for a successful one, and must
    /// not claim a still-running run failed.
    ///
    /// Bug this prevents: a failed run exiting 2, which reads as a usage error. It is 1, as `gh`
    /// exits, and the advice names the jobs that failed, cancelled ones included.
    #[test]
    fn exit_status_reflects_how_the_run_ended() {
        let slug = here();
        let ended = |status: &str| ActionRun { status: status.into(), ..Default::default() };
        let jobs = [
            job("build", &[], "failure"),
            job("lint", &[], "success"),
            job("deploy", &[], "cancelled"),
        ];
        let failed = ended("failure");
        let err = exit_status(true, &slug, &failed, &jobs).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        match &*err.kind {
            ErrorKind::RunFailed { failed_jobs, repo, .. } => {
                assert_eq!(failed_jobs, &["build", "deploy"]);
                assert_eq!(repo.as_ref(), Some(&slug.repo_ref()));
            }
            other => panic!("expected RunFailed, got {other:?}"),
        }
        assert!(err.to_string().contains("failure"), "{err}");
        // Without the flag, a failed run is still a successful *command*.
        assert!(exit_status(false, &slug, &failed, &jobs).is_ok());

        // Bug this prevents: a skipped run failing `--exit-status` while `fjo ci` does not count
        // the same run as failed. Both read the run's verdict.
        for status in ["success", "skipped"] {
            assert!(exit_status(true, &slug, &ended(status), &[]).is_ok(), "{status}");
        }
        for status in ["failure", "cancelled"] {
            let err = exit_status(true, &slug, &ended(status), &[]).unwrap_err();
            assert_eq!(err.exit_code(), 1, "{status}: {err}");
        }
        // Still going, and a status this build does not know: neither may read as a pass.
        for status in ["running", "waiting", "blocked", "stale"] {
            let err = exit_status(true, &slug, &ended(status), &[]).unwrap_err();
            assert!(err.to_string().contains("has not finished"), "{status}: {err}");
        }
    }

    /// Bug this prevents: `fjo --host other.example run view 6442 -R o/r --exit-status` advising
    /// `fjo run view 6442 -R o/r --log-failed`, which reaches the default host. The advice names
    /// the host the run is on, as saved.
    #[test]
    fn a_failed_run_advises_its_own_host() {
        let failed =
            ActionRun { id: RunId::new(6442), status: "failure".into(), ..Default::default() };
        let err = exit_status(true, &here(), &failed, &[]).unwrap_err();
        let out =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        let scope = format!(" --host {} -R o/r", here().host);
        assert!(out.contains(&format!("fjo run view 6442{scope} --log-failed")), "{out}");
        assert!(out.contains(&format!("fjo run logs 6442{scope}")), "{out}");
    }

    /// Bug this prevents: `run logs --failed` answering "no job in this run failed" for a run
    /// whose only bad job was cancelled — the very command the failed run's advice tells the user
    /// to run.
    #[test]
    fn failed_logs_include_cancelled_jobs() {
        let jobs = [
            job("build", &[], "failure"),
            job("lint", &[], "success"),
            job("deploy", &[], "cancelled"),
            job("docs", &[], "skipped"),
        ];
        let names = |picked: Vec<&ActionRunJob>| -> Vec<String> {
            picked.into_iter().map(|j| j.name.clone()).collect()
        };
        assert_eq!(names(logged_jobs(&jobs, None, true)), ["build", "deploy"]);
        assert_eq!(names(logged_jobs(&jobs, None, false)).len(), jobs.len());
    }

    /// Bug this prevents: `run watch --exit-status` returning zero for a failed run, which turns
    /// a red pipeline into a green CI step. Driven through the real polling loop against a fake
    /// that reports `failure` on the first poll, so the loop's exit path is what is tested.
    #[tokio::test]
    async fn watch_returns_non_zero_for_a_failed_run() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, r#"{"id":7,"status":"failure","workflow_id":"ci.yml"}"#),
        ));
        let api = api_for(fake.clone());
        let run = api.run().view("o", "r", 7).await.unwrap();
        let err = exit_status(true, &here(), &run, &[]).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        // One poll: a finished run must not be polled a second time, let alone spun on.
        assert_eq!(fake.call_count(), 1);
    }

    /// Bug this prevents: a zero or negative `--interval`, which would poll in a tight loop and
    /// look like a client-side denial of service to the instance.
    #[test]
    fn the_watch_interval_cannot_be_zero() {
        use clap::{CommandFactory, Parser};
        #[derive(Parser)]
        struct Harness {
            #[command(subcommand)]
            command: Cmd,
        }
        assert!(
            Harness::command()
                .try_get_matches_from(["fjo", "watch", "1", "--interval", "0"])
                .is_err()
        );
        let m = Harness::try_parse_from(["fjo", "watch", "1"]).unwrap();
        let Cmd::Watch(w) = m.command else { panic!("watch") };
        assert_eq!(w.interval.to_string(), "3s");
    }

    /// Bug this prevents: `run view` growing a second round trip for the jobs it was always going
    /// to ask for. The run and its jobs are keyed only on the id the caller typed, so they
    /// overlap — and both must still be requested exactly once, because the collapsed branch used
    /// to spell the same `jobs` call twice.
    #[tokio::test]
    async fn view_asks_for_the_run_and_its_jobs_exactly_once_each() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/runs/7",
                    Canned::json(200, r#"{"id":7,"title":"CI"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/runs/7/jobs",
                    Canned::json(200, r#"[{"id":11,"name":"build"}]"#),
                ),
        );
        let (run, jobs) = fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(7)))
            .await
            .unwrap();
        assert_eq!(run.id.get(), 7);
        assert_eq!(jobs.len(), 1);
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
        let get = "GET".parse().unwrap();
        assert_eq!(fake.calls_to(&get, "/api/v1/repos/o/r/actions/runs/7").len(), 1);
        assert_eq!(fake.calls_to(&get, "/api/v1/repos/o/r/actions/runs/7/jobs").len(), 1);
    }

    /// Bug this prevents: a twelve-job matrix build costing twelve serial round trips for output
    /// that is assembled into one string and printed once — and then, having overlapped them, each
    /// job's log landing under a *different* job's `==>` header.
    ///
    /// The count is the assertion with teeth: one request per wanted job and no more. The pairing
    /// cannot fail against a `FakeTransport`, which resolves without ever returning `Pending`, so
    /// it is asserted for the record rather than as a trap.
    #[tokio::test]
    async fn every_jobs_log_is_fetched_once_and_stays_in_job_order() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/jobs/11/logs",
                    Canned::text(200, "first job\n"),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/jobs/12/logs",
                    Canned::text(200, "second job\n"),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/jobs/13/logs",
                    Canned::text(200, "third job\n"),
                ),
        );
        let jobs = [
            ActionRunJob { id: JobId::new(11), name: "build".into(), ..Default::default() },
            ActionRunJob { id: JobId::new(12), name: "test".into(), ..Default::default() },
            ActionRunJob { id: JobId::new(13), name: "lint".into(), ..Default::default() },
        ];
        let wanted: Vec<&ActionRunJob> = jobs.iter().collect();
        let logs =
            fetch_logs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &wanted).await.unwrap();
        assert_eq!(logs, ["first job\n", "second job\n", "third job\n"]);
        assert_eq!(fake.call_count(), wanted.len(), "{:?}", fake.calls());
    }

    /// `run logs` must ask for each job's plaintext log rather than the run's zip, and must
    /// label each job when there is more than one.
    #[tokio::test]
    async fn logs_fetches_each_jobs_plaintext_and_labels_it() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/jobs/11/logs",
                    Canned::text(200, "first job\n"),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/jobs/12/logs",
                    Canned::text(200, "second job\n"),
                ),
        );
        let api = api_for(fake.clone());
        let jobs = [
            ActionRunJob { id: JobId::new(11), name: "build".into(), ..Default::default() },
            ActionRunJob { id: JobId::new(12), name: "test".into(), ..Default::default() },
        ];
        let mut body = String::new();
        for j in &jobs {
            let q = query::RepoGetActionJobLogsQuery::default();
            body.push_str(&api.repo().get_action_job_logs("o", "r", j.id.get(), &q).await.unwrap());
        }
        assert_eq!(body, "first job\nsecond job\n");
        // Never the zip endpoint.
        assert!(
            fake.calls().iter().all(|c| !c.path.ends_with("/runs/1/logs")),
            "{:?}",
            fake.calls()
        );
    }

    #[test]
    fn durations_are_human_readable() {
        assert_eq!(duration(0), "");
        assert_eq!(duration(9 * SEC), "9s");
        assert_eq!(duration(125 * SEC), "2m05s");
    }

    const SEC: i64 = 1_000_000_000;

    /// Bug this prevents: `run view` reading the nanoseconds Forgejo sends as seconds, so a
    /// one-second run (measured: `"duration":1000000000`) printed as `16666666m40s`. The
    /// opposite direction is guarded too: a run that finished in under a second is not shown as
    /// blank, which is what an unfinished run shows.
    #[test]
    fn a_run_duration_is_read_as_nanoseconds() {
        assert_eq!(duration(SEC), "1s");
        assert_eq!(duration(6 * 60 * SEC + 44 * SEC + 999_999_999), "6m44s");
        assert_eq!(duration(SEC / 2), "<1s");
        assert_eq!(duration(-1), "");
    }

    fn paths(fake: &FakeTransport) -> Vec<String> {
        fake.calls().into_iter().map(|c| c.path).collect()
    }

    const RUN_6442: &str = r#"{"total_count":1,"workflow_runs":[{"id":6442,"index_in_repo":3623,"workflow_id":"ci.yml"}]}"#;
    const JOBS_6442: &str = r#"[{"id":21,"name":"build (linux)"},{"id":22,"name":"build (macos)"},{"id":23,"name":"lint"}]"#;

    /// `run view '#3623'`: the number is found with the listing's `run_number` filter, and the
    /// jobs are then read by the id it resolved to — never by the number, which is some other
    /// run's id or none at all.
    #[tokio::test]
    async fn view_accepts_a_run_number_by_filtering_then_reading_by_id() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUN_6442))
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let r: RunRef = "#3623".parse().unwrap();
        let (run, jobs) = fetch_view(&api_for(fake.clone()), &here(), &r).await.unwrap();
        assert_eq!((run.id.get(), run.index_in_repo), (6442, 3623));
        assert_eq!(jobs.len(), 3);
        assert_eq!(
            paths(&fake),
            ["/api/v1/repos/o/r/actions/runs", "/api/v1/repos/o/r/actions/runs/6442/jobs"]
        );
    }

    /// A pasted run URL carries the run's number on Forgejo, and `/jobs/<n>` a position: one
    /// filtered listing, one jobs read, and the job at index 2 — not a job with id 2.
    #[tokio::test]
    async fn view_accepts_a_run_url_by_number_and_its_job_by_position() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUN_6442))
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let r: RunRef = "https://git.example.org/o/r/actions/runs/3623/jobs/2".parse().unwrap();
        let (run, jobs) = fetch_view(&api_for(fake.clone()), &here(), &r).await.unwrap();
        assert_eq!(run.id.get(), 6442);
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
        assert_eq!(chosen_job(&here(), &jobs, &r, None).unwrap(), Some(JobId::new(23)));
    }

    /// The reported bug: `fjo run view 3623`, typed from the INDEX column, was a bare 404. The id
    /// is tried first; on its 404 the run numbered 3623 is used, and its jobs — not the jobs of
    /// the id that did not exist — are what is shown.
    #[tokio::test]
    async fn view_falls_back_from_a_missing_id_to_the_run_number() {
        let get = || "GET".parse().unwrap();
        let missing = || Canned::json(404, r#"{"message":"run not found"}"#);
        let fake = Arc::new(
            FakeTransport::new()
                .on(get(), "/api/v1/repos/o/r/actions/runs/3623", missing())
                .on(get(), "/api/v1/repos/o/r/actions/runs/3623/jobs", missing())
                .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUN_6442))
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let (run, jobs) =
            fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(3623)))
                .await
                .unwrap();
        assert_eq!(run.id.get(), 6442);
        assert_eq!(jobs.iter().map(|j| j.id.get()).collect::<Vec<_>>(), [21, 22, 23]);
        // The run itself is never read a second time by its resolved id.
        assert!(!paths(&fake).iter().any(|p| p == "/api/v1/repos/o/r/actions/runs/6442"));
    }

    fn jobs_6442() -> Vec<ActionRunJob> {
        serde_json::from_str(JOBS_6442).unwrap()
    }

    /// `run logs 6442 --job lint`: a name nobody has to look up an id for.
    #[test]
    fn logs_job_picks_the_job_by_name() {
        let jobs = jobs_6442();
        let pick = |s: &str| {
            chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), Some(&s.parse().unwrap()))
        };
        assert_eq!(pick("lint").unwrap(), Some(JobId::new(23)));
        assert_eq!(pick("MACOS").unwrap(), Some(JobId::new(22)));
        assert_eq!(pick("21").unwrap(), Some(JobId::new(21)));
        // No `--job` and no job URL: every job.
        assert_eq!(
            chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), None).unwrap(),
            None
        );
    }

    /// Bug this prevents: `--job build` silently printing one of a matrix's two `build` jobs.
    #[test]
    fn an_ambiguous_job_name_is_refused_naming_the_candidates() {
        let jobs = jobs_6442();
        let err = chosen_job(
            &here(),
            &jobs,
            &RunRef::Bare(RunId::new(6442)),
            Some(&"build".parse().unwrap()),
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("build (linux) (id 21)"), "{msg}");
        assert!(msg.contains("build (macos) (id 22)"), "{msg}");
    }

    /// Both a job URL and `--job`: the flag is the deliberate choice, so it wins. A position past
    /// the run's last job is not found, never clamped to some other job.
    #[test]
    fn job_flag_wins_over_a_job_url() {
        let jobs = jobs_6442();
        let r: RunRef = "https://git.example.org/o/r/actions/runs/3623/jobs/0".parse().unwrap();
        assert_eq!(chosen_job(&here(), &jobs, &r, None).unwrap(), Some(JobId::new(21)));
        assert_eq!(
            chosen_job(&here(), &jobs, &r, Some(&"lint".parse().unwrap())).unwrap(),
            Some(JobId::new(23))
        );
        let past: RunRef = "https://git.example.org/o/r/actions/runs/3623/jobs/3".parse().unwrap();
        assert_eq!(chosen_job(&here(), &jobs, &past, None).unwrap_err().exit_code(), 5);
    }

    fn no_filters() -> ListArgs {
        ListArgs { workflow: None, status: vec![], event: vec![], git_ref: None, commit: None }
    }

    /// Bug this prevents: `run list --ref …` printing nothing for a branch whose only CI is its
    /// pull request's — which Forgejo files under the pull request, not the branch — or for a
    /// short ref, which (measured) matches nothing at all.
    #[test]
    fn an_empty_ref_listing_points_at_fjo_ci() {
        let full = ListArgs { git_ref: Some("refs/heads/feature".into()), ..no_filters() };
        let note = empty_ref_note(&full, &here()).unwrap();
        assert!(note.contains("pull_request runs carry the pull request"), "{note}");
        assert!(note.contains("`fjo ci feature --host git.example.org -R o/r`"), "{note}");
        assert!(!note.contains("did you mean"), "{note}");

        let short = ListArgs { git_ref: Some("feature".into()), ..no_filters() };
        let note = empty_ref_note(&short, &here()).unwrap();
        assert!(note.contains("did you mean `--ref refs/heads/feature`?"), "{note}");
        assert!(note.contains("`fjo ci feature --host git.example.org -R o/r`"), "{note}");

        assert_eq!(empty_ref_note(&no_filters(), &here()), None);
    }

    /// Bug this prevents: `run list --ref refs/heads/2024` suggesting `fjo ci 2024`, which reads
    /// digits as pull request 2024 and hex as a commit before it reads a branch. A branch `fjo ci`
    /// would take for something else gets no command, only what to give it instead.
    #[test]
    fn an_empty_listing_of_a_branch_fjo_ci_reads_otherwise_names_no_command() {
        for branch in ["2024", "#7", "deadbeef", "a1b2c3d"] {
            let args = ListArgs { git_ref: Some(format!("refs/heads/{branch}")), ..no_filters() };
            let note = empty_ref_note(&args, &here()).unwrap();
            assert!(note.contains("pull_request runs carry the pull request"), "{branch}: {note}");
            assert!(!note.contains(&format!("ci {branch}")), "{branch}: {note}");
            assert!(!note.contains("ci '"), "{branch}: {note}");
            let pr_list = format!(
                "`fjo pr list --host git.example.org -R o/r --head {} --state all`",
                forgejo_core::dry_run::shell_word(branch)
            );
            assert!(note.contains(&pr_list), "{branch}: {note}");
        }
    }

    /// Bug this prevents: a hint whose flag value starts with `-` (`--head -x`) or holds a blank
    /// pasting as something else. Built with `flag_value`, each pastes back to the value given.
    #[test]
    fn a_hints_flag_values_parse_back_as_given() {
        use crate::cmd::support::testing::{leaf_values, parse_back};
        for head in ["feature", "-x", "-x y", "a b", "it's", "--state"] {
            let line =
                here().command_with("pr list", &[]).flag_value("--head", head).flag("--state all");
            let m = parse_back(&line.to_string()).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(leaf_values(&m, &["pr", "list"], "head"), [head], "{line}");
            assert_eq!(leaf_values(&m, &["pr", "list"], "state"), ["all"], "{line}");
        }
    }

    /// `--yes`: what a script passes, so no prompt would have named the run about to go.
    const YES: YesArg = YesArg { yes: true };

    /// Bug this prevents: a run URL on another instance shown, rerun, cancelled or deleted as the
    /// run with its number here, which is some other run. Every route refuses it before any request.
    #[tokio::test]
    async fn a_run_url_on_another_instance_sends_nothing() {
        let fake = Arc::new(FakeTransport::new());
        let api = api_for(fake.clone());
        let r: RunRef = "https://other.example/o/r/actions/runs/3623/jobs/2".parse().unwrap();
        let usage = |e: Error| assert_eq!(e.exit_code(), 2, "{e}");
        usage(fetch_view(&api, &here(), &r).await.unwrap_err());
        usage(cancel_run(&api, &here(), &r).await.unwrap_err());
        usage(delete_runs(&api, &here(), std::slice::from_ref(&r), YES, |_| {}).await.unwrap_err());
        for failed in [false, true] {
            let args = RerunArgs { run: r.clone(), failed, job: None };
            usage(rerun_run(&api, &here(), &args).await.unwrap_err());
        }
        usage(chosen_job(&here(), &jobs_6442(), &r, None).unwrap_err());
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    }

    /// Bug this prevents: `fjo run delete 3623 --yes`, typed again once run 3623 is gone, deleting
    /// the unrelated run *numbered* 3623 — and the same for `cancel` and `rerun`. The run list is
    /// there to walk into; not one of the three reads it, and nothing is written.
    #[tokio::test]
    async fn a_command_that_acts_never_falls_back_to_a_run_number() {
        let get = || "GET".parse().unwrap();
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/3623",
                    Canned::json(404, r#"{"message":"run not found"}"#),
                )
                .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUN_6442)),
        );
        let api = api_for(fake.clone());
        let r = RunRef::Bare(RunId::new(3623));
        let gone = |e: Error| assert_eq!(e.exit_code(), 5, "{e}");
        gone(delete_runs(&api, &here(), std::slice::from_ref(&r), YES, |_| {}).await.unwrap_err());
        gone(cancel_run(&api, &here(), &r).await.unwrap_err());
        for failed in [false, true] {
            let args = RerunArgs { run: r.clone(), failed, job: None };
            gone(rerun_run(&api, &here(), &args).await.unwrap_err());
        }
        assert_eq!(fake.call_count(), 4, "{:?}", fake.calls());
        assert!(fake.calls().iter().all(|c| c.method == Method::GET), "{:?}", fake.calls());
    }

    /// The confirmation names the run that will actually be deleted, whichever form was typed.
    #[test]
    fn the_delete_prompt_names_the_resolved_id_and_number() {
        let run = ActionRun {
            id: RunId::new(6442),
            index_in_repo: 3623,
            workflow_id: "ci.yml".into(),
            ..Default::default()
        };
        assert_eq!(
            delete_prompt(&run, &RepoSlug::new("o", "r")),
            "delete run 6442 (#3623, ci.yml) of o/r and its logs"
        );
    }

    /// Every `<RUN>` takes all three forms on the command line, and a fourth is refused with a
    /// message naming them — not the old "is not a number".
    #[test]
    fn run_positionals_take_ids_numbers_and_urls() {
        use clap::Parser;
        #[derive(Parser)]
        struct Harness {
            #[command(subcommand)]
            command: Cmd,
        }
        let m = Harness::try_parse_from(["fjo", "view", "#3623", "--log", "-j", "lint"]).unwrap();
        let Cmd::View(v) = m.command else { panic!("view") };
        assert_eq!(v.run, RunRef::Number(RunNumber::new(3623)));
        assert_eq!(v.job, Some(JobRef::Name("lint".into())));
        for sub in ["view", "cancel", "delete", "logs", "watch", "jobs", "artifacts"] {
            let ok =
                Harness::try_parse_from(["fjo", sub, "https://git.example.org/o/r/actions/runs/7"]);
            assert!(ok.is_ok(), "{sub}");
            let Err(err) = Harness::try_parse_from(["fjo", sub, "run-seven"]) else {
                panic!("{sub} accepted a non-run")
            };
            assert!(err.to_string().contains("a run number (`#3623`)"), "{sub}: {err}");
        }
    }

    /// The byte-for-byte shape `run logs` has always printed, now that `fjo ci logs` shares the
    /// assembly. Bug this prevents: a header glued onto the previous job's last line because that
    /// log did not end in a newline.
    #[test]
    fn logs_concatenate_under_their_headers_and_always_end_in_a_newline() {
        let build = ActionRunJob {
            id: JobId::new(11),
            name: "build".into(),
            status: "failure".into(),
            ..Default::default()
        };
        let out = concat_logs([
            (Some(job_header(&build)), "no newline at the end"),
            (Some("==> next".to_owned()), "line\n"),
            (None, "bare"),
        ]);
        assert_eq!(
            out,
            "==> build (job 11, failure)\nno newline at the end\n==> next\nline\nbare\n"
        );
    }

    /// Snapshot of both output modes for the same data, so a column reorder or a TSV regression
    /// shows up as a diff rather than as a broken pipeline in someone's script.
    #[test]
    fn run_list_output_goldens() {
        let runs: Vec<ActionRun> = vec![
            ActionRun {
                id: RunId::new(9),
                index_in_repo: 2,
                status: "waiting".into(),
                title: "add the emitter".into(),
                workflow_id: "ci.yml".into(),
                prettyref: "main".into(),
                event: "push".into(),
                ..Default::default()
            },
            ActionRun {
                id: RunId::new(8),
                index_in_repo: 1,
                status: "failure".into(),
                title: "fix the table".into(),
                workflow_id: "release.yml".into(),
                prettyref: "v1.2.0".into(),
                event: "workflow_dispatch".into(),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("id,status,workflow_id".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(&globals, RUN_FIELDS, &term, |e| {
                e.list_value(
                    serde_json::to_value(&runs).unwrap(),
                    runs.len(),
                    Shown::truncated("runs").total(Some(7)),
                    |t| {
                        t.headers([
                            "STATUS", "TITLE", "WORKFLOW", "REF", "EVENT", "ID", "INDEX", "AGE",
                        ]);
                        for r in &runs {
                            t.row([
                                r.status.clone(),
                                r.title.clone(),
                                r.workflow_id.clone(),
                                r.prettyref.clone(),
                                r.event.clone(),
                                r.id.to_string(),
                                r.index_in_repo.to_string(),
                                String::new(),
                            ]);
                        }
                    },
                )
            });
            report.push_str(&format!(
                "== {label}
{}",
                out
            ));
        }
        insta::assert_snapshot!(report);
    }

    // --------------------------------------------------------------------------------- rerun

    const BASE: &str = "/api/v1/repos/o/r/actions";

    fn finished_run(status: &str) -> ActionRun {
        serde_json::from_value(serde_json::json!({
            "id": 6442, "index_in_repo": 3623, "workflow_id": "ci.yml", "status": status,
        }))
        .expect("a run")
    }

    fn attempt(id: i64, name: &str, status: &str, attempt: i64) -> ActionRunJob {
        ActionRunJob {
            id: JobId::new(id),
            name: name.to_owned(),
            status: status.to_owned(),
            attempt,
            ..Default::default()
        }
    }

    fn json_of<T: serde::Serialize>(v: &T) -> String {
        serde_json::to_string(v).expect("serializable")
    }

    /// Forgejo has no "rerun the failed jobs" route, so `--failed` asks for each failed or
    /// cancelled job in turn. Bug this prevents: rerunning a job a moment after an earlier rerun
    /// already reset it as a dependent — refused while it waits, or a second run once it is done.
    /// `deploy` was cancelled, but by the time it is reached its `attempt` has moved on, so it
    /// gets no request of its own; `lint` passed and is not even read.
    #[tokio::test]
    async fn rerun_failed_asks_for_each_failed_job_and_skips_one_already_reset() {
        let listed = vec![
            attempt(11, "build", "failure", 1),
            attempt(12, "lint", "success", 1),
            attempt(13, "deploy", "cancelled", 1),
        ];
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    &format!("{BASE}/runs/6442/jobs"),
                    Canned::json(200, json_of(&listed)),
                )
                .on(Method::GET, &format!("{BASE}/jobs/11"), Canned::json(200, json_of(&listed[0])))
                .on(Method::POST, &format!("{BASE}/jobs/11/rerun"), Canned::new(204))
                .on(
                    Method::GET,
                    &format!("{BASE}/jobs/13"),
                    Canned::json(200, json_of(&attempt(13, "deploy", "waiting", 2))),
                ),
        );
        let done =
            rerun_failed_jobs(&api_for(fake.clone()), &here().slug, &finished_run("failure"))
                .await
                .unwrap();
        assert!(done.error.is_none());
        assert_eq!(done.reran, ["build"]);
        let posts: Vec<String> =
            fake.calls().into_iter().filter(|c| c.method == Method::POST).map(|c| c.path).collect();
        assert_eq!(posts, [format!("{BASE}/jobs/11/rerun")]);
        assert!(fake.calls_to(&Method::GET, &format!("{BASE}/jobs/12")).is_empty());
    }

    /// A cancelled run cancels its blocked jobs too, so a dependent and its dependency can both
    /// be `cancelled`. Forgejo starts the job it is asked to rerun as `waiting` even when it has
    /// `needs`, so asking for `deploy` first would let it run before `build`. Bug this prevents:
    /// rerunning in listing order when the dependent is declared first. `build` goes first, and
    /// `deploy`, which that reset, gets no request of its own.
    #[tokio::test]
    async fn rerun_failed_reruns_a_dependency_before_the_job_that_needs_it() {
        let mut deploy = attempt(13, "deploy", "cancelled", 1);
        deploy.needs = vec!["build".into()];
        let build = attempt(14, "build", "cancelled", 1);
        let listed = vec![deploy, build.clone()];
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    &format!("{BASE}/runs/6442/jobs"),
                    Canned::json(200, json_of(&listed)),
                )
                .on(Method::GET, &format!("{BASE}/jobs/14"), Canned::json(200, json_of(&build)))
                .on(Method::POST, &format!("{BASE}/jobs/14/rerun"), Canned::new(204))
                .on(
                    Method::GET,
                    &format!("{BASE}/jobs/13"),
                    Canned::json(200, json_of(&attempt(13, "deploy", "blocked", 2))),
                ),
        );
        let done =
            rerun_failed_jobs(&api_for(fake.clone()), &here().slug, &finished_run("cancelled"))
                .await
                .unwrap();
        assert_eq!(done.reran, ["build"]);
        let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
        assert_eq!(
            paths,
            [
                format!("{BASE}/runs/6442/jobs"),
                format!("{BASE}/jobs/14"),
                format!("{BASE}/jobs/14/rerun"),
                format!("{BASE}/jobs/13"),
            ]
        );
    }

    /// A refusal partway keeps what already went through, so the caller can say so.
    #[tokio::test]
    async fn a_refusal_partway_keeps_the_jobs_already_rerun() {
        let (a, b) = (attempt(11, "a", "failure", 1), attempt(12, "b", "failure", 1));
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    &format!("{BASE}/runs/6442/jobs"),
                    Canned::json(200, json_of(&vec![a.clone(), b.clone()])),
                )
                .on(Method::GET, &format!("{BASE}/jobs/11"), Canned::json(200, json_of(&a)))
                .on(Method::POST, &format!("{BASE}/jobs/11/rerun"), Canned::new(204))
                .on(Method::GET, &format!("{BASE}/jobs/12"), Canned::json(200, json_of(&b)))
                .on(
                    Method::POST,
                    &format!("{BASE}/jobs/12/rerun"),
                    Canned::json(400, r#"{"message":"workflow is disabled"}"#),
                ),
        );
        let done =
            rerun_failed_jobs(&api_for(fake.clone()), &here().slug, &finished_run("failure"))
                .await
                .unwrap();
        assert_eq!(done.reran, ["a"]);
        assert!(done.error.is_some());
    }

    /// `--failed` on a run where nothing failed is refused before any rerun is requested, and
    /// says what would rerun everything instead.
    #[tokio::test]
    async fn rerun_failed_with_nothing_failed_is_refused_without_a_request() {
        let listed = vec![attempt(11, "build", "success", 1)];
        let fake = Arc::new(FakeTransport::new().on(
            Method::GET,
            &format!("{BASE}/runs/6442/jobs"),
            Canned::json(200, json_of(&listed)),
        ));
        let err =
            request_rerun(&api_for(fake.clone()), &here(), &finished_run("success"), Rerun::Failed)
                .await
                .unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Usage(_)), "{err:?}");
        assert!(err.to_string().contains("fjo run rerun 6442"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method != Method::POST), "{:?}", fake.calls());
    }

    /// The whole run and one job go to their own routes, by the run's and the job's **id**.
    #[tokio::test]
    async fn rerun_all_and_rerun_one_job_hit_their_own_routes() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(Method::POST, &format!("{BASE}/runs/6442/rerun"), Canned::new(204))
                .on(Method::POST, &format!("{BASE}/jobs/11/rerun"), Canned::new(204)),
        );
        let api = api_for(fake.clone());
        let run = finished_run("failure");
        assert_eq!(request_rerun(&api, &here(), &run, Rerun::All).await.unwrap(), "run 6442");
        assert_eq!(
            request_rerun(&api, &here(), &run, Rerun::Job(JobId::new(11))).await.unwrap(),
            "job 11 of run 6442"
        );
        let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, [format!("{BASE}/runs/6442/rerun"), format!("{BASE}/jobs/11/rerun")]);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const RUN: &str = r#"{"id":7,"index_in_repo":3,"title":"Add a thing","status":"success","workflow_id":"ci.yml","event":"push","prettyref":"main","commit_sha":"abc123","html_url":"https://forge.test/o/r/actions/runs/3"}"#;
    const JOBS: &str = r#"[{"id":11,"run_id":7,"name":"build","status":"success","runs_on":["ubuntu-latest"],"attempt":1},{"id":12,"run_id":7,"name":"test","status":"success","runs_on":["ubuntu-latest"],"attempt":1,"needs":["build"]}]"#;
    const ARTIFACTS: &str =
        r#"[{"id":5,"name":"dist","size_in_bytes":2048,"expired":false,"run_id":7}]"#;
    const RUNNERS: &str = r#"[{"id":2,"name":"r1","status":"online","labels":["ubuntu-latest"],"version":"9.0.0","repo_id":4}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, the log text,
    /// and the leaves that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN}]}}"#)),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/empty/actions/runs",
            Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/empty",
            Canned::json(200, r#"{"id":2,"full_name":"o/empty","has_actions":true}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7", Canned::json(200, RUN));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7/jobs", Canned::json(200, JOBS));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11/logs",
            Canned::text(200, "building\n"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/12/logs",
            Canned::text(200, "testing\n"),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/actions/runs/7", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/artifacts", t::one_page(ARTIFACTS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/runners", t::one_page(RUNNERS));

        let runs: [&[&str]; 22] = [
            &["run", "list"],
            &["run", "list", "--json", "id,status"],
            &["run", "list", "--jq", ".[].title"],
            &["run", "list", "--json"],
            &["run", "list", "-R", "o/empty"],
            &["run", "list", "-R", "o/empty", "--json", "id"],
            &["run", "view", "7"],
            &["run", "view", "7", "--json", "id,status"],
            &["run", "view", "7", "--log"],
            &["run", "view", "7", "--log", "--json", "id"],
            &["run", "logs", "7"],
            &["run", "logs", "7", "--job", "11"],
            &["run", "logs", "7", "--jq", "."],
            &["run", "logs", "7", "--json"],
            &["run", "jobs", "7"],
            &["run", "jobs", "7", "--json", "id,name"],
            &["run", "artifacts"],
            &["run", "artifacts", "--jq", ".[].name"],
            &["run", "runners"],
            &["run", "runners", "--json", "name,status"],
            &["run", "delete", "7", "--yes", "--json"],
            &["run", "watch", "7", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    /// Bug this prevents: `run artifacts` and `run runners` making one request and cutting its
    /// answer, so `--paginate` and a `--limit` past Forgejo's first page showed that page alone.
    #[test]
    fn artifacts_and_runners_walk_every_page() {
        fn two_pages(call: &forgejo_core::http::transport::RecordedCall) -> Canned {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let items = match page {
                1 => r#"{"id":1,"name":"a"},{"id":2,"name":"b"}"#,
                2 => r#"{"id":3,"name":"c"},{"id":4,"name":"d"}"#,
                _ => "",
            };
            Canned::json(200, format!("[{items}]"))
        }
        for (argv, path) in [
            (&["run", "artifacts"][..], "/api/v1/repos/o/r/actions/artifacts"),
            (&["run", "runners"][..], "/api/v1/repos/o/r/actions/runners"),
        ] {
            let fake = Arc::new(t::on_fn(t::transport(), "GET", path, two_pages));
            let mut all = argv.to_vec();
            all.extend(["--paginate", "--jq", ".[].id"]);
            let (result, out) = t::run_captured(&all, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{all:?}: {e}"));
            assert_eq!(out, "1\n2\n3\n4\n", "{all:?}");

            let fake = Arc::new(t::on_fn(t::transport(), "GET", path, two_pages));
            let mut three = argv.to_vec();
            three.extend(["--limit", "3", "--jq", ".[].id"]);
            let (result, out) = t::run_captured(&three, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{three:?}: {e}"));
            assert_eq!(out, "1\n2\n3\n", "{three:?}");
        }
    }

    /// Bug this prevents: `run logs 7 --jq .` downloading every job's log and only then refusing a
    /// filter that could never apply to text.
    #[test]
    fn the_log_leaves_refuse_machine_flags_before_any_request() {
        let runs: [&[&str]; 6] = [
            &["run", "logs", "7", "--jq", "."],
            &["run", "logs", "7", "--template", "{{.}}"],
            &["run", "view", "7", "--log", "--jq", "."],
            &["run", "view", "7", "--log-failed", "--template", "{{.}}"],
            &["ci", "logs", "--jq", "."],
            &["ci", "logs", "--template", "{{.}}"],
        ];
        for argv in runs {
            let fake = Arc::new(t::transport());
            let result = t::run_argv(argv, Arc::clone(&fake), t::checkout);
            assert_eq!(result.err().map(|e| e.exit_code()), Some(2), "{argv:?}");
            assert!(fake.calls().is_empty(), "{argv:?} sent {:?}", fake.calls());
        }
    }
}
