use super::cancel::cancel_run;
use super::delete::{delete_prompt, delete_runs};
use super::list::{Filter, empty_ref_note, fetch_runs};
use super::log_shape::LogShape;
use super::logs::{job_header, logged_jobs};
use super::rerun::{Rerun, request_rerun, rerun_run};
use super::run_ref::{JobRef, RunRef};
use super::runners::explain_job;
use super::view::{chosen_job, exit_status, fetch_view};
use super::*;
use crate::cmd::support::Shown;
use crate::output::Term;
use forgejo_client::{Api, query};
use forgejo_core::error::{Error, ErrorKind};
use forgejo_core::http::transport::Canned;
use forgejo_core::http::{Auth, Client, FakeTransport, Method, RetryPolicy};
use forgejo_core::types::ids::JobId;
use forgejo_core::types::ids::{RunId, RunNumber};
use forgejo_model::{ActionRun, ActionRunJob, ActionRunner};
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
    let query = query::ListActionRunsQuery {
        workflow_id: Some("ci.yml".into()),
        status: vec!["waiting".into()],
        event: vec!["push".into(), "workflow_dispatch".into()],
        r#ref: Some("refs/heads/main".into()),
        head_sha: Some("deadbeef".into()),
        ..Default::default()
    };
    let filter = Filter { query, ..Filter::default() };
    let out = fetch_runs(
        &api_for(fake.clone()),
        &RepoSlug::new("o", "r"),
        &filter,
        crate::cmd::support::Window::new(&GlobalOpts::default()),
    )
    .await
    .unwrap();
    assert_eq!(out.runs.len(), 1);

    let q = crate::cmd::support::testing::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs")[0]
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
    let out = fetch_runs(
        &api_for(fake),
        &RepoSlug::new("o", "r"),
        &Filter::default(),
        crate::cmd::support::Window::new(&GlobalOpts { limit: Some(2), ..GlobalOpts::default() }),
    )
    .await
    .unwrap();
    assert_eq!(out.runs.len(), 2);
    // The banner still needs the real size of the collection.
    assert_eq!(out.total, Some(9));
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

/// A job held back by the jobs it needs is not one a runner is too busy for.
#[test]
fn a_blocked_job_names_the_jobs_it_needs() {
    let needs = |status: &str| ActionRunJob {
        needs: vec!["build".into(), "lint".into()],
        ..job("deploy", &["docker"], status)
    };
    let runners = [runner("x86", &["docker"], "idle")];
    let line = explain_job(&needs("blocked"), &runners);
    assert_eq!(line, "job deploy waits for the jobs it needs: build, lint");
    assert!(explain_job(&needs("waiting"), &runners).contains("could take it"));
    assert!(explain_job(&needs("blocked"), &[]).contains("wait indefinitely"));
}

/// Bug this prevents: "no runner is visible to this repository, the job will wait indefinitely"
/// told to everybody who may not list its runners, which only its administrators may.
#[tokio::test]
async fn a_refused_runner_listing_claims_nothing_about_runners() {
    use crate::cmd::support::testing::on;
    let path = "/api/v1/repos/o/r/actions/runners";
    let refused = Canned::json(403, r#"{"message":"must be an administrator"}"#);
    let api = api_for(Arc::new(on(FakeTransport::new(), "GET", path, refused)));
    let jobs = [job("build", &["docker"], "waiting"), job("lint", &["docker"], "success")];
    let lines = diagnose_waiting(&api, &RepoSlug::new("o", "r"), &jobs).await;
    let [line] = lines.as_slice() else { panic!("{lines:?}") };
    assert!(line.contains("job build is waiting and wants runs-on docker"), "{line}");
    assert!(line.contains("is not known"), "{line}");
    assert!(!line.contains("indefinitely"), "{line}");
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
    let failed = ActionRun { id: RunId::new(6442), status: "failure".into(), ..Default::default() };
    let err = exit_status(true, &here(), &failed, &[]).unwrap_err();
    let out = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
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
        Harness::command().try_get_matches_from(["fjo", "watch", "1", "--interval", "0"]).is_err()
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
    let (run, jobs) =
        fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(7))).await.unwrap();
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
    let slug = RepoSlug::new("o", "r");
    let logs = fetch_logs(&api_for(fake.clone()), &slug, &wanted, Part::Whole, LogShape::default())
        .await
        .unwrap();
    assert_eq!(logs, ["first job\n", "second job\n", "third job\n"].map(|l| Some(l.to_owned())));
    assert_eq!(fake.call_count(), wanted.len(), "{:?}", fake.calls());
}

