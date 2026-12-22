//! `fjo ci`'s tests: argument parsing, the requests each subcommand makes, the human and
//! `--json` views, the exit-code mapping, and `watch`'s no-spin guarantee.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use forgejo_core::error::ErrorKind;
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{JobId, RunId};
use forgejo_model::ActionRunJob;
use serde_json::json;

use super::view::{self, RunView};
use super::watch::{Poll, follow, states};
use super::*;
use crate::cmd::support::poll::changes;
use crate::cmd::support::testing::{self, on, on_fn};

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
const RUNS: &str = "/api/v1/repos/o/r/actions/runs";

fn slug() -> RepoSlug {
    RepoSlug::new("o", "r")
}

fn resolved(selector: Option<&str>) -> Resolved {
    Resolved {
        slug: slug(),
        sha: SHA.parse().expect("a whole commit id"),
        label: "PR #2626 (renovate/zip-9.x)".into(),
        selector: selector.map(str::to_owned),
        host: forgejo_core::config::HostKey::parse("git.example.org").expect("a host"),
    }
}

/// A run as the API sends one. Built from JSON so the timestamps go through the real
/// deserializer.
fn run(id: i64, file: &str, status: &str) -> ActionRun {
    run_with(id, file, "pull_request", status, json!({}))
}

/// The run's number, distinct from its id as on any instance with more than one repository.
fn number(id: i64) -> i64 {
    if id > 3000 { id - 2819 } else { id }
}

fn run_with(id: i64, file: &str, event: &str, status: &str, extra: serde_json::Value) -> ActionRun {
    let mut v = json!({
        "id": id,
        "index_in_repo": number(id),
        "workflow_id": file,
        "event": event,
        "prettyref": "#2626",
        "status": status,
        "commit_sha": SHA,
        // Forgejo links a run by its number, not its id (measured).
        "html_url": format!("https://git.example.org/o/r/actions/runs/{}", number(id)),
    });
    if let (Some(base), Some(more)) = (v.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    serde_json::from_value(v).expect("a well-formed run")
}

fn job(id: i64, name: &str, status: &str) -> ActionRunJob {
    ActionRunJob {
        id: JobId::new(id),
        name: name.into(),
        status: status.into(),
        ..Default::default()
    }
}

fn runs_body(runs: &[ActionRun]) -> String {
    json!({"total_count": runs.len(), "workflow_runs": runs}).to_string()
}

/// Forgejo's jobs listing is a bare array, not Gitea's `{total_count, jobs}` envelope.
fn jobs_body(jobs: &[ActionRunJob]) -> String {
    json!(jobs).to_string()
}

fn jobs_path(run: i64) -> String {
    format!("{RUNS}/{run}/jobs")
}

// ------------------------------------------------------------------------------- arguments

#[derive(Parser)]
struct Harness {
    #[command(subcommand)]
    top: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Ci(Args),
}

fn parse(argv: &[&str]) -> std::result::Result<Args, clap::Error> {
    let mut full = vec!["fjo", "ci"];
    full.extend(argv);
    Harness::try_parse_from(full).map(|h| match h.top {
        Top::Ci(a) => a,
    })
}

/// The target a positional parses to.
fn target(raw: &str) -> Target {
    raw.parse().expect("every non-empty target parses")
}

#[test]
fn bare_ci_is_status_and_takes_its_flags() {
    let a = parse(&["2626", "--all", "-W", "ci.yml"]).unwrap();
    assert!(a.command.is_none());
    assert_eq!(a.status.target, Some(target("2626")));
    assert!(a.status.all);
    assert_eq!(a.status.workflow.as_deref(), Some("ci.yml"));

    let a = parse(&[]).unwrap();
    assert!(a.command.is_none() && a.status.target.is_none());
}

/// A subcommand name in first position is the subcommand; `status` makes a branch of that name
/// reachable, which the long help documents.
#[test]
fn a_subcommand_wins_and_status_reaches_a_branch_named_like_one() {
    let a = parse(&["logs", "2626", "--job", "Fast Checks"]).unwrap();
    let Some(Cmd::Logs(l)) = a.command else { panic!("logs") };
    assert_eq!(l.target, Some(target("2626")));
    assert_eq!(l.job, Some(JobRef::Name("Fast Checks".into())));

    let a = parse(&["status", "logs"]).unwrap();
    let Some(Cmd::Status(s)) = a.command else { panic!("status") };
    assert_eq!(s.target, Some(target("logs")));

    // Once a bare-status flag is given, a later word is the target, not a subcommand
    // (`args_conflicts_with_subcommands`): `--all` never silently reaches `logs`.
    let a = parse(&["--all", "logs"]).unwrap();
    assert!(a.command.is_none());
    assert_eq!(a.status.target, Some(target("logs")));
}

#[test]
fn logs_all_and_job_are_exclusive() {
    assert!(parse(&["logs", "--all", "--job", "build"]).is_err());
    assert!(parse(&["logs", "--all"]).is_ok());
}

/// Bug this prevents: a zero `--interval`, which would poll in a tight loop.
#[test]
fn the_watch_interval_cannot_be_zero_and_defaults_are_as_documented() {
    assert!(parse(&["watch", "--interval", "0"]).is_err());
    let Some(Cmd::Watch(w)) = parse(&["watch"]).unwrap().command else { panic!("watch") };
    assert_eq!((w.interval.get(), w.appear_timeout), (Duration::from_secs(5), 60));
    let Some(Cmd::Watch(w)) =
        parse(&["watch", "-i", "2", "--appear-timeout", "0"]).unwrap().command
    else {
        panic!("watch")
    };
    assert_eq!((w.interval.get(), w.appear_timeout), (Duration::from_secs(2), 0));
    // The duration grammar works too, and the help is unchanged: SECONDS, default 5.
    let Some(Cmd::Watch(w)) = parse(&["watch", "-i", "1m"]).unwrap().command else {
        panic!("watch")
    };
    assert_eq!(w.interval.get(), Duration::from_secs(60));
}

#[test]
fn every_subcommand_describes_itself() {
    let cmd = Harness::command();
    let ci = cmd.find_subcommand("ci").unwrap();
    for sub in ["status", "logs", "watch", "rerun"] {
        let s = ci.find_subcommand(sub).unwrap_or_else(|| panic!("{sub}"));
        assert!(s.get_about().is_some(), "{sub}");
        assert!(s.get_long_about().is_some(), "{sub}");
    }
}

/// Bare `--json` lists `status`'s fields without a runtime; the text-producing subcommands have
/// none, and say so before any request.
#[test]
fn json_fields_are_the_run_table_for_status_only() {
    assert!(matches!(fields_for(None), FieldTable::Op("ActionRun")));
    let status = Cmd::Status(StatusArgs::default());
    assert!(matches!(fields_for(Some(&status)), FieldTable::Op("ActionRun")));
    for cmd in [Cmd::Logs(LogsArgs::default()), Cmd::Rerun(RerunArgs::default())] {
        assert!(matches!(fields_for(Some(&cmd)), FieldTable::None(_) | FieldTable::Prose(_)));
        let err = Emit::prepare(&testing::json_globals(""), fields_for(Some(&cmd))).err();
        assert_eq!(err.map(|e| e.exit_code()), Some(2));
    }
}

// ------------------------------------------------------------------------------- selection

#[test]
fn selection_hides_superseded_runs_unless_all_and_filters_by_workflow_file() {
    let runs = vec![
        run(10, "ci.yml", "failure"),
        run(12, "ci.yml", "success"),
        run(11, "lint.yml", "running"),
    ];
    let ids = |v: Vec<&ActionRun>| v.iter().map(|r| r.id.get()).collect::<Vec<_>>();
    assert_eq!(ids(select(&runs, false, None)), [11, 12]);
    assert_eq!(ids(select(&runs, true, None)), [10, 11, 12]);
    assert_eq!(ids(select(&runs, false, Some("ci.yml"))), [12]);
    assert_eq!(ids(select(&runs, false, Some(".forgejo/workflows/ci.yml"))), [12]);
    assert!(select(&runs, false, Some("nope.yml")).is_empty());
}

#[test]
fn hints_name_the_target_and_carry_an_explicit_repo() {
    let g = GlobalOpts::default();
    assert_eq!(
        hint("logs", &resolved(Some("2626")), &g, None),
        "fjo ci logs 2626 --host git.example.org"
    );
    assert_eq!(hint("watch", &resolved(None), &g, None), "fjo ci watch --host git.example.org");
    let g = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    assert_eq!(
        hint("logs", &resolved(Some("main")), &g, None),
        "fjo ci logs main --host git.example.org -R o/r"
    );
    let url = "https://git.example.org/o/r/pulls/7";
    assert_eq!(
        hint("logs", &resolved(Some(url)), &g, None),
        format!("fjo ci logs {url} --host git.example.org")
    );
}

#[test]
fn the_empty_note_says_why_and_names_the_workflows_a_filter_missed() {
    let note = no_runs_message(&resolved(Some("2626")), &[], None);
    assert!(
        note.starts_with("no Actions runs for f36d1a7 (PR #2626 (renovate/zip-9.x))"),
        "{note}"
    );
    assert!(note.contains("`on:` filters"), "{note}");

    let runs = vec![run(1, "ci.yml", "success"), run(2, "lint.yml", "waiting")];
    let note = no_runs_message(&resolved(None), &runs, Some("nope.yml"));
    assert!(note.contains("no run of nope.yml") && note.ends_with("ci.yml, lint.yml"), "{note}");
    let note = no_runs_message(&resolved(None), &runs, Some("https://me:s3cret@h.test/ci.yml"));
    assert!(note.contains("h.test/ci.yml") && !note.contains("s3cret"), "{note}");
}

/// Bug this prevents: `fjo ci rerun --workflow .github/workflows/ci.yml` rerunning the `ci.yml` of
/// `.forgejo/workflows`, because a run records only the name.
#[test]
fn rerun_changes_no_run_of_another_file_of_the_same_name() {
    let contents = "/api/v1/repos/o/r/contents/.forgejo/workflows";
    let ci = r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"}]"#;
    for (given, listing, reruns) in [
        ("ci.yml", Canned::json(200, ci), true),
        (".forgejo/workflows/ci.yml", Canned::json(200, ci), true),
        (".github/workflows/ci.yml", Canned::json(200, ci), false),
        (".forgejo/workflows/ci.yml", Canned::json(403, "{}"), true),
        (".github/workflows/ci.yml", Canned::json(403, "{}"), false),
    ] {
        let failed = Canned::json(200, runs_body(&[run(1, "ci.yml", "failure")]));
        let fake = FakeTransport::new().fallback(Canned::json(404, "{}"));
        let fake = on(fake, "GET", RUNS, failed);
        let fake = on(fake, "GET", contents, listing);
        let fake = Arc::new(fake);
        let argv = ["ci", "rerun", SHA, "--workflow", given, "-R", "o/r"];
        let result = testing::run_argv(&argv, fake.clone(), testing::checkout);
        // The jobs are read only for a run that is about to be rerun.
        let read = testing::calls(&fake, "GET", &jobs_path(1)).len();
        assert_eq!(read, usize::from(reruns), "{given}: {result:?}");
        assert!(result.is_err(), "{given}");
    }
}

/// Bug this prevents: `fjo ci <sha> --workflow ./.forgejo/workflows/ci.yml`, or a mistyped file,
/// saying "no run" of it and exiting 0 for a commit whose CI failed.
#[test]
fn a_workflow_that_is_not_there_is_never_a_pass() {
    let contents = "/api/v1/repos/o/r/contents/.forgejo/workflows";
    let files = r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"},
        {"name":"docs.yml","path":".forgejo/workflows/docs.yml","type":"file"}]"#;
    let on_default =
        r#"[{"name":"target.yml","path":".forgejo/workflows/target.yml","type":"file"}]"#;
    for (verb, given, code) in [
        ("status", "ci.yml", 1),
        ("status", "./.forgejo/workflows/ci.yml", 1),
        ("status", "./ci.yml", 1),
        ("status", "nope.yml", 5),
        ("status", ".forgejo/workflows/nope.yml", 5),
        ("status", ".github/workflows/nope.yml", 5),
        ("watch", "nope.yml", 5),
        ("logs", "nope.yml", 5),
        ("rerun", "nope.yml", 5),
        // It is there, and did not run on this commit.
        ("status", "docs.yml", 0),
        ("rerun", "docs.yml", 0),
        // It is on the default branch alone, as one for `pull_request_target` may be.
        ("status", "target.yml", 0),
    ] {
        let fake = FakeTransport::new().fallback(Canned::json(404, "{}"));
        let fake =
            on(fake, "GET", RUNS, Canned::json(200, runs_body(&[run(1, "ci.yml", "failure")])));
        let fake = on(fake, "GET", &jobs_path(1), Canned::json(200, "[]"));
        let fake = on_fn(fake, "GET", contents, move |call| {
            let at_the_commit = call.query.contains(SHA);
            Canned::json(200, if at_the_commit { files } else { on_default })
        });
        let argv = ["ci", verb, SHA, "--workflow", given, "-R", "o/r"];
        let result = testing::run_argv(&argv, Arc::new(fake), testing::checkout);
        let got = result.as_ref().map_or_else(forgejo_core::Error::exit_code, |()| 0);
        assert_eq!(got, code, "{verb} {given}: {result:?}");
        if code == 5 {
            let hint = result.unwrap_err().ctx.hint;
            assert!(verb == "watch" || hint.is_some_and(|h| h.contains("ci.yml")), "{given}");
        }
    }
}

