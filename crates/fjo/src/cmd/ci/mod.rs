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

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Batch, Error, ErrorKind, Result, StepFailure, TargetsPhase};
use forgejo_core::http::redact;
use forgejo_core::types::{RepoRef, RepoSlug};
use forgejo_model::ActionRun;

use crate::args::{ActionsOutcome, Verdict};
use crate::cmd::run::{RUN_FIELDS, rerun_failed_jobs, warn_if_actions_disabled};
use crate::cmd::run_ref::JobRef;
use crate::cmd::support;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{Emit, FieldTable, Interval, Prepared};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use target::{Resolved, Target, latest_per_workflow, sort_for_display};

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

Exit codes: 0 when every run passed (success or skipped), 1 when a run failed or was
cancelled, 8 while a run has not finished; `fjo run view --exit-status` judges a run by
the same rule. The same under --json.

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
    pub target: Option<Target>,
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
    pub target: Option<Target>,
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
    pub target: Option<Target>,
    /// Seconds between polls
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "5")]
    pub interval: Interval,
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
    pub target: Option<Target>,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE")]
    pub workflow: Option<String>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `fjo ci --json` needs no host, no token and no network.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(args.command.as_ref()))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            None => status(rt, emit, globals, &api, &args.status).await,
            Some(Cmd::Status(a)) => status(rt, emit, globals, &api, a).await,
            Some(Cmd::Logs(a)) => logs::run(rt, emit, globals, &api, a).await,
            Some(Cmd::Watch(a)) => watch::run(rt, emit, globals, &api, a).await,
            Some(Cmd::Rerun(a)) => rerun(rt, emit, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against. Only `status` prints a document;
/// `logs` is a text pump and `watch`/`rerun` end in `status`'s human view or a next step.
fn fields_for(cmd: Option<&Cmd>) -> FieldTable {
    match cmd {
        None | Some(Cmd::Status(_)) => RUN_FIELDS,
        Some(Cmd::Logs(_)) => FieldTable::Prose(crate::cmd::run::LOGS_ARE_TEXT),
        // It ends in `status`'s view, whose document `--jq` can still reach.
        Some(Cmd::Watch(_)) => {
            FieldTable::None("`ci watch` takes no field list (`fjo ci status --json` does)")
        }
        Some(Cmd::Rerun(_)) => {
            FieldTable::Prose("`ci rerun` prints the next command, not a document")
        }
    }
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
        let want = crate::cmd::workflow::workflow_id(w);
        picked.retain(|r| r.workflow_id == want);
    }
    picked
}

/// `fjo ci <verb> [target]`, the command a hint names, always on this instance (`--host`, as
/// saved).
///
/// `-R` is added exactly when [`repo_flag`] says so, and `workflow` is the `-W` the runs were
/// selected with: the same rules the advice of a `CiFailed`/`CiPending` error follows, so the
/// `next:` line and the error under it never name two different commands.
///
/// Built by the same [`ci_command`](forgejo_core::error::render::ci_command) as that advice, so it
/// is as pasteable: no credentials, and shell-quoted.
pub(crate) fn hint(
    verb: &str,
    resolved: &Resolved,
    globals: &GlobalOpts,
    workflow: Option<&str>,
) -> String {
    let repo = repo_flag(resolved, globals, FollowUp::Ci);
    command(verb, resolved, repo.as_ref(), workflow).to_string()
}

/// [`hint`], with the `-R` decision ([`repo_flag`]) already made, kept in parts for an error to
/// carry.
fn command(
    verb: &str,
    resolved: &Resolved,
    repo: Option<&RepoRef>,
    workflow: Option<&str>,
) -> Command {
    forgejo_core::error::render::ci_command(
        verb,
        resolved.selector.as_deref(),
        workflow,
        Some(&resolved.host.to_string()),
        repo.map(|r| &r.slug),
    )
}

/// The command a hint or an error's advice names next, for [`repo_flag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowUp {
    /// `fjo ci <verb> [target]`: a target written as a URL names its repository itself.
    Ci,
    /// `fjo run view <id>`: a run id names no repository.
    Run,
}