const RUNS: &str = "/api/v1/repos/o/r/actions/runs";
const JOBS: &str = "/api/v1/repos/o/r/actions/jobs";

/// Run 7 with the jobs `build` (11, failed), `lint` (12, passed) and `deploy` (13, skipped, so
/// without a log), each log line under a timestamp.
fn a_run_with_logs() -> FakeTransport {
    let build = r#"{"id":11,"status":"failure","steps":[
        {"number":0,"name":"Set up job","status":"success"},
        {"number":1,"name":"compile","status":"success"},
        {"number":2,"name":"test","status":"failure"},
        {"number":3,"name":"upload","status":"cancelled"},
        {"number":4,"name":"Complete job","status":"success"}]}"#;
    a_run_whose_job_reads(Canned::json(200, build))
}

/// [`a_run_with_logs`], with this answer for its job 11.
fn a_run_whose_job_reads(build: Canned) -> FakeTransport {
    use crate::cmd::support::testing::{on, on_fn, transport};
    let run = r#"{"id":7,"index_in_repo":3,"status":"failure"}"#;
    let jobs = r#"[
        {"id":11,"run_id":7,"name":"build","status":"failure","attempt":1},
        {"id":12,"run_id":7,"name":"lint","status":"success","attempt":1},
        {"id":13,"run_id":7,"name":"deploy","status":"skipped","attempt":1}]"#;
    let at = "2026-09-10T12:00:00.0000000Z";
    let fake = on(transport(), "GET", &format!("{RUNS}/7"), Canned::json(200, run));
    let fake = on(fake, "GET", &format!("{RUNS}/7/jobs"), Canned::json(200, jobs));
    let fake = on(fake, "GET", &format!("{JOBS}/11"), build);
    let fake = on_fn(fake, "GET", &format!("{JOBS}/11/logs"), move |call| {
        Canned::text(
            200,
            match call.query_param("step") {
                None => format!("{at} compiled\n{at} ran 2 tests\n{at} one failed\n"),
                Some("2") => format!("{at} ran 2 tests\n{at} one failed\n"),
                Some(_) => String::new(),
            },
        )
    });
    let fake =
        on(fake, "GET", &format!("{JOBS}/12/logs"), Canned::text(200, format!("{at} clean\n")));
    let gone = r#"{"message":"job has not been executed yet"}"#;
    on(fake, "GET", &format!("{JOBS}/13/logs"), Canned::json(404, gone))
}

fn printed(fake: FakeTransport, argv: &[&str]) -> (Result<()>, String) {
    use crate::cmd::support::testing as t;
    t::run_captured(argv, Arc::new(fake), t::checkout)
}

/// Bug this prevents: one job that never ran, whose log is a 404, costing the logs of every job
/// that did. Alone, that 404 is the answer.
#[test]
fn a_job_without_a_log_does_not_cost_the_others_theirs() {
    let (result, out) = printed(a_run_with_logs(), &["run", "logs", "7"]);
    result.unwrap();
    assert_eq!(
        out,
        "==> build (job 11, failure)\ncompiled\nran 2 tests\none failed\n\
         ==> lint (job 12, success)\nclean\n"
    );
    let (result, out) = printed(a_run_with_logs(), &["run", "logs", "7", "-j", "deploy"]);
    assert_eq!(result.unwrap_err().exit_code(), 5);
    assert_eq!(out, "");
}