/// Bug this prevents: `fjo ci f36d1a7 -R x/y` in a checkout of o/r reading the short id in o/r's
/// commits, and reporting on a commit of the wrong repository.
#[test]
fn a_short_commit_is_read_from_the_checkout_only_in_one_of_the_repository() {
    use forgejo_core::context::git::GitOutput;
    let git =
        || testing::checkout().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
    for (repo, asked) in [("o/r", 0), ("x/y", 1)] {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(404, "{}")));
        let result = testing::run_argv(&["ci", "status", &SHA[..7], "-R", repo], fake.clone(), git);
        assert!(result.is_err(), "{repo}");
        let commit = format!("/api/v1/repos/{repo}/git/commits/{}", &SHA[..7]);
        assert_eq!(testing::calls(&fake, "GET", &commit).len(), asked, "{repo}: {result:?}");
    }
}

// ---------------------------------------------------------------------------------- gather

/// Jobs are fetched for the failed and the pending run only — a run that passed or was skipped
/// costs nothing — and a waiting job is explained.
#[tokio::test]
async fn jobs_are_fetched_only_for_failed_and_pending_runs() {
    let runs = vec![
        run(6442, "ci.yml", "failure"),
        run(6443, "review.yml", "waiting"),
        run(6444, "pr-title.yml", "success"),
        run(6445, "docs.yml", "skipped"),
    ];
    let fake = on(
        on(
            testing::transport(),
            "GET",
            &jobs_path(6442),
            Canned::json(
                200,
                jobs_body(&[job(1, "Fast Checks", "failure"), job(2, "Docs", "success")]),
            ),
        ),
        "GET",
        &jobs_path(6443),
        Canned::json(
            200,
            jobs_body(&[{
                let mut j = job(3, "review", "waiting");
                j.runs_on = vec!["duck-runner-huge".into()];
                j
            }]),
        ),
    );
    let fake =
        Arc::new(on(fake, "GET", "/api/v1/repos/o/r/actions/runners", testing::one_page("[]")));
    let selected = select(&runs, false, None);
    let views = view::gather(&testing::api(fake.clone()), &slug(), &selected, true).await.unwrap();

    let jobs_calls: Vec<String> =
        fake.calls().into_iter().map(|c| c.path).filter(|p| p.ends_with("/jobs")).collect();
    assert_eq!(jobs_calls, [jobs_path(6442), jobs_path(6443)]);
    assert_eq!(views[0].failed_jobs.iter().map(|j| j.id.get()).collect::<Vec<_>>(), [1]);
    assert!(views[1].waiting[0].contains("duck-runner-huge"), "{:?}", views[1].waiting);
    assert!(views[2].failed_jobs.is_empty() && views[2].waiting.is_empty());
}

