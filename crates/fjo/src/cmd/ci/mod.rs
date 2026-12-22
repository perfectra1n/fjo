//! `fjo ci` — CI status, logs and watching for a pull request, branch or commit.
//!
//! The *context* layer over `fjo run`: where `fjo run` addresses one run precisely, `fjo ci`
//! answers "what is CI doing for this pull request / branch / commit / where I am" and goes from
//! there to logs and watch without the user ever typing an id. The commit SHA is the join key
//! throughout — a target resolves to a SHA, and runs are listed with the server-side `head_sha`
//! filter, which (unlike `--ref`) finds `pull_request` runs, which Forgejo files under the pull
//! request rather than the branch. [`target`] is that resolution.
//!
//! # `fjo ci rerun`, on Forgejo 17's routes
//!
//! Forgejo 16 had no route to rerun a run or a job (measured on 16.0.5: `POST …/actions/runs/
//! {id}/rerun` was a router 404), so this port first shipped without the `gea` original's
//! `ci rerun`. Forgejo 17 added `POST …/actions/runs/{id}/rerun` and `POST …/actions/jobs/{id}/
//! rerun`, but not Gitea's "rerun the failed jobs" route, which is the one `gea ci rerun` takes.
//! So `fjo ci rerun` asks for each failed job of each failed run in turn — see
//! `run::rerun_failed_jobs` — and needs Forgejo 17.
//!
//! # Built for a reader who is a script as often as a person
//!
//! * **No pickers.** An ambiguous `--job` is refused with every candidate listed, labelled with
//!   its workflow, never guessed and never prompted for.
//! * **The exit code is the verdict.** `fjo ci` exits 1 (`ErrorKind::CiFailed`) when a selected
//!   run failed, 8 (`ErrorKind::CiPending`) while one is unfinished, 0 otherwise — under
//!   `--json` too, as `fjo pr checks` does — so `case $?` is all a script needs.
//! * **Every human view ends with the next command**, on stdout so an agent reading the output
//!   sees it: `next: fjo ci logs 2626` when something failed, `next: fjo ci watch 2626` while
//!   something is running.
//!
//! # Superseded runs are hidden
//!
//! One commit collects several runs of one workflow: a re-push, a manual rerun, a cancelled
//! duplicate. Only the newest says anything about the commit now, so every subcommand works on
//! [`target::latest_per_workflow`]'s selection; `fjo ci status --all` shows the rest.
//!
//! See `docs/superpowers/specs/2026-10-09-ci-porcelain-design.md`, including its section on
//! where Forgejo diverges from the Gitea port this was translated from.

mod logs;
pub(crate) mod target;
mod view;
mod watch;

use std::io::Write;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_model::ActionRun;

use crate::cmd::run::{RUN_FIELDS, warn_if_actions_disabled};
use crate::cmd::run_ref::JobRef;
use crate::cmd::support;
use crate::cmd::support::listing::{self as emit, Fields, Listing};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use target::{Resolved, latest_per_workflow, sort_for_display};

pub(crate) use view::job_failed;

/// `fjo ci --help`. Set on the `Porcelain::Ci` variant, because a variant's doc comment
/// overrides a `long_about` on the struct it wraps.
pub const LONG_ABOUT: &str = "\
CI status and logs for a pull request, branch or commit.

TARGET is one of:
  (nothing)        the branch you are on, as the server has it
  42, #42, a URL   a pull request
  f36d1a7          a commit (7-40 hex characters, at least one a letter)
  anything else    a branch; its open pull request when it has one

Every target becomes one commit, and fjo ci shows the Actions runs for that commit,
including pull_request runs, which Forgejo files under the pull request, not the branch. Only the newest run of
each workflow is shown; a run it superseded is hidden (`fjo ci status --all` shows it).

`fjo ci [TARGET]` is `fjo ci status [TARGET]`. A branch named like a subcommand needs
the explicit form: `fjo ci status logs`.