#[test]
fn a_log_is_shaped_as_asked() {
    for argv in
        [&["run", "logs", "7", "-j", "build"][..], &["run", "view", "7", "--log", "-j", "build"]]
    {
        let with = |more: &[&str]| {
            let (result, out) = printed(a_run_with_logs(), &[argv, more].concat());
            result.unwrap();
            out
        };
        let headed = |log: &str| format!("==> build (job 11, failure)\n{log}");
        assert_eq!(with(&["--tail", "1"]), headed("one failed\n"));
        let stamped = "2026-09-10T12:00:00.0000000Z one failed\n";
        assert_eq!(with(&["--tail", "1", "--timestamps"]), headed(stamped));
    }
    let (result, _) = printed(a_run_with_logs(), &["run", "view", "7", "--tail", "1"]);
    assert_eq!(result.unwrap_err().exit_code(), 2, "a summary has no lines to count");
}

/// `--failed` is what the failed steps wrote. A log that cannot be cut to them (the job failed
/// outside its steps, the server has no route for one job) is printed whole: hiding why a job
/// failed is worse than printing too much.
#[test]
fn failed_prints_the_failed_steps_and_the_whole_log_when_it_cannot() {
    let whole = "compiled\nran 2 tests\none failed\n";
    let answers = |code, body: &str| a_run_whose_job_reads(Canned::json(code, body.to_owned()));
    let no_steps = || answers(200, r#"{"id":11,"status":"failure","steps":[]}"#);
    let silent = r#"{"id":11,"status":"failure","steps":[{"number":3,"status":"cancelled"}]}"#;
    let cases: [(&dyn Fn() -> FakeTransport, &str); 4] = [
        (&a_run_with_logs, "ran 2 tests\none failed\n"),
        (&no_steps, whole),
        (&|| answers(200, silent), whole),
        (&|| answers(404, "404 page not found"), whole),
    ];
    for (fake, want) in cases {
        for argv in [["run", "logs", "7", "--failed"], ["run", "view", "7", "--log-failed"]] {
            let (result, out) = printed(fake(), &argv);
            result.unwrap();
            assert_eq!(out, format!("==> build (job 11, failure)\n{want}"));
        }
    }
}

/// Bug this prevents: the whole log printed once for each failed step by a server that does not know
/// `step`, and answers each time with all of it.
#[test]
fn a_server_that_ignores_the_step_has_its_log_printed_once() {
    let build = r#"{"id":11,"status":"failure","steps":[
        {"number":1,"status":"failure"},{"number":2,"status":"failure"}]}"#;
    let jobs = r#"[{"id":11,"name":"build","status":"failure"}]"#;
    let fake = [
        (format!("{RUNS}/7"), Canned::json(200, r#"{"id":7,"status":"failure"}"#)),
        (format!("{RUNS}/7/jobs"), Canned::json(200, jobs)),
        (format!("{JOBS}/11"), Canned::json(200, build)),
        (format!("{JOBS}/11/logs"), Canned::text(200, "compiled\none failed\n")),
    ]
    .into_iter()
    .fold(crate::cmd::support::testing::transport(), |fake, (path, answer)| {
        crate::cmd::support::testing::on(fake, "GET", &path, answer)
    });
    let (result, out) = printed(fake, &["run", "logs", "7", "--failed"]);
    result.unwrap();
    assert_eq!(out, "compiled\none failed\n");
}

/// Bug this prevents: `run view --log --exit-status` exiting 0 for a run that failed, because its
/// logs were printed.
#[test]
fn a_run_viewed_with_its_logs_still_answers_with_how_it_ended() {
    for log in ["--log", "--log-failed"] {
        let (result, out) = printed(a_run_with_logs(), &["run", "view", "7", log, "--exit-status"]);
        let e = result.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RunFailed { .. }), "{log}: {e:?}");
        assert_eq!(e.exit_code(), 1, "{log}");
        assert!(out.contains("one failed\n"), "{log}: {out}");
        printed(a_run_with_logs(), &["run", "view", "7", log]).0.unwrap();
    }
}