/// `--json` prints no diagnosis, so it must not pay for one: only the failed run's jobs, which
/// the error names, are fetched.
#[tokio::test]
async fn without_a_diagnosis_a_pending_run_costs_nothing() {
    let runs = vec![run(6442, "ci.yml", "failure"), run(6443, "x.yml", "waiting")];
    let fake = Arc::new(on(
        testing::transport(),
        "GET",
        &jobs_path(6442),
        Canned::json(200, jobs_body(&[job(1, "build", "failure")])),
    ));
    let selected = select(&runs, false, None);
    view::gather(&testing::api(fake.clone()), &slug(), &selected, false).await.unwrap();
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
}

// ------------------------------------------------------------------------------- the views

/// A finished run that took `seconds`, as Forgejo reports it: a Go `time.Duration`, in
/// nanoseconds.
fn timed(id: i64, file: &str, status: &str, seconds: i64) -> ActionRun {
    run_with(id, file, "pull_request", status, json!({ "duration": seconds * 1_000_000_000 }))
}

fn mixed_runs() -> Vec<ActionRun> {
    vec![
        timed(6442, "ci.yml", "failure", 404),
        run(6443, "claude-code-review.yml", "waiting"),
        timed(6444, "pr-title.yml", "success", 12),
        run(6445, "docs.yml", "skipped"),
        run_with(6446, "build.yml", "push", "running", json!({})),
        run_with(6447, "build.yml", "pull_request", "cancelled", json!({})),
    ]
}

fn mixed_views(runs: &[ActionRun]) -> Vec<RunView<'_>> {
    let mut views: Vec<RunView<'_>> =
        select(runs, false, None).into_iter().map(RunView::bare).collect();
    for v in &mut views {
        match v.run.id.get() {
            6442 => {
                v.failed_jobs = vec![
                    job(33898, "Fast Checks (fmt + static lints)", "failure"),
                    job(33900, "Build - workspace", "failure"),
                ]
            }
            6443 => {
                v.waiting = vec![
                    "job review requires runs-on duck-runner-huge, but no runner matches all \
                     labels. The job will wait indefinitely. no runner is visible to this \
                     repository"
                        .into(),
                ]
            }
            _ => {}
        }
    }
    views
}

/// The view the design draws: failed first with its failed jobs, then pending with its waiting
/// diagnosis, then passed (skipped among them), and the next command last. A workflow with runs
/// for two events is told apart by the event.
#[test]
fn status_human_output_golden() {
    let runs = mixed_runs();
    let views = mixed_views(&runs);
    let next = view::next_verb(&views)
        .map(|v| hint(v, &resolved(Some("2626")), &GlobalOpts::default(), None));
    assert_eq!(next.as_deref(), Some("fjo ci logs 2626 --host git.example.org"));
    insta::assert_snapshot!(view::render(
        &resolved(Some("2626")),
        &views,
        &testing::term(),
        next.as_deref()
    ));
}

#[test]
fn status_human_output_when_all_is_well_has_no_next_line() {
    let runs = vec![timed(1, "ci.yml", "success", 61), run(2, "docs.yml", "skipped")];
    let views: Vec<RunView<'_>> =
        select(&runs, false, None).into_iter().map(RunView::bare).collect();
    assert_eq!(view::next_verb(&views), None);
    insta::assert_snapshot!(view::render(&resolved(None), &views, &testing::term(), None));
}

#[test]
fn status_human_output_pending_suggests_watch() {
    let runs = vec![timed(1, "ci.yml", "success", 61), run(2, "lint.yml", "running")];
    let views: Vec<RunView<'_>> =
        select(&runs, false, None).into_iter().map(RunView::bare).collect();
    let next = view::next_verb(&views)
        .map(|v| hint(v, &resolved(Some("main")), &GlobalOpts::default(), None));
    insta::assert_snapshot!(view::render(
        &resolved(Some("main")),
        &views,
        &testing::term(),
        next.as_deref()
    ));
}

/// No runs: the header alone (the note goes to stderr), and exit 0.
#[test]
fn status_human_output_for_a_commit_with_no_runs() {
    let out = view::render(&resolved(Some("2626")), &[], &testing::term(), None);
    insta::assert_snapshot!(out);
    assert!(view::verdict(&resolved(Some("2626")), &[], None, None).is_ok());
}

fn json_of(selected: &[&ActionRun], fields: &str) -> String {
    testing::emitted(&testing::json_globals(fields), RUN_FIELDS, &testing::term(), |e| {
        e.json(selected)
    })
}

#[test]
fn status_json_output_golden() {
    let runs = mixed_runs();
    let selected = select(&runs, false, None);
    insta::assert_snapshot!(json_of(&selected, "id,index_in_repo,status,workflow_id,event"));
    assert_eq!(json_of(&[], "id").trim(), "[]");
}

// ----------------------------------------------------------------------------- exit codes

#[test]
fn a_failed_run_is_ci_failed_exit_1_naming_its_failed_jobs() {
    let runs = mixed_runs();
    let views = mixed_views(&runs);
    let err = view::verdict(&resolved(Some("2626")), &views, None, None).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    let ErrorKind::CiFailed { target, sha, failed, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((target.as_deref(), sha.as_str()), (Some("2626"), SHA));
    // A failure outranks a pending sibling; cancelled is a failure too. In display order.
    assert_eq!(failed.iter().map(|f| f.id.get()).collect::<Vec<_>>(), [6447, 6442]);
    assert_eq!(failed[1].failed_jobs, ["Fast Checks (fmt + static lints)", "Build - workspace"]);
    assert_eq!((failed[0].workflow.as_str(), failed[1].workflow.as_str()), ("build.yml", "ci.yml"));
}

#[test]
fn an_unfinished_run_is_ci_pending_exit_8() {
    let runs = [run(1, "ci.yml", "success"), run(2, "lint.yml", "waiting")];
    let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
    let err = view::verdict(&resolved(None), &views, None, None).unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::CiPending { target, pending, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((target, pending.as_slice()), (&None, &["lint.yml".to_owned()][..]));
}

#[test]
fn skipped_counts_as_success() {
    let runs = [run(1, "ci.yml", "success"), run(2, "docs.yml", "skipped")];
    let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
    assert!(view::verdict(&resolved(None), &views, None, None).is_ok());
}

// ------------------------------------------------------------------------------------ logs

fn two_workflows() -> FakeTransport {
    // A third one that has no run.
    let files = r#"[{"name":"idle.yml","path":".forgejo/workflows/idle.yml","type":"file"}]"#;
    let transport = on(
        testing::transport(),
        "GET",
        "/api/v1/repos/o/r/contents/.forgejo/workflows",
        Canned::json(200, files),
    );
    on(
        on(
            transport,
            "GET",
            &jobs_path(6442),
            Canned::json(
                200,
                jobs_body(&[job(11, "build", "failure"), job(12, "lint", "success")]),
            ),
        ),
        "GET",
        &jobs_path(6450),
        Canned::json(200, jobs_body(&[job(21, "build", "success"), job(22, "publish", "success")])),
    )
}

fn logs_runs() -> Vec<ActionRun> {
    vec![run(6442, "ci.yml", "failure"), run(6450, "release.yml", "success")]
}

/// By default only failed jobs, and jobs are listed only for the runs that failed.
#[tokio::test]
async fn logs_default_to_the_failed_jobs_of_the_failed_runs() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let fake = Arc::new(two_workflows());
    let picked =
        logs::pick(&testing::api(fake.clone()), &slug(), &selected, false, None).await.unwrap();
    assert_eq!(picked.iter().map(|(_, j)| j.id.get()).collect::<Vec<_>>(), [11]);
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
}

#[tokio::test]
async fn logs_all_prints_every_job_of_every_run() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let picked =
        logs::pick(&testing::api(Arc::new(two_workflows())), &slug(), &selected, true, None)
            .await
            .unwrap();
    assert_eq!(picked.iter().map(|(_, j)| j.id.get()).collect::<Vec<_>>(), [11, 12, 21, 22]);
}