Exit codes: 0 when every run passed (skipped counts as passed), 1 when a run failed,
8 while a run has not finished. The same under --json.

  fjo ci                     # CI for the branch you are on
  fjo ci 2626                # CI for pull request #2626
  fjo ci logs 2626           # the logs of its failed jobs
  fjo ci watch && fjo pr merge
  fjo ci --json id,status,workflow_id";

#[derive(Debug, ClapArgs)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Cmd>,
    // Bare `fjo ci [TARGET]` is `fjo ci status [TARGET]`.
    #[command(flatten)]
    pub status: StatusArgs,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show the CI runs for a target, failed jobs first (the default)
    #[command(long_about = "\
Show the CI runs for a target: each workflow's newest run, failed first, with the jobs
that failed under it and why a waiting job is waiting. Ends with the next command to run.

Exit codes: 0 passed, 1 failed, 8 still running. The same under --json.

  fjo ci status
  fjo ci status 2626 --workflow ci.yml
  fjo ci status main --all --json id,status,workflow_id")]
    Status(StatusArgs),
    /// Print the logs of the failed jobs
    #[command(long_about = "\
Print job logs for a target's runs, each under a `==> workflow / job (run, job) <==`
header. By default only the jobs that failed; --all prints every job, --job one.

When nothing failed: exit 8 if something is still running, else 0.

  fjo ci logs
  fjo ci logs 2626 --job \"Fast Checks\"
  fjo ci logs main --all --workflow ci.yml")]
    Logs(LogsArgs),
    /// Wait for a target's CI to finish, then show it
    #[command(long_about = "\
Poll a target's runs until every one has finished, printing each status change to
stderr, then print `fjo ci status` and exit as it does (--exit-status is implied: 0
passed, 1 failed). When no run exists yet, keep polling up to --appear-timeout.

A run that has failed is finished even while its other jobs still run: nothing they do
can make it pass, so the verdict is reported at once.

Ctrl-C stops it at once.

  fjo ci watch
  fjo ci watch 2626 --interval 10
  fjo ci watch && fjo pr merge")]
    Watch(WatchArgs),
    /// Rerun the failed jobs of every failed run
    #[command(long_about = "\
For each of a target's runs that failed, rerun its failed and cancelled jobs (and the jobs
that depend on them) — what `fjo run rerun --failed` does for one run. Runs that passed
are not touched. A run the server refuses is reported and the rest are still rerun; the
exit code is then non-zero. Prints the `fjo ci watch` command that follows the reruns.

A rerun deletes the run's artifacts, those of jobs it does not rerun included: Forgejo
keeps artifacts per run, not per job.

Needs Forgejo 17 or later: earlier releases have no rerun route.

  fjo ci rerun
  fjo ci rerun 2626 --workflow ci.yml")]
    Rerun(RerunArgs),
}

// No doc comment on purpose: it would become the `about` of whatever flattens this struct, and
// bare `fjo ci` flattens it.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct StatusArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Also show runs a newer run of the same workflow superseded
    #[arg(long)]
    pub all: bool,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE")]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Default, ClapArgs)]
pub struct LogsArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Every job's log, not only the failed ones
    #[arg(long, conflicts_with = "job")]
    pub all: bool,
    /// Only this job: an id, or a name matched across every run
    #[arg(short = 'j', long, value_name = "ID|NAME")]
    pub job: Option<JobRef>,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE")]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, ClapArgs)]
pub struct WatchArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Seconds between polls
    #[arg(short = 'i', long, value_name = "SECONDS", default_value_t = 5,
          value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub interval: u64,
    /// Seconds to wait for a first run to appear before giving up
    #[arg(long = "appear-timeout", value_name = "SECONDS", default_value_t = 60,
          value_parser = clap::value_parser!(u64).range(0..=86400))]
    pub appear_timeout: u64,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE")]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Default, ClapArgs)]
