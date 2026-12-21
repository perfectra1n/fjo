//! The global foundations, end to end through the real binary: `--dry-run`, `--csv`,
//! `FJO_ERROR_FORMAT`, `--no-input`, `--cwd`, `--page` and the environment fallbacks.
//!
//! No test here reaches a server. The ones that need a host name `https://127.0.0.1:9`, a port
//! nothing listens on: a dry run must never connect for a write, and the fallbacks are proven by
//! the error naming the host they selected.

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

/// An empty configuration, with every variable that could select a host or token removed —
/// including the last-resort names, which would otherwise leak a developer's (or a Forgejo
/// Actions runner's) setup into the test.
fn cmd(dir: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("fjo").expect("the fjo binary is built for its own tests");
    c.env("FJO_CONFIG_DIR", dir).env("FJO_CREDENTIAL_STORE", "env");
    for var in [
        "FJO_HOST",
        "FORGEJO_HOST",
        "FJ_FALLBACK_HOST",
        "FORGEJO_SERVER_URL",
        "FORGEJO_ACTIONS",
        "FJO_TOKEN",
        "FORGEJO_TOKEN",
        "FJO_REPO",
        "FORGEJO_REPO",
        "FJO_USER",
        "FORGEJO_USER",
        "FJO_ERROR_FORMAT",
        "XDG_CONFIG_HOME",
        "NO_COLOR",
        "CLICOLOR_FORCE",
    ] {
        c.env_remove(var);
    }
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

const NOWHERE: &str = "https://127.0.0.1:9";

/// The promise `--dry-run` makes, at the process boundary: a write to a host that does not
/// exist exits 0 with the request on stdout, because nothing tried to connect.
#[test]
fn a_dry_run_write_prints_the_request_and_never_connects() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "a-token-that-must-not-appear")
        .args(["api", "-X", "POST", "repos/o/r/labels", "-f", "name=bug", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("Dry run: would send POST https://127.0.0.1:9/api/v1/repos/o/r/labels"))
        .stdout(contains("\"name\": \"bug\""))
        .stdout(contains("a-token-that-must-not-appear").not());
}

/// Bug this prevents: a bare `--json` under `--dry-run` being answered as field discovery (or,
/// on `fjo api`, refused) instead of asking for the report as JSON.
#[test]
fn a_bare_json_under_a_dry_run_is_the_json_report() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("the JSON report");
    assert_eq!(v["requests"][0]["method"], "DELETE");
}

/// Bug this prevents: a read under `--dry-run --json` printing its human output, because the
/// bare `--json` was taken as a request for a report a read never produces.
#[test]
fn a_read_under_a_dry_run_keeps_its_bare_json() {
    let dir = tmp();
    let plain = cmd(dir.path()).args(["issue", "list", "--json"]).output().expect("runs");
    let dry =
        cmd(dir.path()).args(["issue", "list", "--json", "--dry-run"]).output().expect("runs");
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    assert!(!plain.stdout.is_empty());
    assert_eq!(plain.stdout, dry.stdout, "the same field list");
}

/// Bug this prevents: `--output FILE` ignored by a dry run, its report printed on stdout while
/// the file the user named stayed empty.
#[test]
fn a_dry_run_report_honours_output() {
    let dir = tmp();
    let file = dir.path().join("report.json");
    std::fs::write(&file, "stale").unwrap();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json", "--output"])
        .arg(&file)
        .assert()
        .success()
        .stdout("");
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).expect("the JSON report");
    assert_eq!(v["requests"][0]["method"], "DELETE");
}

#[test]
fn a_dry_run_report_is_json_with_jq() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--jq", ".requests[0].method"])
        .assert()
        .success()
        .stdout("DELETE\n");
}

/// Bug this prevents: a dry run whose report could not be written exiting 0, as though the
/// preview had been shown.
#[test]
fn a_dry_run_report_that_cannot_be_written_is_a_failure() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args([
            "api",
            "-X",
            "DELETE",
            "repos/o/r",
            "--dry-run",
            "--jq",
            ".requests[0].method | error",
        ])
        .assert()
        .failure()
        .code(predicates::ord::ne(0));
}

#[test]
fn a_dry_run_refuses_what_it_cannot_withhold() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "set", "editor", "vi", "--dry-run"])
        .assert()
        .code(2)
        .stderr(contains("--dry-run cannot preview `fjo config set`"));
    assert!(!dir.path().join("config.toml").exists(), "nothing was written");
}