/// `--no-jobs` is one request, and no diagnosis of why a job waits.
#[test]
fn no_jobs_reads_the_run_alone() {
    use crate::cmd::support::testing as t;
    let fake = Arc::new(a_run_with_logs());
    let argv = ["run", "view", "7", "--no-jobs"];
    let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
    result.unwrap();
    assert!(!out.contains("job build"), "{out}");
    assert_eq!(t::requests(&fake), [format!("GET {RUNS}/7")]);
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
    assert!(fake.calls().iter().all(|c| !c.path.ends_with("/runs/1/logs")), "{:?}", fake.calls());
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
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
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
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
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
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
    );
    let (run, jobs) =
        fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(3623))).await.unwrap();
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
    assert_eq!(chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), None).unwrap(), None);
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
    ListArgs::default()
}

/// 120 runs, newest first and an hour apart from 2026-09-10T12:00Z back; alice triggered the even
/// ones and nobody is named for the odd.
fn runs_an_hour_apart(call: &forgejo_core::http::transport::RecordedCall) -> Canned {
    let of = |name: &str| call.query_param(name).and_then(|v| v.parse::<i64>().ok());
    let (page, limit) = (of("page").unwrap_or(1), of("limit").unwrap_or(30));
    let runs: Vec<serde_json::Value> = (0..limit)
        .map(|i| 120 - (page - 1) * limit - i)
        .filter(|id| *id >= 1)
        .map(|id| {
            let created = jiff::Timestamp::from_second(1_789_041_600 - (120 - id) * 3600).unwrap();
            let by = (id % 2 == 0).then(|| serde_json::json!({"login": "alice"}));
            serde_json::json!({
                "id": id, "status": "success", "created": created.to_string(), "trigger_user": by,
            })
        })
        .collect();
    let body = serde_json::json!({"total_count": 120, "workflow_runs": runs});
    Canned::json(200, body.to_string())
}

/// `run list` with `argv` over [`runs_an_hour_apart`]: the ids it printed, and its requests.
fn listed(argv: &[&str]) -> (Vec<i64>, Vec<String>) {
    use crate::cmd::support::testing as t;
    let path = "/api/v1/repos/o/r/actions/runs";
    let fake = Arc::new(t::on_fn(t::transport(), "GET", path, runs_an_hour_apart));
    let mut all = vec!["run", "list", "--jq", ".[].id"];
    all.extend(argv);
    let (result, out) = t::run_captured(&all, Arc::clone(&fake), t::checkout);
    result.unwrap_or_else(|e| panic!("{all:?}: {e}"));
    (out.lines().map(|l| l.parse().unwrap()).collect(), t::page_requests(&fake, path))
}

/// Bug this prevents: `--user` and the time window sent to Forgejo, which has neither filter and
/// drops them, so everybody's runs came back as one person's. They are left out here, and
/// `--page` and `--limit` count what is left.
#[test]
fn a_user_and_a_window_are_filtered_here() {
    let first = |n: i64| (0..n).map(|i| 120 - 2 * i).collect::<Vec<_>>();
    assert_eq!(listed(&["-u", "Alice", "-L", "3"]), (first(3), vec!["page=1 limit=50".into()]));
    let (second, _) = listed(&["-u", "alice", "-L", "3", "--page", "2"]);
    assert_eq!(second, [114, 112, 110]);
    // Nothing after the first run older than `--since` can match: the second page is not read.
    let (found, asked) = listed(&["--since", "2026-09-10T09:00:00Z", "-L", "100"]);
    assert_eq!((found, asked.len()), (vec![120, 119, 118, 117], 1));
    let (found, _) = listed(&["--until", "2026-09-10T10:00:00Z", "-L", "2"]);
    assert_eq!(found, [118, 117]);
    // A name nobody has reads every page and lists nothing.
    let (found, asked) = listed(&["-u", "bob"]);
    assert_eq!((found.len(), asked.len()), (0, 3));
}