pub struct RerunArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<String>,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE")]
    pub workflow: Option<String>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `fjo ci --json` needs no host, no token and no network.
    if emit::discover(globals, fields_for(args.command.as_ref()))? {
        return Ok(());
    }
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        match &args.command {
            None => status(&rt, globals, &api, &args.status).await,
            Some(Cmd::Status(a)) => status(&rt, globals, &api, a).await,
            Some(Cmd::Logs(a)) => logs::run(&rt, globals, &api, a).await,
            Some(Cmd::Watch(a)) => watch::run(&rt, globals, &api, a).await,
            Some(Cmd::Rerun(a)) => rerun(&rt, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against. Only `status` prints a document;
/// `logs` is a text pump and `watch`/`rerun` end in `status`'s human view or a next step.
fn fields_for(cmd: Option<&Cmd>) -> Fields {
    match cmd {
        None | Some(Cmd::Status(_)) => RUN_FIELDS,
        Some(Cmd::Logs(_) | Cmd::Watch(_) | Cmd::Rerun(_)) => Fields::None,
    }
}

/// The first seven characters of a SHA.
pub(crate) fn sha7(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The runs a subcommand works on: the newest per workflow (or all of them), optionally one
/// workflow's, in the order that puts what needs attention first.
pub(crate) fn select<'a>(
    runs: &'a [ActionRun],
    all: bool,
    workflow: Option<&str>,
) -> Vec<&'a ActionRun> {
    let mut picked = if all {
        let mut every: Vec<&ActionRun> = runs.iter().collect();
        sort_for_display(&mut every);
        every
    } else {
        latest_per_workflow(runs)
    };
    if let Some(w) = workflow {
        // `.forgejo/workflows/ci.yml` and `ci.yml` both mean the file Forgejo reports as `ci.yml`.
        let want = w.rsplit('/').next().unwrap_or(w);
        picked.retain(|r| r.workflow_id == want);
    }
    picked
}

/// `fjo ci <verb> [target]`, the command a hint names.
///
/// `-R` is carried over when the user gave it, so the hint runs as printed from wherever the
/// user is — a hint that only works inside the checkout is not "the exact next command".
pub(crate) fn hint(verb: &str, resolved: &Resolved, globals: &GlobalOpts) -> String {
    let mut cmd = format!("fjo ci {verb}");
    if let Some(sel) = &resolved.selector {
        cmd.push(' ');
        cmd.push_str(sel);
    }
    let is_url = resolved.selector.as_deref().is_some_and(|s| s.contains("://"));
    if globals.repo.is_some() && !is_url {
        cmd.push_str(&format!(" -R {}", resolved.slug));
    }
    cmd
}

/// The stderr note for a commit with nothing selected, and a check for the usual reason.
pub(crate) async fn no_runs(
    rt: &Runtime,
    api: &Api,
    resolved: &Resolved,
    runs: &[ActionRun],
    workflow: Option<&str>,
) {
    support::warn(&no_runs_message(resolved, runs, workflow));
    if runs.is_empty() {
        warn_if_actions_disabled(rt, api, &resolved.slug).await;
    }
}

fn no_runs_message(resolved: &Resolved, runs: &[ActionRun], workflow: Option<&str>) -> String {
    let at = format!("{} ({})", sha7(&resolved.sha), resolved.label);
    match workflow {
        Some(w) if !runs.is_empty() => {
            let mut have: Vec<&str> = runs.iter().map(|r| r.workflow_id.as_str()).collect();
            have.sort_unstable();
            have.dedup();
            format!("no run of {w} for {at}; its runs are of: {}", have.join(", "))
        }
        _ => format!(
            "no Actions runs for {at}. The workflows' `on:` filters may not match, Actions may \
             be disabled, or the push has not been processed yet."
        ),
    }
}

// ----------------------------------------------------------------------------------- status

async fn status(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &StatusArgs) -> Result<()> {
    let resolved = target::resolve_target(rt, globals, api, args.target.as_deref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, args.all, args.workflow.as_deref());
    report(rt, globals, api, &resolved, &runs, &selected, args.workflow.as_deref()).await
}

/// Print the status view (or `--json`) for `selected`, and turn it into the exit code.
///
/// Shared by `status` and `watch`, which ends by printing exactly what `status` would.
pub(crate) async fn report(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    resolved: &Resolved,
    runs: &[ActionRun],
    selected: &[&ActionRun],
    workflow: Option<&str>,
) -> Result<()> {
    let machine = globals.wants_machine_output();
    // The waiting diagnosis costs requests and only the human view prints it.
    let views = view::gather(api, &resolved.slug, selected, !machine).await?;
    if machine {
        emit::list(rt, globals, listing(selected)?, |_| {})?;
    } else {
        let next = view::next_verb(&views).map(|verb| hint(verb, resolved, globals));
        let mut out = support::writer(globals)?;
        out.write_all(view::render(resolved, &views, rt.term(), next.as_deref()).as_bytes())?;
        out.flush()?;
    }
    if selected.is_empty() {
        no_runs(rt, api, resolved, runs, workflow).await;
    }
    view::verdict(resolved, &views, workflow)
}

/// The selected runs as `--json` prints them: the API's own objects, validated against
/// [`RUN_FIELDS`].
fn listing<'a>(selected: &[&ActionRun]) -> Result<Listing<'a>> {
    Ok(Listing {
        fields: RUN_FIELDS,
        value: support::to_value(selected)?,
        count: selected.len(),
        total: None,
        window: support::Window::ALL,
        noun: "runs",
    })
}

// ------------------------------------------------------------------------------------ rerun

async fn rerun(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &RerunArgs) -> Result<()> {
    let resolved = target::resolve_target(rt, globals, api, args.target.as_deref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, false, args.workflow.as_deref());
    if selected.is_empty() {
        no_runs(rt, api, &resolved, &runs, args.workflow.as_deref()).await;
        return Ok(());
    }
    let RerunSummary { runs: reran, refused } =
        rerun_failed(api, &resolved.slug, &selected, support::warn).await;
    if reran > 0 {
        // Printed even when another run was refused: the reruns that did start are worth
        // following, and the error below still decides the exit code.
        let mut out = support::writer(globals)?;
        writeln!(out, "next: {}", hint("watch", &resolved, globals))?;
        out.flush()?;
    }
    if let Some(e) = refused {
        return Err(e);
    }
    if reran == 0 {
        support::warn(&format!(
            "no run failed for {} ({}); there is nothing to rerun",
            sha7(&resolved.sha),
            resolved.label
        ));
    }
    Ok(())
}

/// What [`rerun_failed`] did across the selected runs.
pub(crate) struct RerunSummary {
    /// How many runs had at least one job rerun.
    pub(crate) runs: usize,
    /// The first refusal, when any run could not be rerun (fully). The rest were still tried.
    pub(crate) refused: Option<forgejo_core::error::Error>,
}

/// Rerun the failed jobs of every failed run in `selected`, saying so for each as it goes. A run
/// that passed or is still going is not touched: rerunning a green workflow is not what "rerun
/// CI" means, and Forgejo refuses a job that has not finished.
///
/// A run Forgejo refuses (a disabled or invalid workflow) is reported and the walk carries on,
/// because one dead workflow must not stand between the user and rerunning the others — which is
/// what `fjo ci`'s own failure advice tells them to do.
pub(crate) async fn rerun_failed(
    api: &Api,
    slug: &forgejo_core::types::RepoSlug,
    selected: &[&ActionRun],
    mut say: impl FnMut(&str),
) -> RerunSummary {
    let mut summary = RerunSummary { runs: 0, refused: None };
    for run in selected.iter().filter(|r| target::ci_state(r) == target::CiState::Failed) {
        let (reran, error) = match crate::cmd::run::rerun_failed_jobs(api, slug, run).await {
            Ok(done) => (done.reran, done.error),
            Err(e) => (Vec::new(), Some(e)),
        };
        if !reran.is_empty() {
            say(&format!("reran {} of {} (run {})", reran.join(", "), run.workflow_id, run.id));
            summary.runs += 1;
        }
        if let Some(e) = error {
            // A dry run's withheld request was not refused; the report shows it.
            if !forgejo_core::dry_run::withheld(&e) {
                say(&format!("could not rerun {} (run {}): {e}", run.workflow_id, run.id));
            }
            summary.refused.get_or_insert(e);
        }
    }
    summary
}

#[cfg(test)]
mod tests;