#[test]
fn bare_csv_lists_the_same_fields_as_bare_json() {
    let dir = tmp();
    let json = cmd(dir.path()).args(["issue", "list", "--json"]).output().expect("runs");
    let csv = cmd(dir.path()).args(["issue", "list", "--csv"]).output().expect("runs");
    assert!(json.status.success() && csv.status.success());
    assert!(!json.stdout.is_empty());
    assert_eq!(json.stdout, csv.stdout);
}

#[test]
fn csv_cannot_be_combined_with_another_output_format() {
    let dir = tmp();
    cmd(dir.path())
        .args(["issue", "list", "--csv", "number", "--jq", "."])
        .assert()
        .code(2)
        .stderr(contains("--csv cannot be combined"));
    cmd(dir.path())
        .args(["issue", "list", "--csv", "nosuchfield"])
        .assert()
        .code(2)
        .stderr(contains("nosuchfield"));
}

/// Bug this prevents: a refusal of `--csv` telling the user to change their `--json`.
#[test]
fn a_csv_refusal_names_csv() {
    let dir = tmp();
    for argv in [&["api", "user", "--csv"][..], &["wiki", "view", "Home", "--csv"]] {
        cmd(dir.path())
            .args(argv)
            .assert()
            .code(2)
            .stderr(contains("--csv"))
            .stderr(contains("--json").not());
    }
}

/// The contract a program parses: one JSON line on stderr, the usual exit code, stdout clean.
#[test]
fn fjo_error_format_json_reports_one_line_on_stderr() {
    let dir = tmp();
    let out = cmd(dir.path())
        .env("FJO_ERROR_FORMAT", "json")
        .args(["api", "user"])
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(4), "no host configured is an auth-class failure");
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stderr).expect("one JSON document");
    assert_eq!(v["error"]["code"], 4);
    assert_eq!(v["error"]["kind"], "authentication");

    // clap's own refusals take the same shape.
    let out = cmd(dir.path())
        .env("FJO_ERROR_FORMAT", "json")
        .args(["nosuchcommand"])
        .output()
        .expect("runs");
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stderr).expect("JSON");
    assert_eq!(v["error"]["kind"], "usage");
}

#[test]
fn an_unknown_error_format_is_a_usage_error() {
    let dir = tmp();
    cmd(dir.path()).env("FJO_ERROR_FORMAT", "yaml").arg("--version").assert().success();
    // The real failure (no host is set up: 4) is still reported, after a note on the variable.
    cmd(dir.path())
        .env("FJO_ERROR_FORMAT", "yaml")
        .args(["api", "user"])
        .assert()
        .code(4)
        .stderr(contains("FJO_ERROR_FORMAT"))
        .stderr(contains("no Forgejo host"));
    // A dry run that withheld its write printed no failure, so the variable never mattered.
    cmd(dir.path())
        .env("FJO_ERROR_FORMAT", "yaml")
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run"])
        .assert()
        .success();
}

/// `FJ_FALLBACK_HOST` names the host, and inside Forgejo Actions so does `FORGEJO_SERVER_URL`:
/// the connection failure naming 127.0.0.1 is the proof the variable was used.
#[test]
fn the_last_resort_variables_select_the_host() {
    let dir = tmp();
    for (var, value, actions) in
        [("FJ_FALLBACK_HOST", NOWHERE, false), ("FORGEJO_SERVER_URL", NOWHERE, true)]
    {
        let mut c = cmd(dir.path());
        c.env(var, value).env("FORGEJO_TOKEN", "t");
        if actions {
            c.env("FORGEJO_ACTIONS", "true");
        }
        c.args(["api", "version"]).assert().code(6).stderr(contains("127.0.0.1"));
    }
    // The other direction: they are a last resort, so a host hosts.toml already names wins
    // over them, where FORGEJO_HOST would win over hosts.toml.
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"127.0.0.2:9\"\n\n[[hosts]]\nname = \"127.0.0.2:9\"\nurl = \"http://127.0.0.2:9\"\n",
    )
    .expect("write hosts.toml");
    for (var, actions) in [("FJ_FALLBACK_HOST", false), ("FORGEJO_SERVER_URL", true)] {
        let mut c = cmd(dir.path());
        c.env(var, NOWHERE).env("FORGEJO_TOKEN", "t");
        if actions {
            c.env("FORGEJO_ACTIONS", "true");
        }
        c.args(["api", "version"])
            .assert()
            .code(6)
            .stderr(contains("127.0.0.2"))
            .stderr(contains("127.0.0.1").not());
    }
    cmd(dir.path())
        .env("FORGEJO_HOST", NOWHERE)
        .env("FORGEJO_TOKEN", "t")
        .args(["api", "version"])
        .assert()
        .stderr(contains("127.0.0.1"));
    std::fs::remove_file(dir.path().join("hosts.toml")).expect("remove hosts.toml");

    // Outside Actions, FORGEJO_SERVER_URL is not trusted.
    cmd(dir.path())
        .env("FORGEJO_SERVER_URL", NOWHERE)
        .env("FORGEJO_TOKEN", "t")
        .args(["api", "version"])
        .assert()
        .stderr(contains("127.0.0.1").not());
}

