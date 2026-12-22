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
//! Every `<RUN>` positional is a [`RunRef`], resolved by [`resolve_run`](run_ref::resolve_run) before anything else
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
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;

use crate::args::{EndBound, LocalRev, RunStatusFilter, TimeBound, UserArg, YesArg};
use crate::cmd::support::transfer::Save;
use crate::cmd::support::{self, Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;
use run_ref::{JobRef, RunRef};

mod artifacts;
mod cancel;
mod commit;
mod delete;
mod download;
mod follow;
mod jobs;
mod list;
pub(crate) mod log_shape;
mod logs;
mod pick;
mod rerun;
pub(crate) mod run_ref;
mod runners;
mod view;
mod wait;
mod watch;

pub(crate) use list::or_actions_are_off;
pub(crate) use log_shape::LogShape;
pub(crate) use logs::{Part, concat_logs, fetch_logs};
pub(crate) use rerun::rerun_failed_jobs;
pub(crate) use runners::diagnose_waiting;

/// How many job logs [`fetch_logs`] fetches at once.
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
    /// Cancel a run that has not ended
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
    /// Download a run's artifacts, or the archive of its logs
    #[command(long_about = "\
Download a run's artifacts. Each is unpacked into a directory of its own name below --dir, or
into --dir itself when one -n picks a single artifact; --zip keeps the archives as they are.
Nothing is written unless everything can be, and nothing outside --dir.

--logs downloads the archive of the run's logs instead, with every attempt of every job.
`fjo run logs` prints the logs of the latest attempts.

  fjo run download 6442
  fjo run download 6442 -n dist -D build
  fjo run download '#3623' --logs")]
    Download(DownloadArgs),
    /// List the runners that could pick up this repository's jobs, and their labels
    Runners(RunnersArgs),
}

#[derive(Debug, Default, ClapArgs)]
pub struct ListArgs {
    /// Only runs of this workflow: its file (`ci.yml`) or its `name:`
    #[arg(short = 'W', long, value_name = "WORKFLOW")]
    pub workflow: Option<String>,
    /// Only runs with this status; several (`-s failure,cancelled`) match any of them
    #[arg(short = 's', long, value_name = "STATUS", value_enum, value_delimiter = ',')]
    pub status: Vec<RunStatusFilter>,
    /// Only runs triggered by this event, e.g. `push`, `workflow_dispatch`; repeatable
    #[arg(long, value_name = "EVENT")]
    pub event: Vec<String>,
    /// Only runs on this branch. Not those of its pull requests, which have a ref of their own
    #[arg(short = 'b', long, value_name = "BRANCH", conflicts_with = "git_ref",
          value_parser = crate::args::ref_name)]
    pub branch: Option<String>,
    /// Only runs for this git reference, e.g. `refs/tags/v1.0` or `refs/pull/12/head`
    #[arg(long = "ref", value_name = "REF", value_parser = crate::args::ref_name)]
    pub git_ref: Option<String>,
    /// Only runs for this commit: a SHA, short or whole, or a revision such as `HEAD`
    #[arg(long, value_name = "REV")]
    pub commit: Option<LocalRev>,
    /// Only runs triggered by this user; `@me` for yourself
    #[arg(short = 'u', long, value_name = "LOGIN")]
    pub user: Option<UserArg>,
    /// Only runs created at or after this: a date, an RFC 3339 instant, or a duration ago (`24h`)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only runs created up to this point, same formats as --since; a date includes that day
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Print the run's logs instead of its summary
    #[arg(long)]
    pub log: bool,
    /// Print only what the failed steps of the jobs that failed wrote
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
    /// Show the run alone: no job rows, and one request instead of two
    #[arg(long = "no-jobs", conflicts_with_all = ["log", "log_failed", "job"])]
    pub no_jobs: bool,
    #[command(flatten)]
    pub shape: LogShape,
}

#[derive(Debug, ClapArgs)]
pub struct RerunArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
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
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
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
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Only the jobs that failed, and of each only the steps that failed
    #[arg(long)]
    pub failed: bool,
    #[command(flatten)]
    pub shape: LogShape,
    /// Follow the logs: wait for each job to start, and print its lines as they are written
    #[arg(short = 'f', long, conflicts_with_all = ["failed", "tail"])]
    pub follow: bool,
    /// How long to wait between polls while following (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = follow::INTERVAL,
          requires = "follow")]
    pub interval: support::Interval,
    /// Stop following after this long, exiting 8 (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION", requires = "follow")]
    pub timeout: Option<support::Timeout>,
}

#[derive(Debug, ClapArgs)]
pub struct WatchArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// How long to wait between polls (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = watch::INTERVAL)]
    pub interval: support::Interval,
    /// Stop waiting after this long, exiting 8 (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<support::Timeout>,
    /// Refuse, exiting 1, unless the run is of this commit: a SHA, short or whole, or a revision
    /// such as `HEAD`
    #[arg(long = "expect-head", value_name = "REV")]
    pub expect_head: Option<LocalRev>,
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
pub struct DownloadArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Only the artifact with this name; repeatable
    #[arg(short = 'n', long, value_name = "NAME")]
    pub name: Vec<String>,
    /// Keep each artifact as its ZIP archive instead of unpacking it
    #[arg(long, conflicts_with = "logs")]
    pub zip: bool,
    /// Download the archive of the run's logs, a ZIP, instead of its artifacts
    #[arg(long, conflicts_with = "name")]
    pub logs: bool,
    #[command(flatten)]
    pub dest: Save,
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
            Cmd::List(a) => list::list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view::view(rt, emit, globals, &api, a).await,
            Cmd::Rerun(a) => rerun::rerun(rt, globals, &api, a).await,
            Cmd::Cancel(a) => cancel::cancel(rt, emit, globals, &api, a).await,
            Cmd::Delete(a) => delete::delete(rt, globals, &api, a).await,
            Cmd::Logs(a) => logs::logs(rt, emit, globals, &api, a).await,
            Cmd::Watch(a) => watch::watch(rt, globals, &api, a).await,
            Cmd::Jobs(a) => jobs::jobs(rt, emit, globals, &api, a).await,
            Cmd::Artifacts(a) => artifacts::artifacts(rt, emit, globals, &api, a).await,
            Cmd::Download(a) => download::download(rt, emit, globals, &api, a).await,
            Cmd::Runners(a) => runners::runners(rt, emit, globals, &api, a).await,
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
        Cmd::View(_) | Cmd::Cancel(_) => RUN_FIELDS,
        Cmd::Jobs(_) => JOB_FIELDS,
        Cmd::Artifacts(_) => FieldTable::Op("ListActionRunArtifacts"),
        Cmd::Runners(_) => FieldTable::Op("getRepoRunners"),
        Cmd::Logs(_) => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::Download(_) => FieldTable::Prose("it writes files and prints no document"),
        Cmd::Rerun(_) | Cmd::Delete(_) | Cmd::Watch(_) => {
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
mod output_contract;
#[cfg(test)]
mod tests;