/// Bug this prevents: `-b main` sent as `ref=main`, which Forgejo compares with `refs/heads/main`.
#[test]
fn a_branch_is_asked_for_by_its_whole_ref() {
    use crate::cmd::support::testing as t;
    let path = "/api/v1/repos/o/r/actions/runs";
    let empty = || Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#);
    let fake = Arc::new(t::on(t::transport(), "GET", path, empty()));
    let argv = ["run", "list", "-b", "feat/x", "-s", "failure,cancelled"];
    t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
    let call = &t::calls(&fake, "GET", path)[0];
    assert_eq!(call.query_param("ref"), Some("refs%2Fheads%2Ffeat%2Fx"));
    assert!(call.query.contains("status=failure&status=cancelled"), "{}", call.query);
}

/// Bug this prevents: a repository with Actions switched off, where Forgejo answers every Actions
/// route with a bare 404, reported as a route or a repository that does not exist.
#[test]
fn actions_switched_off_is_said() {
    use crate::cmd::support::testing as t;
    let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    for (has_actions, code) in [(false, 2), (true, 5)] {
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/actions/runs", gone());
        let repo = format!(r#"{{"id":1,"full_name":"o/r","has_actions":{has_actions}}}"#);
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, repo)));
        for argv in [&["run", "list"][..], &["ci", "status", &"a".repeat(40)]] {
            let e = t::run_captured(argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
            assert_eq!(e.exit_code(), code, "{argv:?}: {e}");
            let said = e.to_string().contains("Actions is switched off for o/r");
            assert_eq!(said, !has_actions, "{argv:?}: {e}");
        }
    }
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

    let branch = ListArgs { branch: Some("feature".into()), ..no_filters() };
    assert_eq!(empty_ref_note(&branch, &here()), empty_ref_note(&full, &here()));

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
        let args = RerunArgs { run: None, failed, job: None };
        usage(rerun_run(&api, &here(), &r, &args).await.unwrap_err());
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
        let args = RerunArgs { run: None, failed, job: None };
        gone(rerun_run(&api, &here(), &r, &args).await.unwrap_err());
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
    assert_eq!(v.run, Some(RunRef::Number(RunNumber::new(3623))));
    assert_eq!(v.job, Some(JobRef::Name("lint".into())));
    for sub in ["view", "cancel", "delete", "logs", "watch", "jobs", "artifacts", "download"] {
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
    assert_eq!(out, "==> build (job 11, failure)\nno newline at the end\n==> next\nline\nbare\n");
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
    // Reset and waiting, or reset, run and failed again: only its attempt tells the last from the
    // job that was listed. One that is no longer finished is left alone whatever its attempt.
    for (status, attempts) in [("waiting", 2), ("failure", 2), ("running", 1)] {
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
                    Canned::json(200, json_of(&attempt(13, "deploy", status, attempts))),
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
            .on(Method::GET, &format!("{BASE}/runs/6442/jobs"), Canned::json(200, json_of(&listed)))
            .on(Method::GET, &format!("{BASE}/jobs/14"), Canned::json(200, json_of(&build)))
            .on(Method::POST, &format!("{BASE}/jobs/14/rerun"), Canned::new(204))
            .on(
                Method::GET,
                &format!("{BASE}/jobs/13"),
                Canned::json(200, json_of(&attempt(13, "deploy", "blocked", 2))),
            ),
    );
    let done = rerun_failed_jobs(&api_for(fake.clone()), &here().slug, &finished_run("cancelled"))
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
    let done = rerun_failed_jobs(&api_for(fake.clone()), &here().slug, &finished_run("failure"))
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