/// Bug this prevents: `--job build` silently picking one of two workflows' `build` jobs. It is
/// refused, and every candidate is labelled with its workflow so the next attempt can pass an id.
#[tokio::test]
async fn a_job_name_ambiguous_across_workflows_is_refused_with_labelled_candidates() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let api = testing::api(Arc::new(two_workflows()));
    let err = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("build".into())))
        .await
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    let msg = err.to_string();
    assert!(
        msg.contains("ci.yml / build (id 11)") && msg.contains("release.yml / build (id 21)"),
        "{msg}"
    );

    // A unique name, or the id, picks across runs — including a run that passed.
    let picked = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("publish".into())))
        .await
        .unwrap();
    assert_eq!((picked[0].0.id.get(), picked[0].1.id.get()), (6450, 22));
    let picked = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Id(JobId::new(21))))
        .await
        .unwrap();
    assert_eq!(picked[0].1.name, "build");
}

#[test]
fn every_log_is_headed_with_its_workflow_run_and_job() {
    let runs = logs_runs();
    let picked =
        vec![(&runs[0], job(11, "build", "failure")), (&runs[1], job(21, "build", "success"))];
    let out = logs::assemble(&picked, &[Some("one".to_owned()), Some("two\n".to_owned())]);
    assert_eq!(
        out,
        "==> ci.yml / build (run 6442, job 11) <==\none\n==> release.yml / build (run 6450, job 21) <==\ntwo\n"
    );
}

// ----------------------------------------------------------------------------------- watch

fn poll(appear: u64) -> Poll<'static> {
    Poll {
        workflow: None,
        interval: "1".parse().unwrap(),
        appear_timeout: Duration::from_secs(appear),
    }
}

/// Bug this prevents: a watch loop that re-polls without sleeping. Every poll that does not
/// return is followed by exactly one sleep of `--interval`, and each change is reported once.
#[tokio::test]
async fn watch_sleeps_between_every_poll_and_reports_each_change() {
    let replies = [
        vec![run(1, "ci.yml", "waiting"), run(2, "lint.yml", "running")],
        vec![run(1, "ci.yml", "running"), run(2, "lint.yml", "running")],
        vec![run(1, "ci.yml", "failure"), run(2, "lint.yml", "success")],
    ]
    .iter()
    .map(|r| Canned::json(200, runs_body(r)))
    .collect();
    let fake = Arc::new(testing::transport().on_sequence(testing::method("GET"), RUNS, replies));
    let slept = Cell::new(Vec::<Duration>::new());
    let mut said = Vec::new();
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(60),
        |d| {
            let mut v = slept.take();
            v.push(d);
            slept.set(v);
            std::future::ready(())
        },
        |line| said.push(line.to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(fake.call_count(), 3);
    assert_eq!(slept.take(), [Duration::from_secs(1); 2]);
    assert_eq!(
        said,
        ["ci.yml: waiting → running", "ci.yml: running → failure", "lint.yml: running → success"]
    );
    assert!(fake.calls()[0].query.contains(&format!("head_sha={SHA}")));
}

/// Bug this prevents: an hour's watch ended by one answer of a server that was restarting.
#[tokio::test]
async fn watch_rides_out_a_restart_of_the_server() {
    let replies = vec![
        Canned::json(200, runs_body(&[run(1, "ci.yml", "running")])),
        Canned::json(503, "{}").with_header("retry-after", "20"),
        Canned::html(404, "<html>starting</html>"),
        Canned::json(200, runs_body(&[run(1, "ci.yml", "success")])),
    ];
    let fake = Arc::new(testing::transport().on_sequence(testing::method("GET"), RUNS, replies));
    let slept = Cell::new(Duration::ZERO);
    let wait = |d| {
        slept.set(slept.get() + d);
        std::future::ready(())
    };
    let runs = follow(&testing::api(fake), &resolved(None), &poll(60), wait, |_| ()).await.unwrap();
    assert_eq!(runs[0].status, "success");
    assert_eq!(slept.get(), Duration::from_secs(22), "the server asked for 20s");

    // A server that never answered is not one that restarts.
    let down = on(testing::transport(), "GET", RUNS, Canned::json(503, "{}"));
    let (api, never) = (testing::api(Arc::new(down)), |_| async { panic!("it waited") });
    let e = follow(&api, &resolved(None), &poll(60), never, |_| ()).await.unwrap_err();
    assert_eq!(e.exit_code(), 7, "{e}");
}

/// Right after a push there may be no runs yet. The loop keeps polling — sleeping each time —
/// until `--appear-timeout`, then answers the empty list for `status` to report.
#[tokio::test]
async fn watch_waits_for_runs_to_appear_then_gives_up() {
    let fake = Arc::new(on_fn(testing::transport(), "GET", RUNS, |_| {
        Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#)
    }));
    let sleeps = Cell::new(0);
    let mut said = Vec::new();
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(2),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |line| said.push(line.to_owned()),
    )
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!((fake.call_count(), sleeps.get()), (3, 2));
    assert_eq!(said.len(), 1, "announced once, not every poll: {said:?}");
    assert!(said[0].contains("waiting up to 2s"), "{said:?}");
}

/// Bug this prevents: `fjo ci watch && fjo pr merge` merging a commit no workflow ever ran on,
/// because giving up on a run was reported as `status` reports an empty list: exit 0.
#[test]
fn watch_that_saw_no_run_exits_8_and_status_does_not() {
    for (args, exit) in [
        (&["ci", "watch", SHA, "--appear-timeout", "0", "-R", "o/r"][..], 8),
        (&["ci", "watch", SHA, "--appear-timeout", "0", "-R", "o/r", "--jq", ".[].id"], 8),
        (&["ci", "status", SHA, "-R", "o/r"], 0),
    ] {
        let fake = FakeTransport::new().fallback(Canned::json(404, "{}"));
        let fake = on(fake, "GET", RUNS, Canned::json(200, runs_body(&[])));
        let result = testing::run_argv(args, Arc::new(fake), testing::checkout);
        let got = result.as_ref().map_or_else(forgejo_core::Error::exit_code, |()| 0);
        assert_eq!(got, exit, "{args:?}: {result:?}");
        if let Err(e) = result {
            assert!(matches!(e.kind(), ErrorKind::CiNoRuns { .. }), "{e:?}");
        }
    }
}

/// Bug this prevents: a mistyped `--workflow` waited for until `--appear-timeout`.
#[tokio::test]
async fn watch_does_not_wait_for_a_workflow_that_is_not_there() {
    let fake = FakeTransport::new().fallback(Canned::json(404, "{}"));
    let fake = Arc::new(on(fake, "GET", RUNS, Canned::json(200, runs_body(&[]))));
    let e = follow(
        &testing::api(fake),
        &resolved(None),
        &Poll { workflow: Some("nope.yml"), ..poll(60) },
        |_| -> std::future::Ready<()> { panic!("it waited") },
        |line| panic!("it said {line}"),
    )
    .await
    .unwrap_err();
    assert_eq!(e.exit_code(), 5, "{e}");
}

/// A run that appears after a few empty polls is followed like any other.
#[tokio::test]
async fn watch_follows_a_run_that_appears_late() {
    let replies = vec![
        Canned::json(200, runs_body(&[])),
        Canned::json(200, runs_body(&[run(1, "ci.yml", "waiting")])),
        Canned::json(200, runs_body(&[run(1, "ci.yml", "success")])),
    ];
    let fake = Arc::new(testing::transport().on_sequence(testing::method("GET"), RUNS, replies));
    let sleeps = Cell::new(0);
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(5),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(runs[0].status, "success");
    assert_eq!((fake.call_count(), sleeps.get()), (3, 2));
}

