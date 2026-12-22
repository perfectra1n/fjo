//! `run watch`: poll a run until it finishes.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::CommitSha;
use forgejo_model::ActionRun;

use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, resolve_run};
use super::runners::diagnose_waiting;
use super::view::exit_status;
use super::wait::Wait;
use super::{WatchArgs, commit};
use crate::args::ActionsOutcome;
use crate::cmd::support::{self, Tick};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

/// The `--interval` of a watch that was given none.
pub(super) const INTERVAL: &str = "3s";

/// Poll a run until it finishes.
///
/// Two properties are asserted by tests rather than assumed:
///
/// * **It does not spin.** Every iteration that does not return sleeps for `--interval`, whose
///   parser refuses less than a second, so the worst case is one request per second rather than a
///   busy loop hammering the instance.
/// * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
///   disposition and kills the process immediately — including in the middle of a sleep.
///
/// `--expect-head` refuses a run of another commit before any wait, and `--timeout` ends the wait
/// with [`ErrorKind::StillPending`] and the command that resumes it.
pub(super) async fn watch(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &WatchArgs,
) -> Result<()> {
    let (here, given) =
        &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Unfinished).await?;
    let expected = match &args.expect_head {
        Some(rev) => Some(commit::named(rt.git(), api, here, rev).await?),
        None => None,
    };
    let mut wait = Wait::start(api, here, args.interval, args.timeout)?;
    // The first poll is the resolution itself; every later one is by the resolved id.
    let run = resolve_run(api, here, given, Fallback::ToNumber).await?;
    if let Some(expected) = &expected {
        expect_head(here, &run, expected)?;
    }
    match poll(rt.term(), &mut wait, run).await? {
        Watched::Finished(run) => exit_status(args.exit_status, here, &run, &[]),
        Watched::TimedOut { run, failed } => {
            Err(still_pending(&wait, &run, failed, args.exit_status, expected.as_ref()))
        }
    }
}

/// Time is up for the watch of `run`: [`Wait::still_pending`] with `run watch` again, naming the
/// run by id and the expected commit as the id it was, since `HEAD` may name another by the time
/// the hint is pasted.
pub(super) fn still_pending(
    wait: &Wait<'_>,
    run: &ActionRun,
    failed: Option<Error>,
    exit_status: bool,
    expected: Option<&CommitSha>,
) -> Error {
    let mut resume: Command = wait.here.command_with("run watch", &[&run.id.to_string()]);
    if exit_status {
        resume = resume.flag("--exit-status");
    }
    if let Some(sha) = expected {
        resume = resume.flag_value("--expect-head", sha.as_str());
    }
    let resume = wait.again(resume, INTERVAL);
    wait.still_pending(format!("run {} ({})", run.id, run.status), failed, resume)
}

/// How a watch ended, with the run as last seen.
#[derive(Debug)]
pub(super) enum Watched {
    Finished(ActionRun),
    TimedOut {
        run: ActionRun,
        /// The latest failure, when the wait ended inside an outage.
        failed: Option<Error>,
    },
}

/// Refuse a run that is not of `expected`: watching it would report on another commit's CI.
fn expect_head(here: &RepoContext, run: &ActionRun, expected: &CommitSha) -> Result<()> {
    if run.commit_sha.parse::<CommitSha>().is_ok_and(|sha| sha == *expected) {
        return Ok(());
    }
    Err(Error::new(ErrorKind::RunHeadMismatch {
        repo: Some(here.repo_ref()),
        run: run.id.to_string(),
        // As the server said it, and never the expected one: a run with no commit is no match.
        run_sha: match run.commit_sha.as_str() {
            "" => "unknown".to_owned(),
            sha => sha.to_owned(),
        },
        expected: expected.clone(),
    }))
}