#[test]
fn cwd_must_be_a_directory_and_page_must_be_a_page() {
    let dir = tmp();
    cmd(dir.path()).args(["--cwd", "/no/such/dir", "repo", "view"]).assert().code(2);
    cmd(dir.path()).args(["label", "list", "--page", "0"]).assert().code(2);
    cmd(dir.path())
        .args(["pr", "view", "1", "--page", "2"])
        .assert()
        .code(2)
        .stderr(contains("does not take --page"));
}

#[test]
fn no_input_refuses_an_explicit_editor() {
    let dir = tmp();
    cmd(dir.path())
        .args(["issue", "comment", "4", "-e", "--no-input"])
        .assert()
        .code(2)
        .stderr(contains("--no-input cannot be combined with --editor"));
}

// ------------------------------------------------------------------------------------------------
// The JSON report owns stdout, against a stub instance that answers the reads.

/// A loopback instance answering `GET path` with fixed JSON, and 404 for anything else. Only reads
/// reach it in these tests: a dry run sends no write.
fn stub(routes: &[(&'static str, &'static str)]) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let routes: Vec<(&str, &str)> = routes.to_vec();
    // Detached: every test is its own process under nextest, and the thread dies with it.
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(clone) = stream.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let target = head.split_whitespace().nth(1).unwrap_or("/");
            let path = target.split('?').next().unwrap_or("/");
            let (status, body) = routes
                .iter()
                .find(|(p, _)| *p == path)
                .map_or((404, r#"{"message":"not found"}"#), |(_, b)| (200, *b));
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// Bug this prevents: a dry run of a write with `--json` putting the command's own output — or
/// nothing at all — on stdout, so `… --dry-run --json | jq` broke depending on the server's
/// state. Stdout is the report and only the report, empty when nothing would be sent.
#[test]
fn the_json_report_is_all_of_stdout_even_when_nothing_is_withheld() {
    let host = stub(&[(
        "/api/v1/repos/o/r/issues/4",
        r#"{"number":4,"title":"t","state":"open","pin_order":3,"html_url":"https://x/o/r/issues/4"}"#,
    )]);
    let dir = tmp();
    let out = cmd(dir.path())
        .env("FJO_HOST", &host)
        .env("FJO_TOKEN", "t")
        .args(["issue", "pin", "4", "-R", "o/r", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("only the report");
    assert_eq!(v, serde_json::json!({"dry_run": true, "requests": [], "stopped_at_write": false}));

    // A broken --jq on that empty report fails: it always runs.
    cmd(dir.path())
        .env("FJO_HOST", &host)
        .env("FJO_TOKEN", "t")
        .args(["issue", "pin", "4", "-R", "o/r", "--dry-run", "--jq", ".bad["])
        .assert()
        .failure();
}

/// Bug this prevents: `notification list --mark-read --dry-run --json` printing the listing as
/// JSON (or a table) and no report, because the read was classified by its name alone. The table
/// goes to stderr; stdout is the report with one PATCH per listed thread.
#[test]
fn a_read_made_a_write_by_its_flag_reports_its_writes() {
    let host = stub(&[(
        "/api/v1/notifications",
        r#"[{"id":1,"unread":true,"pinned":false,"subject":{"title":"one","type":"Issue"}},
            {"id":2,"unread":true,"pinned":false,"subject":{"title":"two","type":"Issue"}}]"#,
    )]);
    let dir = tmp();
    let out = cmd(dir.path())
        .env("FJO_HOST", &host)
        .env("FJO_TOKEN", "t")
        // `--limit 2`: the stub has no pagination, so without it the same page repeats.
        .args(["notification", "list", "--mark-read", "--limit", "2", "--dry-run", "--json"])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("only the report");
    let methods: Vec<&str> =
        v["requests"].as_array().unwrap().iter().filter_map(|r| r["method"].as_str()).collect();
    assert_eq!(methods, ["PATCH", "PATCH"], "{v}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("two"), "the listing went to stderr");
}

/// Bug this prevents: a dry run that failed before reaching any write printing the empty JSON
/// report, which reads as "nothing to do". The error decides the exit code, stdout stays empty,
/// and the report's `--jq` is not run on a report that was never produced.
#[test]
fn a_dry_run_that_failed_prints_no_json_report() {
    let host = stub(&[]);
    let dir = tmp();
    for filter in [&["--json"][..], &["--jq", ".bad["]] {
        let out = cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .args(["issue", "pin", "4", "-R", "o/r", "--dry-run"])
            .args(filter)
            .output()
            .expect("runs");
        assert!(!out.status.success(), "{filter:?}");
        assert!(out.stdout.is_empty(), "{filter:?}: {}", String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("error"), "{filter:?}: {stderr}");
        assert!(!stderr.contains("warning:"), "{filter:?}: no report, no report failure: {stderr}");
    }
}

/// Bug this prevents: a global flag's value taken for the command word, because the lists of
/// value-taking flags that alias expansion and layer-2 peeking keep had no `--cwd`: `fjo --cwd
/// DIR <alias>` then tried to run DIR, and `fjo --cwd DIR raw …` never reached layer 2.
#[test]
fn a_global_value_before_the_command_word_is_skipped_by_aliases_and_raw() {
    let dir = tmp();
    let cwd = dir.path().to_string_lossy().into_owned();
    cmd(dir.path()).args(["alias", "set", "ls", "config list"]).assert().success();
    cmd(dir.path()).args(["--cwd", &cwd, "ls"]).assert().success().stdout(contains("prompt"));
    cmd(dir.path()).args(["--page", "2", "ls"]).assert().code(2).stderr(contains("--page"));
    for words in [
        &["--cwd", cwd.as_str(), "raw", "repo", "get", "--help"][..],
        &["raw", "--cwd", cwd.as_str(), "repo", "get", "--help"],
    ] {
        cmd(dir.path())
            .args(words)
            .assert()
            .success()
            .stdout(contains("GET /repos/{owner}/{repo}"));
    }
}

/// Bug this prevents: `FJO_PROMPT_DISABLED` stopping every prompt but still opening an editor,
/// though the docs say it does what `--no-input` does.
#[test]
fn fjo_prompt_disabled_refuses_an_editor_like_no_input() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .env("FJO_PROMPT_DISABLED", "1")
        .args(["git-hook", "edit", "update", "-e", "-R", "o/r"])
        .assert()
        .code(2)
        .stderr(contains("an editor cannot be opened").and(contains("FJO_PROMPT_DISABLED")));
}

/// A loopback port that counts the connections made to it and answers none: proof that a
/// command sent nothing.
fn counting_host() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let host = format!("http://{}", listener.local_addr().expect("an address"));
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(stream);
        }
    });
    (host, seen)
}