/// Bug this prevents: transitions matched across polls by display name. When a run of the same
/// `ci.yml` for another event appears, the first one's name gains a qualifier; matched by name it
/// would read as a brand-new run.
#[test]
fn watch_matches_runs_across_polls_by_identity_not_name() {
    let at = |id: i64, event: &str, status: &str| run_with(id, "ci.yml", event, status, json!({}));
    let waiting = at(1, "push", "waiting");
    let before = states(&[&waiting]);
    let running = at(1, "push", "running");
    let other = at(2, "pull_request", "waiting");
    let now = states(&[&running, &other]);
    assert_eq!(
        changes(&before, &now),
        ["ci.yml (push): waiting → running", "ci.yml (pull_request): waiting"]
    );

    // Both present on both polls, only one moves: the transition lands on the right one.
    let failed = at(2, "pull_request", "failure");
    let later = states(&[&running, &failed]);
    assert_eq!(changes(&now, &later), ["ci.yml (pull_request): waiting → failure"]);
}

/// An appear timeout of 0 gives up on the first empty poll, without sleeping.
#[tokio::test]
async fn watch_with_no_appear_timeout_gives_up_at_once() {
    let fake = Arc::new(on_fn(testing::transport(), "GET", RUNS, |_| {
        Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#)
    }));
    let sleeps = Cell::new(0);
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(0),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |_| {},
    )
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!((fake.call_count(), sleeps.get()), (1, 0));
}

// ------------------------------------------------------------------------- Forgejo specifics