/// The repository a follow-up command must name with `-R`, or `None` when it reaches the same
/// one without.
///
/// `-R` is carried over when the user gave it, or `--host`, so the command runs as printed from
/// wherever the user is — one that only works inside the checkout is not "the exact next
/// command", and one that drops `--host` reaches the checkout's host there. With neither, the
/// repository came from the checkout, where a `fjo ci` command will run again; a target written
/// as a URL names its repository, so a `fjo ci` command leaves `-R` off, while a `fjo run`
/// command, whose run id names none, carries the repository the URL named.
///
/// The value always names the instance, as saved ([`Resolved::host`]), and is printed as
/// `--host <saved name> -R owner/name` ([`command`](forgejo_core::error::render::command)): a
/// bare `-R owner/name` reaches whichever host the place it is run from does, which need not be
/// this one, and no guess about where that is is worth a command that reaches another instance.
///
/// The one source of this decision. [`hint`] prints it; the `fjo ci` error variants carry it as
/// their `repo`, which `forgejo-core` renders as `-R` whenever it is set.
pub(crate) fn repo_flag(
    resolved: &Resolved,
    globals: &GlobalOpts,
    follow_up: FollowUp,
) -> Option<RepoRef> {
    let is_url = resolved.selector.as_deref().is_some_and(forgejo_core::types::written_as_url);
    let named = globals.repo.is_some() || globals.host.is_some();
    let carried = match follow_up {
        FollowUp::Ci => named && !is_url,
        FollowUp::Run => named || is_url,
    };
    carried.then(|| RepoRef { host: Some((&resolved.host).into()), slug: resolved.slug.clone() })
}

/// The stderr note for a commit with nothing selected, and a check for the usual reason.
///
/// Refused, with the same note as the hint, when `workflow` names no file there is: no run of a
/// mistyped name is not a commit that passed.
pub(crate) async fn no_runs(
    rt: &Runtime,
    api: &Api,
    resolved: &Resolved,
    runs: &[ActionRun],
    workflow: Option<&str>,
) -> Result<()> {
    let note = no_runs_message(resolved, runs, workflow);
    if let Some(w) = workflow
        && let Err(e) =
            crate::cmd::workflow::must_exist(api, &resolved.slug, w, &resolved.sha).await
    {
        return Err(e.with_hint(note));
    }
    support::warn(&note);
    if runs.is_empty() {
        warn_if_actions_disabled(rt, api, &resolved.slug).await;
    }
    Ok(())
}

fn no_runs_message(resolved: &Resolved, runs: &[ActionRun], workflow: Option<&str>) -> String {
    let at = format!("{} ({})", resolved.sha.short(), resolved.label);
    match workflow {
        Some(w) if !runs.is_empty() => {
            let mut have: Vec<&str> = runs.iter().map(|r| r.workflow_id.as_str()).collect();
            have.sort_unstable();
            have.dedup();
            let w = redact::name(w);
            format!("no run of {w} for {at}; its runs are of: {}", have.join(", "))
        }
        _ => format!(
            "no Actions runs for {at}. The workflows' `on:` filters may not match, Actions may \
             be disabled, or the push has not been processed yet."
        ),
    }
}

// ----------------------------------------------------------------------------------- status

async fn status(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &StatusArgs,
) -> Result<()> {
    crate::cmd::workflow::note_other_directory(args.workflow.as_deref());
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, args.all, args.workflow.as_deref());
    let shown = Shown {
        resolved: &resolved,
        runs: &runs,
        selected: &selected,
        workflow: args.workflow.as_deref(),
    };
    report(rt, emit, globals, api, &shown).await
}

/// The runs a commit has, and which of them a status view shows.
pub(crate) struct Shown<'a> {
    /// The commit the runs belong to.
    pub resolved: &'a Resolved,
    /// Every run of that commit.
    pub runs: &'a [ActionRun],
    /// The ones to show: a subset of `runs`.
    pub selected: &'a [&'a ActionRun],
    /// The `--workflow` filter, when one was given.
    pub workflow: Option<&'a str>,
}

