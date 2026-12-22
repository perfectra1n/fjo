//! `run cancel`.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_model::ActionRun;

use super::OneArgs;
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, RunRef, resolve_run};
use crate::args::ActionsOutcome;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn cancel(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let (here, given) =
        &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Unfinished).await?;
    let slug = &here.slug;
    let run = cancel_run(api, here, given).await?;
    // The answer is empty, so how the run stands is read again: a job that ended just before the
    // request keeps its own result, and so may the run.
    let now = api.run().view(&slug.owner, &slug.name, run.id.get()).await;
    if emit.machine() {
        let mut steps = Steps::default();
        steps.done(format!("run {} was cancelled", run.id));
        let id = run.id.to_string();
        let now = now.map_err(|e| {
            let view = here.command_with("run view", &[&id]);
            steps.failed("read the run back", e, [view.into()])
        })?;
        return emit.json(&now);
    }
    let ended = match now {
        Ok(now) if now.run_status().is_finished() => format!("; it ended {}", now.status),
        Ok(now) => format!("; it is {}", now.status),
        Err(_) => String::new(),
    };
    let n = run.index_in_repo;
    support::note(rt.term(), &format!("cancelled run {} (#{n}) of {slug}{ended}", run.id));
    Ok(())
}

/// Resolve the run and cancel what of it has not ended.
///
/// [`Fallback::Never`], as for `rerun`: a bare id that is not a run must not cancel the run
/// *numbered* that. Forgejo answers success for a run that had ended, and changes nothing, so
/// that is refused here before anything is sent. A run can read `failure` while jobs of it still
/// run (Forgejo 16 reports it with the first job that fails), so its jobs are asked too.
pub(super) async fn cancel_run(api: &Api, here: &RepoContext, r: &RunRef) -> Result<ActionRun> {
    let slug = &here.slug;
    let run = resolve_run(api, here, r, Fallback::Never).await?;
    if run.run_status().is_finished() {
        let jobs = api.run().jobs(&slug.owner, &slug.name, run.id.get()).await?;
        if jobs.iter().all(|j| j.run_status().is_finished()) {
            return Err(support::usage(format!(
                "run {} has already ended ({}), so there is nothing to cancel",
                run.id, run.status
            )));
        }
    }
    api.run().cancel(&slug.owner, &slug.name, run.id.get()).await?;
    Ok(run)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self as t, method, on};

    const RUN: &str = "/api/v1/repos/o/r/actions/runs/7";
    const CANCEL: &str = "/api/v1/repos/o/r/actions/runs/7/cancel";

    fn reads(status: &str) -> Canned {
        Canned::json(200, format!(r#"{{"id":7,"index_in_repo":3,"status":"{status}"}}"#))
    }

    /// Run 7, reading as each of `answers` in turn, with one job of this status.
    fn run_7(answers: Vec<Canned>, job: &str) -> Arc<FakeTransport> {
        let fake = t::transport().on_sequence(method("GET"), RUN, answers);
        let jobs = format!(r#"[{{"id":1,"name":"build","status":"{job}"}}]"#);
        let fake = on(fake, "GET", &format!("{RUN}/jobs"), Canned::json(200, jobs));
        Arc::new(on(fake, "POST", CANCEL, Canned::json(204, "")))
    }

    fn cancelled(fake: &Arc<FakeTransport>, more: &[&str]) -> (Result<()>, String) {
        let argv = [&["run", "cancel", "7"][..], more].concat();
        t::run_captured(&argv, Arc::clone(fake), t::checkout)
    }

    /// Forgejo answers the request with nothing, so `--json` is the run as it reads afterwards.
    #[test]
    fn json_is_the_run_as_it_is_after_the_cancel() {
        let fake = run_7(vec![reads("running"), reads("cancelled")], "running");
        let (result, out) = cancelled(&fake, &["--jq", ".status"]);
        result.unwrap();
        assert_eq!(out, "cancelled\n");
        assert_eq!(
            t::requests(&fake),
            [format!("GET {RUN}"), format!("POST {CANCEL}"), format!("GET {RUN}")]
        );
    }

    /// Bug this prevents: `cancelled run 7` for a run that had passed an hour before, which
    /// Forgejo answers with the same success.
    #[test]
    fn a_run_that_has_ended_is_refused_before_anything_is_sent() {
        let fake = run_7(vec![reads("success")], "success");
        let e = cancelled(&fake, &[]).0.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("run 7 has already ended (success)"), "{e}");
        assert!(t::calls(&fake, "POST", CANCEL).is_empty());
        // One that reads `failure` while a job still runs has something to cancel.
        let fake = run_7(vec![reads("failure"), reads("failure")], "running");
        cancelled(&fake, &[]).0.unwrap();
        assert_eq!(t::calls(&fake, "POST", CANCEL).len(), 1);
    }

    /// Bug this prevents: a run that was cancelled and could not be read back reported as though
    /// the cancel had failed.
    #[test]
    fn a_run_cancelled_and_not_read_back_says_it_was_cancelled() {
        let gone = Canned::json(500, r#"{"message":"boom"}"#);
        let fake = run_7(vec![reads("running"), gone], "running");
        let e = cancelled(&fake, &["--jq", ".id"]).0.unwrap_err();
        assert!(e.to_string().contains("run 7 was cancelled"), "{e}");
        cancelled(&run_7(vec![reads("running"), Canned::json(500, "{}")], "running"), &[])
            .0
            .unwrap();
    }
}