/// The failed-run fact carries the run's **id**, because its advice is `fjo run view <id>
/// --web` and the API path takes the id. Bug this prevents: passing `index_in_repo` — which is
/// what the run's own `html_url` carries on Forgejo — and so opening some other run's page, or
/// a 404, once an instance has more than one repository.
#[test]
fn a_failed_run_is_reported_by_its_id_not_the_number_in_its_url() {
    let runs = [run(6442, "ci.yml", "failure")];
    let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
    let err = view::verdict(&resolved(None), &views, None, None).unwrap_err();
    let ErrorKind::CiFailed { failed, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(failed[0].id, RunId::new(6442));
    assert_eq!(failed[0].url.as_deref(), Some("https://git.example.org/o/r/actions/runs/3623"));
    assert_ne!(runs[0].index_in_repo, 6442);
}

// ----------------------------------------------------------------------------------- rerun

#[test]
fn rerun_takes_a_target_and_a_workflow() {
    let Some(Cmd::Rerun(r)) = parse(&["rerun", "2626", "-W", "ci.yml"]).unwrap().command else {
        panic!("rerun")
    };
    assert_eq!((r.target, r.workflow.as_deref()), (Some(target("2626")), Some("ci.yml")));
    let Some(Cmd::Rerun(r)) = parse(&["rerun"]).unwrap().command else { panic!("rerun") };
    assert!(r.target.is_none() && r.workflow.is_none());
}

/// Only the failed run is rerun, through Forgejo's job route, one request per failed job: the
/// run that is still going and the run that passed are not touched, not even read.
#[tokio::test]
async fn rerun_asks_for_the_failed_jobs_of_failed_runs_only() {
    let mut build = job(11, "build", "failure");
    build.attempt = 1;
    let fake = Arc::new(on(
        on(
            on(
                testing::transport(),
                "GET",
                &jobs_path(6442),
                Canned::json(200, jobs_body(&[build.clone(), job(12, "lint", "success")])),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11",
            Canned::json(200, json!(build).to_string()),
        ),
        "POST",
        "/api/v1/repos/o/r/actions/jobs/11/rerun",
        testing::empty(),
    ));
    let runs = vec![
        run(6442, "ci.yml", "failure"),
        run(6443, "lint.yml", "running"),
        run(6444, "docs.yml", "success"),
    ];
    let selected = select(&runs, false, None);
    let mut said = Vec::new();
    let done =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(done.reran, 1);
    assert!(done.refused.is_empty());
    assert_eq!(fake.call_count(), 3, "{:?}", fake.calls());
    assert_eq!(said, ["reran build of ci.yml (run 6442)"]);
}

/// A server with one failed job in each of `runs`: `(run id, job id, the answer to rerunning it)`.
fn with_failed_jobs(runs: &[(i64, i64, Canned)]) -> FakeTransport {
    let mut fake = testing::transport();
    for (run, id, answer) in runs {
        let build = job(*id, "build", "failure");
        let one = format!("/api/v1/repos/o/r/actions/jobs/{id}");
        let body = jobs_body(std::slice::from_ref(&build));
        fake = on(fake, "GET", &jobs_path(*run), Canned::json(200, body));
        fake = on(fake, "GET", &one, Canned::json(200, json!(build).to_string()));
        fake = on(fake, "POST", &format!("{one}/rerun"), answer.clone());
    }
    fake
}

/// Forgejo refusing to rerun a job of a workflow that is switched off.
fn disabled() -> Canned {
    Canned::json(400, r#"{"message":"workflow is disabled"}"#)
}

/// Bug this prevents: one disabled workflow stopping `fjo ci rerun` before it reruns the
/// others. Every failed run is tried, and the refusal fails the command afterwards, said once: in
/// that error, naming the run, as the target executor lists a failed target, not as it happens as
/// well.
#[tokio::test]
async fn rerun_carries_on_past_a_run_the_server_refuses() {
    let fake = Arc::new(with_failed_jobs(&[(10, 11, disabled()), (20, 21, testing::empty())]));
    let runs = [run(10, "a-legacy.yml", "failure"), run(20, "ci.yml", "failure")];
    let selected: Vec<&ActionRun> = runs.iter().collect();
    let mut said = Vec::new();
    let done =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(done.reran, 1);
    assert_eq!(said, ["reran build of ci.yml (run 20)"]);
    let err = done.into_result(&resolved(None), None, None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { failed, total, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((failed.len(), *total), (1, 2), "{err}");
    let text = rendered(&err);
    assert_eq!(text.matches("a-legacy.yml (run 10)").count(), 1, "{text}");
}

/// Bug this prevents: a refusal said as it happened, then lost when a refused token stopped
/// the loop on a later run, since the token's error is the answer. As the target executor
/// does, what failed before the stop and what was not tried are said beside that error.
#[tokio::test]
async fn a_refusal_before_a_stop_is_said_beside_it() {
    let fake = Arc::new(with_failed_jobs(&[
        (6442, 11, disabled()),
        (6445, 21, Canned::json(401, r#"{"message":"token is required"}"#)),
    ]));
    let runs = [
        run(6442, "ci.yml", "failure"),
        run(6445, "docs.yml", "failure"),
        run(6446, "lint.yml", "failure"),
    ];
    let selected: Vec<&ActionRun> = runs.iter().collect();
    let mut said = Vec::new();
    let reruns =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert!(testing::calls(&fake, "GET", &jobs_path(6446)).is_empty(), "{:?}", fake.calls());
    let err = reruns.into_result(&resolved(None), None, None).unwrap_err();
    assert_eq!(err.exit_code(), 4, "{err}");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].starts_with("failed: ci.yml (run 6442): "), "{said:?}");
    assert_eq!(
        said[1],
        "not tried: lint.yml (run 6446), which would fail the same way as docs.yml (run 6445)"
    );
}

/// Bug this prevents: `fjo ci status -R o/r --host other.example` printing `fjo ci logs -R o/r`
/// as its next command and advice, which from anywhere else reaches `o/r` on the default host,
/// and then `-R other.example/forgejo/o/r` for a subpath install, which `-R` reads as the
/// repository `forgejo/o` plus a path; and a guess at which host a bare `-R` reaches leaving the
/// host out where it reaches another. A `fjo ci` hint that carries `-R owner/name` always names
/// the host with `--host`, as saved, as a `fjo run view` hint does; one rule decides both.
#[test]
fn a_carried_repo_always_names_its_host() {
    let runs = [run(1, "ci.yml", "failure")];
    let views = red_views(&runs);
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let here = GlobalOpts::default();
    let hosted = GlobalOpts { host: Some("Other.Example:3000".into()), ..GlobalOpts::default() };
    let url = "https://other.example:3000/o/r/pulls/7";
    for (host, target, globals, want) in [
        (
            "other.example:3000",
            Some("main"),
            &flagged,
            "fjo ci logs main --host other.example:3000 -R o/r",
        ),
        ("other.example:3000", None, &flagged, "fjo ci logs --host other.example:3000 -R o/r"),
        ("other.example:3000", Some("main"), &here, "fjo ci logs main --host other.example:3000"),
        (
            "other.example:3000",
            Some(url),
            &flagged,
            &*format!("fjo ci logs {url} --host other.example:3000"),
        ),
        // `--host` inside a checkout of another host: without it, the hint reaches the checkout's.
        ("other.example:3000", None, &hosted, "fjo ci logs --host other.example:3000 -R o/r"),
        (
            "h.example/forgejo",
            Some("main"),
            &flagged,
            "fjo ci logs main --host h.example/forgejo -R o/r",
        ),
    ] {
        let saved = forgejo_core::config::HostKey::parse(host).unwrap();
        let r = Resolved { host: saved, ..resolved(target) };
        assert_eq!(hint("logs", &r, globals, None), want, "{host} {target:?}");
        let out = rendered_on(
            view::verdict(&r, &views, repo_flag(&r, globals, FollowUp::Ci), None).unwrap_err(),
            &r,
        );
        assert!(out.contains(&format!("1. {want}  (")), "{target:?}:\n{out}");
    }
}

// ------------------------------------------------------------------------------- -R advice

fn rendered(err: &forgejo_core::error::Error) -> String {
    forgejo_core::error::render::render(err, forgejo_core::error::render::Color::Never)
}

/// `err` as the user sees it: named, as every failure is on its way out, with the instance `r`
/// ran against.
fn rendered_on(err: forgejo_core::error::Error, r: &Resolved) -> String {
    rendered(&err.on_instance(r.host.to_string()))
}

/// Bug this prevents: the `next:` line and the error under it naming two different commands —
/// `next: fjo ci logs` above `fjo ci logs -R o/r`, or `-R` pasted after a URL that already
/// names its repository. Both now follow [`repo_flag`].
#[test]
fn error_advice_carries_r_exactly_when_the_next_line_does() {
    let runs = [run(1, "ci.yml", "failure")];
    let views = red_views(&runs);
    let check = |target: Option<&str>, globals: &GlobalOpts, want: &str| {
        let r = resolved(target);
        let err =
            view::verdict(&r, &views, repo_flag(&r, globals, FollowUp::Ci), None).unwrap_err();
        let ErrorKind::CiFailed { repo, .. } = err.kind() else { panic!("{err:?}") };
        assert_eq!(repo.is_some(), want.contains(" -R "));
        let out = rendered_on(err, &r);
        let next = hint("logs", &r, globals, None);
        assert_eq!(next, want);
        assert!(out.contains(&format!("1. {want}  (")), "advice is not `{want}`:\n{out}");
    };
    let here = GlobalOpts::default();
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    // In a checkout, no -R: the repository comes from the checkout, where the command reruns.
    check(None, &here, "fjo ci logs --host git.example.org");
    check(Some("2626"), &here, "fjo ci logs 2626 --host git.example.org");
    // With -R, the advice keeps it.
    check(None, &flagged, "fjo ci logs --host git.example.org -R o/r");
    check(Some("main"), &flagged, "fjo ci logs main --host git.example.org -R o/r");
    // A URL names its repository; -R after it would be noise at best.
    let url = "https://git.example.org/o/r/pulls/7";
    check(Some(url), &flagged, &format!("fjo ci logs {url} --host git.example.org"));
    check(Some(url), &here, &format!("fjo ci logs {url} --host git.example.org"));
    // A scheme-relative URL names its repository too.
    let url = "//git.example.org/o/r/pulls/7";
    check(Some(url), &flagged, &format!("fjo ci logs {url} --host git.example.org"));
}

/// Bug this prevents: a hint naming a pull request typed as a URL with credentials in it as
/// `https://<redacted>@…?token=<redacted>`, a command that cannot run when pasted, and a branch
/// with shell metacharacters printed bare. The `next:` line and the error's advice both drop the
/// credentials and quote what a shell would split.
#[test]
fn hints_and_advice_are_pasteable() {
    let runs = [run(1, "ci.yml", "failure")];
    let views = red_views(&runs);
    let g = GlobalOpts::default();
    for (selector, want) in [
        (
            "https://<redacted>@h/o/r/pulls/7?token=<redacted>",
            "fjo ci logs https://h/o/r/pulls/7 --host git.example.org",
        ),
        (
            "https://<redacted>@h/o/r/pulls/7?token=<redacted>&tab=files",
            "fjo ci logs 'https://h/o/r/pulls/7?tab=files' --host git.example.org",
        ),
        ("//<redacted>@h/o/r/pulls/7", "fjo ci logs //h/o/r/pulls/7 --host git.example.org"),
        ("fix/$(rm -rf x)", "fjo ci logs 'fix/$(rm -rf x)' --host git.example.org"),
        ("it's", r"fjo ci logs 'it'\''s' --host git.example.org"),
    ] {
        let r = resolved(Some(selector));
        assert_eq!(hint("logs", &r, &g, None), want, "{selector}");
        let out = rendered_on(
            view::verdict(&r, &views, repo_flag(&r, &g, FollowUp::Ci), None).unwrap_err(),
            &r,
        );
        assert!(out.contains(&format!("1. {want}  (")), "{selector}:\n{out}");
        assert!(!out.contains("fjo ci rerun https://<redacted>"), "{out}");
    }
}

/// The same rule for pending.
#[test]
fn pending_advice_follows_the_same_r_rule() {
    let runs = [run(1, "ci.yml", "running")];
    let views = red_views(&runs);
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let here = GlobalOpts::default();
    let r = resolved(Some("main"));
    let out =
        rendered(&view::verdict(&r, &views, repo_flag(&r, &here, FollowUp::Ci), None).unwrap_err());
    assert!(out.contains("1. fjo ci watch main  ("), "{out}");
    let out = rendered(
        &view::verdict(&r, &views, repo_flag(&r, &flagged, FollowUp::Ci), None).unwrap_err(),
    );
    assert!(out.contains("1. fjo ci watch main --host git.example.org -R o/r  ("), "{out}");
}

/// Bug this prevents: `--job deploy` matching no job across two runs and answering "the run has
/// no jobs" or "the jobs are" as if one run had been searched. The hint says runs, and a
/// reporter with one line to spare keeps it: the jobs there are is the only useful detail.
#[tokio::test]
async fn a_job_missing_from_several_runs_says_runs_and_keeps_the_jobs_in_one_line() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    assert!(selected.len() > 1, "the case is about several runs");
    let api = testing::api(Arc::new(two_workflows()));
    let err = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("deploy".into())))
        .await
        .unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    let hint = err.ctx.hint.clone().unwrap_or_default();
    assert!(hint.starts_with("the jobs in the 2 runs searched are: "), "{hint}");
    assert!(!hint.contains("the run "), "{hint}");
    let line = forgejo_core::error::render::error_line(&err);
    assert!(line.starts_with("there is no job \"deploy\"; the jobs in the 2 runs"), "{line}");
    assert!(line.contains("release.yml / build (id 21)"), "{line}");
    let refusal = crate::args::Refusal::from(err);
    assert!(refusal.to_string().contains("release.yml / build (id 21)"), "{refusal}");
}

/// Bug this prevents: `fjo ci logs -R o/r`, or `fjo ci logs <pull request URL>`, naming
/// `fjo run view 8`, which run from anywhere but the checkout reads another repository's run 8 or
/// none. A run id names no repository, so the command carries `-R` whenever the user named one,
/// always with the host, as saved, in `--host`.
#[test]
fn logs_names_run_view_with_the_repository_it_was_given() {
    let runs = [run(8, "ci.yml", "cancelled")];
    let selected: Vec<&ActionRun> = runs.iter().collect();
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let plain = GlobalOpts::default();
    let hosted = GlobalOpts { host: Some("other.example:3000".into()), ..GlobalOpts::default() };
    let url = Some("https://h/o/r/pulls/1");
    for (target, globals, host, want) in [
        (None, &flagged, "git.example.org", "`fjo run view 8 --host git.example.org -R o/r`"),
        (None, &plain, "git.example.org", "`fjo run view 8 --host git.example.org`"),
        (None, &plain, "other.example:3000", "`fjo run view 8 --host other.example:3000`"),
        (url, &flagged, "git.example.org", "`fjo run view 8 --host git.example.org -R o/r`"),
        (url, &plain, "other.example:3000", "`fjo run view 8 --host other.example:3000 -R o/r`"),
        (None, &flagged, "h.example/forgejo", "`fjo run view 8 --host h.example/forgejo -R o/r`"),
        (None, &hosted, "other.example:3000", "`fjo run view 8 --host other.example:3000 -R o/r`"),
    ] {
        let host = forgejo_core::config::HostKey::parse(host).unwrap();
        let resolved = Resolved { host, ..resolved(target) };
        let repo = repo_flag(&resolved, globals, FollowUp::Run);
        let said = logs::nothing_to_print(&resolved, &selected, false, repo.as_ref());
        assert!(said.contains(want), "{target:?} {}: {said}", resolved.host);
    }
}

fn red_views(runs: &[ActionRun]) -> Vec<RunView<'_>> {
    runs.iter().map(RunView::bare).collect()
}

/// Bug this prevents: `fjo ci -W ci.yml` answering with `next: fjo ci logs`, and an error that
/// advises `fjo ci rerun`, for every workflow of the commit. The filter the runs were selected
/// with is part of the command that acts on the same runs.
#[test]
fn a_workflow_filter_is_carried_into_the_next_command_and_the_advice() {
    let runs = [run(1, "my ci.yml", "failure")];
    let views = red_views(&runs);
    let r = resolved(Some("main"));
    let want = "fjo ci logs main --host git.example.org -W 'my ci.yml'";
    assert_eq!(hint("logs", &r, &GlobalOpts::default(), Some("my ci.yml")), want);
    let out = rendered_on(view::verdict(&r, &views, None, Some("my ci.yml")).unwrap_err(), &r);
    assert!(out.contains(&format!("1. {want}  (")), "{out}");
}

/// Bug this prevents: `fjo ci` exiting 0 for a run whose status this build does not know, so a
/// script's "did it pass" heard yes for an answer nobody could read. It is not a pass: the run is
/// still pending as far as this build can tell, as it is under `run view --exit-status`.
#[test]
fn a_status_this_build_does_not_know_is_not_a_pass() {
    let runs = [run(1, "ci.yml", "success"), run(2, "odd.yml", "paused")];
    let views = red_views(&runs);
    let err = view::verdict(&resolved(None), &views, None, None).unwrap_err();
    assert_eq!(err.exit_code(), 8, "{err}");
}

/// Bug this prevents: a refused token, a missing permission or a dead connection on the first
/// rerun reported once per failed run, each request sent anyway against a server that had already
/// said no to all of them; and the reruns before such a failure forgotten, so no `next:` line
/// named the runs that were running again. Only the server refusing that one run moves the loop
/// on; anything else is the command's answer at once, with what was rerun still counted.
#[tokio::test]
async fn an_auth_failure_stops_the_reruns_and_keeps_the_ones_before_it() {
    for (status, exit) in [(401, 4), (403, 1), (500, 7)] {
        let build = job(11, "build", "failure");
        let fake = on(
            testing::transport(),
            "GET",
            &jobs_path(6442),
            Canned::json(200, jobs_body(std::slice::from_ref(&build))),
        );
        let fake = on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11",
            Canned::json(200, json!(build).to_string()),
        );
        let fake = on(fake, "POST", "/api/v1/repos/o/r/actions/jobs/11/rerun", testing::empty());
        let fake = Arc::new(on(
            fake,
            "GET",
            &jobs_path(6445),
            Canned::json(status, r#"{"message":"no"}"#),
        ));
        let runs = [
            run(6442, "ci.yml", "failure"),
            run(6445, "docs.yml", "failure"),
            run(6446, "lint.yml", "cancelled"),
        ];
        let selected: Vec<&ActionRun> = runs.iter().collect();
        let mut said = Vec::new();
        let reruns = rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| {
            said.push(l.to_owned())
        })
        .await;
        assert_eq!(
            said,
            [
                "reran build of ci.yml (run 6442)",
                "not tried: lint.yml (run 6446), which would fail the same way as docs.yml (run 6445)",
            ],
            "{status}"
        );
        assert_eq!(reruns.reran, 1, "{status}");
        assert!(testing::calls(&fake, "GET", &jobs_path(6446)).is_empty(), "{status}");
        let err =
            reruns.into_result(&resolved(None), None, None).expect_err("the second run's failure");
        assert_eq!(err.exit_code(), exit, "{status}: {err}");
        // The rerun before it is said, and so is what is left.
        let ErrorKind::PartlyDone { what, failed, retry, .. } = err.kind() else {
            panic!("{status}: {err:?}")
        };
        assert_eq!(what, "job build of run 6442 was rerun", "{status}");
        assert_eq!(failed[0].0, "rerun docs.yml (run 6445)", "{status}");
        assert!(retry[0].to_string().starts_with("fjo ci rerun "), "{status}: {retry:?}");
        let batch = err.ctx.batch.as_ref().expect("the runs not tried");
        assert_eq!(batch.not_tried, ["lint.yml (run 6446)"], "{status}");
    }
}