/// Bug this prevents: `fjo web POST … --csv` (or a broken `--jq`) sending the write and only
/// then failing on the output flags, so the change was made and the command exited 2. Every
/// output flag is checked before anything is sent.
#[test]
fn a_bad_output_flag_on_a_web_write_sends_nothing() {
    let (host, seen) = counting_host();
    let dir = tmp();
    for (flags, said) in [
        (&["--csv"][..], "name the columns"),
        (&["--jq", ".bad["], "invalid --jq expression"),
        (&["-t", "{{"], "invalid --template syntax"),
    ] {
        cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .env("FJO_WEB_SESSION", "not-a-session")
            .args(["web", "POST", "o/r/projects/3/12/move", "-f", "a=b"])
            .args(flags)
            .assert()
            .code(2)
            .stderr(contains(said));
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// The same rule for the porcelain that prints what it wrote: `project` checks its output flags
/// before building anything, so a bare `--csv` on a board move sends nothing.
#[test]
fn a_bare_csv_on_a_project_write_sends_nothing() {
    let (host, seen) = counting_host();
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_HOST", &host)
        .env("FJO_TOKEN", "t")
        .args(["project", "close", "3", "-R", "o/r", "--csv"])
        .assert()
        .code(2)
        .stderr(contains("name the columns"));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// Bug this prevents: `fjo issue close 4 --dry-run --json nubmer` succeeding, because the dry
/// run takes the field list for its report before the command could reject the typo — while the
/// same line without `--dry-run` failed. The list is checked first, in both modes.
#[test]
fn a_mistyped_field_fails_with_and_without_a_dry_run() {
    let dir = tmp();
    for dry in [true, false] {
        let mut c = cmd(dir.path());
        c.env("FJO_HOST", NOWHERE)
            .env("FJO_TOKEN", "t")
            .args(["issue", "close", "4", "-R", "o/r", "--json", "nubmer"]);
        if dry {
            c.arg("--dry-run");
        }
        c.assert().code(2).stderr(contains("nubmer"));
    }
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["api", "-X", "DELETE", "repos/o/r", "--dry-run", "--json", "a,,b"])
        .assert()
        .code(2)
        .stderr(contains("empty name"));
}
