//! `fjo ci watch` — poll a target's runs until every one has finished, then report.
//!
//! The same two guarantees as `fjo run watch`, asserted by tests rather than assumed:
//!
//! * **It does not spin.** Every iteration that does not return sleeps for `--interval`, whose
//!   parser refuses zero, so the worst case is one listing per second rather than a busy loop.
//! * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
//!   disposition and kills the process at once — including in the middle of a sleep.
//!
//! One thing `run watch` never faces: right after a push, the commit may have **no runs yet**,
//! because Forgejo has not processed the push. "No runs" is then not an answer, so the loop keeps
//! polling for up to `--appear-timeout` before it fails with `CiNoRuns` (exit 8).
//!
//! And one Forgejo-specific edge: a run's status turns `failure` the moment one of its jobs
//! fails, while its other jobs may still be running (measured on 16.0.5). The loop stops on the
//! run's status, so a red commit is reported as soon as it is decided rather than when its last
//! job ends — the answer cannot change, and `fjo ci watch && fjo pr merge` should fail fast.

use std::future::Future;
use std::time::Duration;

use forgejo_client::Api;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_model::ActionRun;

use super::target::{self, Resolved};
use super::view::names;
use super::{FollowUp, Shown, WatchArgs, repo_flag, report, select};
use crate::args::ActionsOutcome;
use crate::cmd::support::poll::{Observation, changes};
use crate::cmd::support::{self, Emit, Interval, Outage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn run(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &WatchArgs,
) -> Result<()> {
    crate::cmd::workflow::note_other_directory(args.workflow.as_deref());
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let poll = Poll {
        workflow: args.workflow.as_deref(),
        interval: args.interval,
        appear_timeout: Duration::from_secs(args.appear_timeout),
    };
    let runs =
        follow(api, &resolved, &poll, tokio::time::sleep, |line| support::note(rt.term(), line))
            .await?;
    let selected = select(&runs, false, poll.workflow);
    let shown =
        Shown { resolved: &resolved, runs: &runs, selected: &selected, workflow: poll.workflow };
    report(emit, globals, api, &shown).await?;
    // An empty list is success for `status`. Here it is CI that never looked at the commit, which
    // `fjo ci watch && fjo pr merge` must not take for one that passed.
    if selected.is_empty() {
        return Err(Error::new(ErrorKind::CiNoRuns {
            repo: repo_flag(&resolved, globals, FollowUp::Ci),
            target: resolved.selector.clone(),
            sha: resolved.sha.clone(),
            workflow: args.workflow.clone(),
        }));
    }
    Ok(())
}

/// How [`follow`] polls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Poll<'a> {
    pub workflow: Option<&'a str>,
    pub interval: Interval,
    pub appear_timeout: Duration,
}

/// Poll until every selected run has finished, or until no run has appeared within
/// `appear_timeout`, and answer the commit's runs as of the last poll.
///
/// `sleep` is a parameter so a test can count the sleeps without taking any; the binary passes
/// `tokio::time::sleep`. The appear timeout is measured in slept intervals for the same reason:
/// the loop's behaviour is then a function of what the server answered, not of the wall clock.
pub(crate) async fn follow<S, F>(
    api: &Api,
    resolved: &Resolved,
    poll: &Poll<'_>,
    mut sleep: S,
    mut say: impl FnMut(&str),
) -> Result<Vec<ActionRun>>
where
    S: FnMut(Duration) -> F,
    F: Future<Output = ()>,
{
    let mut seen: Option<Vec<State>> = None;
    let mut waited = Duration::ZERO;
    let mut announced = false;
    let mut outage: Option<Outage> = None;
    loop {
        let read = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await;
        // Nothing may have been asked before the first poll, so its failure is the answer: the
        // server may never have been there.
        let read = match &mut outage {
            None => Some(read?),
            Some(outage) => outage.record(read)?,
        };
        let ridden_out = outage.get_or_insert_with(|| Outage::every(poll.interval).answered());
        let Some(runs) = read else {
            let asked = ridden_out.asked_to_wait().unwrap_or_default();
            let pause = poll.interval.get().max(asked);
            sleep(pause).await;
            waited += pause;
            continue;
        };
        let selected = select(&runs, false, poll.workflow);
        if selected.is_empty() {
            if waited >= poll.appear_timeout {
                return Ok(runs);
            }
            if !announced {
                // Waiting for a run of a file that is not there would be for nothing.
                if let Some(workflow) = poll.workflow {
                    crate::cmd::workflow::must_exist(api, &resolved.slug, workflow, &resolved.sha)
                        .await?;
                }
                say(&format!(
                    "no runs for {} ({}) yet; waiting up to {}s for them to appear …",
                    resolved.sha.short(),
                    resolved.label,
                    poll.appear_timeout.as_secs()
                ));
                announced = true;
            }
        } else {
            let now = states(&selected);
            if let Some(before) = &seen {
                for line in changes(before, &now) {
                    say(&line);
                }
            }
            seen = Some(now);
            if selected.iter().all(|r| r.run_status().is_finished()) {
                return Ok(runs);
            }
        }
        sleep(poll.interval.get()).await;
        waited += poll.interval.get();
    }
}

/// One selected run as of one poll, keyed by `(workflow, event)`: the key
/// [`super::target::latest_per_workflow`] selects on. Stable across polls, unlike the display
/// name ([`names`]'s), which gains a qualifier the moment a same-named sibling appears.
pub(crate) type State = Observation<(String, String)>;

/// Each selected run's identity, name and outcome word.
pub(crate) fn states(selected: &[&ActionRun]) -> Vec<State> {
    names(selected)
        .into_iter()
        .zip(selected)
        .map(|(name, r)| State {
            key: (r.workflow_id.clone(), r.event.clone()),
            name,
            outcome: r.status.clone(),
        })
        .collect()
}