/// Print the status view (or `--json`) for `selected`, and turn it into the exit code.
///
/// Shared by `status` and `watch`, which ends by printing exactly what `status` would.
///
/// `selected` is what to *show*; the verdict and the `next:` line always come from the newest
/// run of each workflow, so `--all` — a display flag — can never change the exit code. A run in
/// `selected` that a newer one superseded is marked as such in the human view and ignored by
/// both. An empty `selected` is success: a listing with nothing in it is not an error, and
/// gating on "CI looked at this commit" is `fjo ci watch`'s job.
pub(crate) async fn report(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    shown: &Shown<'_>,
) -> Result<()> {
    let Shown { resolved, runs, selected, workflow } = *shown;
    let machine = emit.machine();
    // The waiting diagnosis costs requests and only the human view prints it.
    let views = view::gather(api, &resolved.slug, selected, !machine).await?;
    if machine {
        emit.json(selected)?;
    } else {
        let next = view::next_verb(&views).map(|verb| hint(verb, resolved, globals, workflow));
        let drawn = *emit.term();
        emit.text(&view::render(resolved, &views, &drawn, next.as_deref()))?;
    }
    if selected.is_empty() {
        no_runs(rt, api, resolved, runs, workflow).await?;
    }
    view::verdict(resolved, &views, repo_flag(resolved, globals, FollowUp::Ci), workflow)
}

// ------------------------------------------------------------------------------------ rerun

async fn rerun(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RerunArgs,
) -> Result<()> {
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let id = match &args.workflow {
        Some(w) => {
            let id = crate::cmd::workflow::id_to_change(api, &resolved.slug, w, &resolved.sha);
            Some(id.await?)
        }
        None => None,
    };
    let selected = select(&runs, false, id.as_deref());
    if selected.is_empty() {
        no_runs(rt, api, &resolved, &runs, args.workflow.as_deref()).await?;
        return emit.nothing();
    }
    let workflow = args.workflow.as_deref();
    let reruns = rerun_failed(api, &resolved.slug, &selected, support::warn).await;
    let underway = reruns.underway;
    // The reruns that went through are worth watching even when another was refused, or the
    // token or the connection failed on a later one.
    let printed = if reruns.reran > 0 {
        emit.line(&format!("next: {}", hint("watch", &resolved, globals, workflow)))
    } else {
        Ok(())
    };
    // What stopped a rerun comes before a line that could not be printed: that error says the
    // command itself succeeded.
    let repo = repo_flag(&resolved, globals, FollowUp::Ci);
    let reran = reruns.into_result(&resolved, repo.as_ref(), workflow)?;
    printed?;
    if reran == 0 {
        // Nothing printed, but `--output`'s file must still hold this run's empty answer.
        emit.nothing()?;
        if !underway {
            support::warn(&format!(
                "no run failed for {} ({}); there is nothing to rerun",
                resolved.sha.short(),
                resolved.label
            ));
        }
    }
    Ok(())
}

/// What [`rerun_failed`] did: how many runs it reran, and what stopped the others.
#[derive(Debug, Default)]
pub(crate) struct Reruns {
    /// The runs with at least one job rerun.
    pub reran: usize,
    /// Each job rerun, for the error of a rerun that stopped partway.
    done: Steps,
    /// The runs left with some of their failed jobs rerun and others not, or with one that may
    /// have been: a rerun whose answer was lost.
    partly: Vec<i64>,
    /// Whether a run that failed was left as it was.
    untouched: bool,
    /// What stopped the loop, and at which run: a failure no other run would fare better against
    /// ([`stops_the_reruns`]), after the reruns before it.
    stopped: Option<(String, Error)>,
    /// How many failed runs were tried.
    tried: usize,
    /// Each run the server refused to rerun (fully), named, in order. Said nowhere as it
    /// happened: the error [`Reruns::into_result`] answers lists each, as the target executor
    /// lists a failed target.
    refused: Vec<(String, Error)>,
    /// Whether a run that had failed was found rerun by someone else; it was reported.
    underway: bool,
    /// The first rerun a dry run withheld, which is the command's answer when nothing failed.
    withheld: Option<Error>,
}

