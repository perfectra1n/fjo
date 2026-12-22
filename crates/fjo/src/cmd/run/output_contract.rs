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
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7/jobs", Canned::json(200, JOBS));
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
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/artifacts", t::one_page(ARTIFACTS));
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