/// Poll `run` until it finishes or the deadline comes, saying on stderr where it is.
pub(super) async fn poll(term: &Term, wait: &mut Wait<'_>, run: ActionRun) -> Result<Watched> {
    let (api, here) = (wait.api, wait.here);
    let slug = &here.slug;
    let id = run.id.get();
    let mut run = run;
    // The run was read to get here, so the instance and the run are known to answer.
    let (mut outage, mut jobs_outage) = (wait.outage().answered(), wait.outage().answered());
    let mut explained = false;
    loop {
        if run.run_status().is_finished() {
            support::note(
                term,
                &format!("run {} ({}) finished: {}", run.id, run.workflow_id, run.status),
            );
            // The jobs are not fetched here: a finished watch should cost one request.
            return Ok(Watched::Finished(run));
        }

        // Explained once, not every poll: a run waiting on a label nobody offers will still be
        // waiting on the next poll. The explanation is a courtesy, so a job listing that keeps
        // failing gives it up and never ends a watch whose run reads fine.
        if !explained && run.run_status().is_queued() {
            match jobs_outage.record(api.run().jobs(&slug.owner, &slug.name, id).await) {
                Ok(Some(jobs)) => {
                    for line in diagnose_waiting(api, slug, &jobs).await {
                        support::note(term, &line);
                    }
                    explained = true;
                }
                Ok(None) => {}
                Err(e) => {
                    support::warn(&format!("could not find out why the run waits ({e})"));
                    explained = true;
                }
            }
        }
        support::note(term, &format!("run {} is {} …", run.id, run.status));
        if wait.next(&[&outage, &jobs_outage]).await == Tick::TimedOut {
            return Ok(Watched::TimedOut { run, failed: outage.take_failure() });
        }
        if let Some(now) = outage.record(api.run().view(&slug.owner, &slug.name, id).await)? {
            run = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self as t, method};

    const SHA: &str = "f36d1a7c2b9e4d8a1f0e3c5b7a9d2e4f6a8c0b1d";
    const RUN: &str = "/api/v1/repos/o/r/actions/runs/7";

    fn reads(status: &str) -> Canned {
        Canned::json(200, format!(r#"{{"id":7,"status":"{status}","commit_sha":"{SHA}"}}"#))
    }

    fn run(status: &str) -> ActionRun {
        ActionRun {
            id: 7.into(),
            status: status.into(),
            commit_sha: SHA.into(),
            ..Default::default()
        }
    }

    /// Poll run 7 from `running` over these answers, every second for `timeout`.
    async fn polled(answers: Vec<Canned>, timeout: &str) -> (Result<Watched>, usize, Duration) {
        let fake = Arc::new(t::transport().on_sequence(method("GET"), RUN, answers));
        let (api, here) = (t::api(Arc::clone(&fake)), t::here("o", "r"));
        let timeout = Some(timeout.parse().unwrap());
        let started = tokio::time::Instant::now();
        let mut wait = Wait::start(&api, &here, "1".parse().unwrap(), timeout).unwrap();
        let watched = poll(&Term::piped(), &mut wait, run("running")).await;
        (watched, fake.call_count(), started.elapsed())
    }

    /// Bug this prevents: `--timeout` a promise the loop did not keep, or a wait cut short by it
    /// read as a run that finished.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_ends_the_watch_with_the_run_still_pending() {
        let (watched, polls, waited) = polled(vec![reads("running")], "3s").await;
        assert!(matches!(watched.unwrap(), Watched::TimedOut { failed: None, .. }));
        assert_eq!(
            (polls, waited),
            (2, Duration::from_secs(3)),
            "the deadline cut the third short"
        );
    }

    /// Bug this prevents: a server restart ending an hour's watch, and a watch that ran out while
    /// the server was down reported as though it had been answering.
    #[tokio::test(start_paused = true)]
    async fn an_outage_is_ridden_out_and_said_when_time_runs_out_in_it() {
        let down = || Canned::json(502, r#"{"message":"bad gateway"}"#);
        let answers = vec![reads("running"), down(), down(), reads("success")];
        let (watched, ..) = polled(answers, "0").await;
        assert!(matches!(watched.unwrap(), Watched::Finished(r) if r.status == "success"));

        // The run was read before the first poll, so a proxy's page there is an outage as well.
        let page = Canned::html(404, "<html>starting</html>");
        let (watched, ..) = polled(vec![page, reads("success")], "0").await;
        assert!(matches!(watched.unwrap(), Watched::Finished(r) if r.status == "success"));

        let (watched, ..) = polled(vec![reads("running"), down()], "5s").await;
        let Watched::TimedOut { failed: Some(e), .. } = watched.unwrap() else {
            panic!("the outage went unsaid")
        };
        assert_eq!(e.ctx.status, Some(502), "{e}");
    }

    /// Bug this prevents: `--expect-head HEAD` repeated as typed, so the hint, pasted after another
    /// commit, guarded another commit than the watch did.
    #[test]
    fn the_resume_command_waits_as_the_watch_did() {
        let (api, here) = (t::api(Arc::new(FakeTransport::new())), t::here("o", "r"));
        let wait = |every: &str, timeout: &str| {
            Wait::start(&api, &here, every.parse().unwrap(), Some(timeout.parse().unwrap()))
                .unwrap()
        };
        let resume = |e: Error| {
            assert_eq!(e.exit_code(), 8, "{e}");
            let ErrorKind::StillPending { resume, .. } = e.kind() else { panic!("{e:?}") };
            resume.to_string()
        };
        let sha: CommitSha = SHA.parse().unwrap();
        let on = format!("fjo run watch 7 --host {} -R o/r", here.host);
        let e = still_pending(&wait("5", "10m"), &run("running"), None, true, Some(&sha));
        assert_eq!(
            resume(e),
            format!("{on} --exit-status --expect-head {SHA} -i 5s --timeout 10m")
        );
        let e = still_pending(&wait("3", "60"), &run("running"), None, false, None);
        assert_eq!(resume(e), format!("{on} --timeout 1m"));
    }

    /// Bug this prevents: a passed run of last week's commit read as this one's success.
    #[test]
    fn the_command_refuses_a_run_of_another_commit() {
        let watched = |sha: &str| {
            let fake = t::transport().on_sequence(method("GET"), RUN, vec![reads("success")]);
            let argv = ["run", "watch", "7", "--exit-status", "--expect-head", sha];
            t::run_captured(&argv, Arc::new(fake), t::checkout).0
        };
        watched(SHA).unwrap();
        let e = watched(&"0".repeat(40)).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RunHeadMismatch { .. }), "{e:?}");
    }

    /// A run of another commit is refused before any wait, and so is one with no commit.
    #[test]
    fn a_run_of_another_commit_is_refused() {
        let here = t::here("o", "r");
        let sha: CommitSha = SHA.parse().unwrap();
        expect_head(&here, &run("running"), &sha).unwrap();
        for (is, said) in [("0".repeat(40), "0".repeat(40)), (String::new(), "unknown".into())] {
            let other = ActionRun { commit_sha: is, ..run("running") };
            let e = expect_head(&here, &other, &sha).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let ErrorKind::RunHeadMismatch { run_sha, .. } = e.kind() else { panic!("{e:?}") };
            assert_eq!(*run_sha, said);
        }
    }
}