/// Bug this prevents: the answer to a run's first rerun lost, and only `fjo ci rerun` offered,
/// which leaves that run alone: the job rerun is waiting, so the run has not failed any more, and
/// its other failed jobs stay as they are.
#[tokio::test]
async fn a_lost_first_rerun_is_retried_in_its_own_run() {
    for (answer, exit) in [(Canned::lost(), 6), (Canned::json(502, "{}"), 7)] {
        let jobs = [job(11, "build", "failure"), job(12, "test", "failure")];
        let fake =
            on(testing::transport(), "GET", &jobs_path(6442), Canned::json(200, jobs_body(&jobs)));
        let now = Canned::json(200, json!(jobs[0]).to_string());
        let fake = on(fake, "GET", "/api/v1/repos/o/r/actions/jobs/11", now);
        let fake = on(fake, "POST", "/api/v1/repos/o/r/actions/jobs/11/rerun", answer);
        let run = run(6442, "ci.yml", "failure");
        let reruns = rerun_failed(&testing::api(Arc::new(fake)), &slug(), &[&run], |_| {}).await;
        let e = reruns.into_result(&resolved(None), None, None).expect_err("no answer");
        assert_eq!(e.exit_code(), exit, "{e:?}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("fjo run rerun 6442") && said.contains("--failed"), "{said}");
    }
}

// ------------------------------------------------------------------------- output contract

/// Every leaf, run whole: human (piped), `--json <fields>`, `--jq`, bare `--json`, the log text,
/// and the leaves that print no document.
#[test]
fn every_leaf_in_every_output_mode() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let fake =
        on(fake, "GET", "/api/v1/repos/o/r/actions/jobs/11/logs", Canned::text(200, "boom\n"));
    let fake = on(
        fake,
        "GET",
        "/api/v1/repos/o/r/actions/jobs/11",
        Canned::json(200, json!(job(11, "build", "failure")).to_string()),
    );
    let fake = on(fake, "POST", "/api/v1/repos/o/r/actions/jobs/11/rerun", testing::empty());
    let fake = Arc::new(fake);

    let argv: [&[&str]; 13] = [
        &["ci", SHA],
        &["ci", SHA, "--json", "id,status"],
        &["ci", "status", SHA, "--jq", ".[].id"],
        &["ci", "--json"],
        &["ci", SHA, "--workflow", "idle.yml", "--json", "id"],
        &["ci", "logs", SHA],
        &["ci", "logs", SHA, "--json"],
        &["ci", "logs", SHA, "--jq", "."],
        &["ci", "rerun", SHA],
        &["ci", "rerun", SHA, "--json", "id"],
        &["ci", "rerun", SHA, "--jq", "."],
        &["ci", "watch", SHA],
        &["ci", "watch", SHA, "--jq", ".[].id"],
    ];
    insta::assert_snapshot!(testing::output_report(&argv, &fake, testing::checkout));
}