impl Reruns {
    /// How many runs were rerun; or what stopped the loop; or the dry run's withheld write; or,
    /// once every run was tried, the refusals. What stopped the loop, or the only run tried
    /// refusing, is [`ErrorKind::PartlyDone`] when some job had been rerun before it, and its own
    /// error when none had. So are the refusals when one came partway through a run, which is
    /// retried by `fjo run rerun <id> --failed`. Otherwise they are [`ErrorKind::TargetsFailed`]
    /// (naming each run, under the exit code they share or 1, retried by `fjo ci rerun` for the
    /// same target), as the target executor reports one target or several.
    ///
    /// `repo` is what [`repo_flag`] says, and `workflow` the `-W` the runs were selected with.
    pub(crate) fn into_result(
        self,
        resolved: &Resolved,
        repo: Option<&RepoRef>,
        workflow: Option<&str>,
    ) -> Result<usize> {
        // The runs' labels are not arguments `fjo ci rerun` takes; the command for the same
        // target is the retry, as it reruns whatever is still failed and leaves the rest. A run
        // with a job waiting again has not failed any more, so what is left of one needs its own.
        let whole = command("rerun", resolved, repo, workflow);
        let host = resolved.host.to_string();
        let rest = self.partly.iter().map(|run| {
            let run = run.to_string();
            forgejo_core::error::render::command_with(
                "run rerun",
                &[&run],
                Some(&host),
                Some(&resolved.slug),
            )
            .flag("--failed")
        });
        let retry: Vec<_> = rest.chain(self.untouched.then(|| whole.clone())).collect();
        // For an error that is the command's own: the run it stopped in may have changed.
        let hint = retry.first().filter(|_| !self.partly.is_empty()).map(|first| {
            format!("one of its jobs may be rerun; `{first}` reruns those that are still failed")
        });
        let alone = |mut failed: Vec<(String, Error)>| {
            let e = failed.swap_remove(0).1;
            match hint {
                Some(hint) => e.with_hint(hint),
                None => e,
            }
        };
        let retry = retry.into_iter().map(Into::into);
        let mut refused = self.refused;
        if let Some((run, e)) = self.stopped {
            let not_tried = e.ctx.batch.as_ref().map(|b| b.not_tried.clone()).unwrap_or_default();
            // First, since its exit code is the command's.
            let failed = std::iter::once((run, e)).chain(refused);
            let failed = failed.map(|(run, e)| (format!("rerun {run}"), e)).collect();
            return Err(match self.done.several(failed, retry) {
                Ok(e) => e.ending(Batch { failed: Vec::new(), not_tried }),
                Err(failed) => alone(failed),
            });
        }
        if refused.is_empty() {
            return self.withheld.map_or(Ok(self.reran), Err);
        }
        if self.tried == 1
            && let Some((run, only)) = refused.pop()
        {
            return Err(self.done.failed(format!("rerun the rest of {run}"), only, retry));
        }
        if !self.partly.is_empty() {
            let failed = refused.into_iter().map(|(run, e)| (format!("rerun {run}"), e)).collect();
            return Err(match self.done.several(failed, retry) {
                Ok(e) => e,
                Err(mut alone) => alone.swap_remove(0).1,
            });
        }
        Err(Error::new(ErrorKind::TargetsFailed {
            phase: TargetsPhase::Act,
            failed: refused.into_iter().map(|(run, e)| (run, StepFailure::from(&e))).collect(),
            total: self.tried,
            retry: Some(whole),
        }))
    }
}

/// Whether a failed rerun stops the reruns after it: what stops any batch
/// ([`Error::stops_a_batch`]), and also a 403 and every 5xx.
///
/// Stricter than the target executor's rule on purpose. There a 403 or a 500 can be about the
/// one object a target named, so the next target is tried. Here every request is the same
/// rerun route on the same repository: the permission to rerun is the repository's, not one
/// run's, so a 403 for one run is a 403 for all of them, and a server failing to rerun one run
/// is failing on the route every other run would take.
fn stops_the_reruns(e: &Error) -> bool {
    e.stops_a_batch()
        || e.may_have_arrived()
        || matches!(
            e.kind(),
            ErrorKind::Forbidden { .. }
                | ErrorKind::ServerError { .. }
                | ErrorKind::UnexpectedStatus { status: 403 | 500..=599, .. }
        )
}