/// Bug this prevents: `fjo ci logs` for a commit with no matching run leaving an earlier run's
/// logs in `--output`'s file, read by a script as this commit's.
#[test]
fn logs_with_no_run_replace_an_old_output_file() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let argv = ["ci", "logs", SHA, "--workflow", "idle.yml"];
    assert_eq!(testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout), "");
}

/// Bug this prevents: `fjo ci logs` for a commit where nothing failed leaving an earlier run's
/// logs in `--output`'s file, read by a script as this commit's.
#[test]
fn logs_with_nothing_failed_replace_an_old_output_file() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let argv = ["ci", "logs", SHA, "--workflow", "release.yml"];
    assert_eq!(testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout), "");
}

/// Bug this prevents: `fjo ci rerun` with no run to look at, or no run that failed, leaving an
/// earlier rerun's `next:` line in `--output`'s file.
#[test]
fn rerun_with_nothing_to_rerun_replaces_an_old_output_file() {
    for workflow in ["idle.yml", "release.yml"] {
        let runs = runs_body(&logs_runs());
        let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
        let argv = ["ci", "rerun", SHA, "--workflow", workflow];
        assert_eq!(
            testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout),
            "",
            "{workflow}"
        );
    }
}

/// Bug this prevents: `fjo ci rerun` saying "no run failed" and exiting 0 for a run that failed
/// before any of its jobs did, or whose failed jobs were rerun and failed again meanwhile. A run
/// that is no longer failed is being rerun, and that is not a failure.
#[tokio::test]
async fn a_failed_run_with_no_failed_job_is_not_a_success() {
    for (now, code) in [("failure", 1), ("cancelled", 1), ("running", 0), ("success", 0)] {
        let runs = [run(6442, "ci.yml", "failure")];
        let listed = runs_body(&runs);
        let jobs = Canned::json(200, jobs_body(&[job(11, "build", "success")]));
        let fake = on_fn(testing::transport(), "GET", RUNS, move |c| testing::paged(c, &listed));
        let fake = on(fake, "GET", &jobs_path(6442), jobs);
        let again = Canned::json(200, json!(run(6442, "ci.yml", now)).to_string());
        let fake = on(fake, "GET", &format!("{RUNS}/6442"), again);
        let fake = Arc::new(fake);

        let selected = select(&runs, false, None);
        let mut said = Vec::new();
        let api = testing::api(fake.clone());
        rerun_failed(&api, &slug(), &selected, |l| said.push(l.to_owned())).await;
        // A failure is the command's answer; a run that is going again is only said.
        assert_eq!(said.len(), usize::from(code == 0), "{now}: {said:?}");
        assert!(
            said.iter().all(|line| line.starts_with("ci.yml (run 6442) was rerun")),
            "{said:?}"
        );

        let result = tokio::task::spawn_blocking(move || {
            testing::run_argv(&["ci", "rerun", SHA], fake, testing::checkout)
        });
        let exit = result.await.unwrap().map_or_else(
            |e| {
                let said = rendered(&e).split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(said.contains("run 6442 ended in"), "{said}");
                assert!(said.contains("`fjo run rerun 6442 --host forge.test -R o/r`"), "{said}");
                e.exit_code()
            },
            |()| 0,
        );
        assert_eq!(exit, code, "{now}");
    }
}

/// Bug this prevents: `fjo ci rerun`, with one run refused by the server and nowhere to print the
/// `next:` line, saying "the command itself succeeded". The refusal is the answer.
#[test]
fn a_refused_rerun_is_the_answer_even_when_nothing_can_be_printed() {
    if !std::path::Path::new("/dev/full").exists() {
        return;
    }
    let runs = runs_body(&[run(6442, "ci.yml", "failure"), run(6445, "docs.yml", "failure")]);
    let build = job(11, "build", "failure");
    let fake = on_fn(testing::transport(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let jobs = Canned::json(200, jobs_body(std::slice::from_ref(&build)));
    let fake = on(fake, "GET", &jobs_path(6442), jobs);
    let one = Canned::json(200, json!(build).to_string());
    let fake = on(fake, "GET", "/api/v1/repos/o/r/actions/jobs/11", one);
    let fake = on(fake, "POST", "/api/v1/repos/o/r/actions/jobs/11/rerun", testing::empty());
    let refused = Canned::json(409, r#"{"message":"workflow is disabled"}"#);
    let fake = Arc::new(on(fake, "GET", &jobs_path(6445), refused));

    let argv = ["ci", "rerun", SHA, "--output", "/dev/full"];
    let e = testing::run_argv(&argv, Arc::clone(&fake), testing::checkout).unwrap_err();
    let said = forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
    assert_eq!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/actions/jobs/11/rerun").len(), 1);
    assert!(said.contains("workflow is disabled"), "{said}");
    assert!(!said.contains("succeeded"), "{said}");
}

/// Two runs refused are reported as the target executor reports several failed targets: exit 1,
/// naming each run and why, out of how many were tried. One refusal stays its own error.
#[tokio::test]
async fn several_refused_reruns_are_targets_failed() {
    let fake = Arc::new(with_failed_jobs(&[
        (6442, 11, disabled()),
        (6445, 21, disabled()),
        (6446, 31, testing::empty()),
    ]));
    let runs = [
        run(6442, "ci.yml", "failure"),
        run(6445, "lint.yml", "failure"),
        run(6446, "docs.yml", "failure"),
    ];
    let selected: Vec<&ActionRun> = runs.iter().collect();
    let reruns = rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |_| {}).await;
    assert_eq!(reruns.reran, 1);
    let err = reruns.into_result(&resolved(None), None, None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { failed, total, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(*total, 3);
    let named: Vec<&str> = failed.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(named, ["ci.yml (run 6442)", "lint.yml (run 6445)"]);

    let only = rerun_failed(&testing::api(fake), &slug(), &selected[..1], |_| {}).await;
    let err = only.into_result(&resolved(None), None, None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    assert!(rendered(&err).contains("ci.yml (run 6442)"), "one is named as well: {err:?}");
}

/// Bug this prevents: the retry for several refused reruns naming the runs' labels
/// (`ci.yml (run 6442)`) as if `fjo ci rerun` took them, unquoted. The retry is `fjo ci rerun`
/// for the same target and workflow filter, which reruns whatever is still failed; refusals that
/// share an exit class keep it (`TargetsFailed`'s own tests pin the rule).
#[tokio::test]
async fn several_refused_reruns_retry_the_rerun_for_the_same_target() {
    let fake = Arc::new(with_failed_jobs(&[(6442, 11, disabled()), (6445, 21, disabled())]));
    let runs = [run(6442, "ci.yml", "failure"), run(6445, "lint.yml", "failure")];
    let selected: Vec<&ActionRun> = runs.iter().collect();
    let reruns = rerun_failed(&testing::api(fake), &slug(), &selected, |_| {}).await;
    let err = reruns.into_result(&resolved(Some("main")), None, Some("ci.yml")).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { retry, .. } = err.kind() else { panic!("{err:?}") };
    let retry = retry.as_ref().map(ToString::to_string).unwrap_or_default();
    assert!(retry.starts_with("fjo ci rerun main "), "{retry}");
    for flag in ["--host git.example.org", "ci.yml"] {
        assert!(retry.contains(flag), "{retry}");
    }
    let text = rendered(&err);
    assert!(text.contains(&format!("1. {retry}")), "{text}");
    assert!(!text.contains("1. ci.yml"), "{text}");
    // The retry reruns whatever is still failed for the target, not only the runs named.
    assert!(!text.contains("only these"), "{text}");
}