/// Rerun the failed jobs of every failed run in `selected`, saying so for each as it goes.
///
/// Only a [`Verdict::Failed`] run is rerun. A run that passed or is still going is not touched:
/// rerunning a green workflow is not what "rerun CI" means, and Forgejo refuses a job that has not
/// finished. A failure that every run would meet alike ([`stops_the_reruns`]: a token refused or
/// short of a scope, a 403, the connection gone, the server failing, the rate limit) stops the
/// loop and is [`Reruns::into_result`]'s answer, with the reruns before it still counted, and the
/// refusals before it and the runs not tried said through `say` as the target executor says them.
/// Any other refusal (a disabled or invalid workflow) is about that run, so the next one is tried:
/// one dead workflow must not stand between the user and rerunning the others. A refusal is not
/// said as it happens: [`Reruns::into_result`]'s error lists it, once.
///
/// A run with nothing to rerun is read again: still failed, it is a refusal that names the command
/// for the whole run (it failed before its jobs did, or each was rerun and failed meanwhile), and
/// otherwise it is being rerun already, which is only said.
pub(crate) async fn rerun_failed(
    api: &Api,
    slug: &RepoSlug,
    selected: &[&ActionRun],
    mut say: impl FnMut(&str),
) -> Reruns {
    let mut reruns = Reruns::default();
    let failing: Vec<&ActionRun> =
        selected.iter().copied().filter(|r| r.verdict() == Verdict::Failed).collect();
    let label = |run: &ActionRun| format!("{} (run {})", run.workflow_id, run.id);
    for (i, run) in failing.iter().enumerate() {
        reruns.tried += 1;
        let (reran, mut error) = match rerun_failed_jobs(api, slug, run).await {
            Ok(done) => (done.reran, done.error),
            Err(e) => (Vec::new(), Some(e)),
        };
        if reran.is_empty() && error.is_none() {
            match api.run().view(&slug.owner, &slug.name, run.id.get()).await {
                Ok(now) if now.verdict() == Verdict::Failed => error = Some(stuck(slug, now)),
                Ok(now) => {
                    say(&format!("{} was rerun already; it is {} now", label(run), now.status));
                    reruns.underway = true;
                }
                Err(e) => error = Some(e),
            }
        }
        if !reran.is_empty() {
            say(&format!("reran {} of {}", reran.join(", "), label(run)));
            reruns.reran += 1;
        }
        if let Some(e) = error.as_ref().filter(|e| !forgejo_core::dry_run::withheld(e)) {
            if reran.is_empty() && !e.may_have_arrived() {
                reruns.untouched = true;
            } else {
                reruns.partly.push(run.id.get());
            }
        }
        for job in reran {
            reruns.done.done(format!("job {job} of run {} was rerun", run.id));
        }
        match error {
            None => {}
            // A dry run's withheld request was not refused; the report shows it.
            Some(e) if forgejo_core::dry_run::withheld(&e) => {
                reruns.withheld.get_or_insert(e);
            }
            Some(e) if stops_the_reruns(&e) => {
                // After a rerun that worked, the error lists what was refused before this.
                let before = reruns.refused.iter().filter(|_| reruns.reran == 0);
                let before = before.map(|(l, e)| (l.clone(), StepFailure::from(e))).collect();
                let rest: Vec<String> = failing[i + 1..].iter().map(|r| label(r)).collect();
                reruns.untouched |= !rest.is_empty();
                let e = support::targets::stopped(&mut say, before, &rest, label(run), e);
                reruns.stopped = Some((label(run), e));
                break;
            }
            Some(e) => reruns.refused.push((label(run), e)),
        }
    }
    reruns
}

/// The refusal for a failed `run` with no failed job left in it to rerun.
fn stuck(slug: &RepoSlug, run: ActionRun) -> Error {
    let host = crate::session::instance();
    let host = host.as_ref().map(|h| h.as_str());
    let words = format!("run rerun {}", run.id);
    let whole = forgejo_core::error::render::command(&words, host, Some(slug));
    Error::new(ErrorKind::RunFailed {
        repo: Some(RepoRef { host: None, slug: slug.clone() }),
        run: run.id.to_string(),
        conclusion: run.status,
        failed_jobs: Vec::new(),
        url: Some(run.html_url).filter(|url| !url.is_empty()),
    })
    .with_hint(format!("no failed job is left in it to rerun; `{whole}` reruns every job"))
}

#[cfg(test)]
mod tests;
