//! The global foundations, end to end through the real binary: `--dry-run`, `--csv`,
//! `FJO_ERROR_FORMAT`, `--no-input`, `--cwd`, `--page` and the environment fallbacks.
//!
//! No test here reaches a server. The ones that need a host name `https://127.0.0.1:9`, a port
//! nothing listens on: a dry run must never connect for a write, and the fallbacks are proven by
//! the error naming the host they selected.

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

mod common;
use common::kept_in;

/// An empty configuration, with every variable that could select a host or token removed —
/// including the last-resort names, which would otherwise leak a developer's (or a Forgejo
/// Actions runner's) setup into the test.
fn cmd(dir: &std::path::Path) -> Command {
    let mut c = Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("FJO_CONFIG_DIR", dir).env("FJO_CREDENTIAL_STORE", "env").envs(kept_in(dir));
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
    // The other direction: FJ_FALLBACK_HOST is a last resort, so a host hosts.toml already names
    // wins over it, where FORGEJO_HOST would win over hosts.toml. (A job's own instance is no
    // last resort for the job's token: see `a_jobs_token_stays_on_the_jobs_instance`.)
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"127.0.0.2:9\"\n\n[[hosts]]\nname = \"127.0.0.2:9\"\nurl = \"http://127.0.0.2:9\"\n",
    )
    .expect("write hosts.toml");
    cmd(dir.path())
        .env("FJ_FALLBACK_HOST", NOWHERE)
        .env("FORGEJO_TOKEN", "t")
        .args(["api", "version"])
        .assert()
        .code(6)
        .stderr(contains("127.0.0.2"))
        .stderr(contains("127.0.0.1").not());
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

/// `cmd` as a Forgejo Actions job sees it, on the instance at `server`.
fn job(dir: &std::path::Path, server: &str) -> Command {
    let mut c = cmd(dir);
    c.env("FORGEJO_ACTIONS", "true")
        .env("FORGEJO_SERVER_URL", server)
        .env("FORGEJO_TOKEN", "job-t");
    c
}

/// Two configured hosts, nothing stored for either; the first is active.
fn two_hosts(dir: &std::path::Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        "active = \"active.test\"\n\n[[hosts]]\nname = \"active.test\"\nurl = \"https://active.test\"\n\
         \n[[hosts]]\nname = \"other.test\"\nurl = \"https://other.test\"\n",
    )
    .expect("write hosts.toml");
}

/// Bug this prevents: a job's token sent to whatever host a self-hosted runner's `hosts.toml` has
/// active, or to the host a checked-out mirror came from.
#[test]
fn a_jobs_token_stays_on_the_jobs_instance() {
    let dir = tmp();
    two_hosts(dir.path());
    let checkout = tmp();
    let write = ["api", "-X", "DELETE", "repos/o/r", "--dry-run"];
    let sends = |mut c: Command, url: &str| {
        c.current_dir(checkout.path()).args(write).assert().success().stdout(contains(url));
    };
    sends(job(dir.path(), "https://ci.test"), "https://ci.test/api/v1/");
    let mut both = job(dir.path(), "https://ci.test");
    both.env("FJ_FALLBACK_HOST", "https://fallback.test");
    sends(both, "https://ci.test/api/v1/");
    let mut named = job(dir.path(), "https://ci.test");
    named.env("FORGEJO_HOST", "other.test");
    sends(named, "https://other.test/api/v1/");

    let git = |args: &[&str]| {
        let done = fjo_testenv::git().current_dir(checkout.path()).args(args).output();
        assert!(done.expect("git runs").status.success());
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "https://other.test/o/r.git"]);
    job(dir.path(), "https://ci.test")
        .current_dir(checkout.path())
        .args(write)
        .assert()
        .code(2)
        .stderr(contains("other.test").and(contains("ci.test")).and(contains("--host")));
    let mut named = job(dir.path(), "https://ci.test");
    named.args(["--host", "other.test"]);
    sends(named, "https://other.test/api/v1/");
}

/// What git's credential protocol answers for `url`.
fn credential(mut c: Command, protocol: &str, host: &str) -> String {
    let out = c
        .args(["auth", "git-credential", "get"])
        .write_stdin(format!("protocol={protocol}\nhost={host}\n\n"))
        .output()
        .expect("runs");
    assert!(out.status.success(), "a helper never fails");
    String::from_utf8(out.stdout).expect("UTF-8")
}

/// The auth commands agree on the host the environment names. Bug this prevents: `auth setup-git`
/// configuring git for a job's instance and the helper it installs then answering nothing, while
/// `auth token` said nobody was logged in — or, the other way, the helper handing the
/// environment's token to every host a submodule points at.
#[test]
fn the_auth_commands_serve_the_environments_token_for_its_own_host_only() {
    let empty = tmp();
    let named = |var: &str, value: &str| {
        let mut c = cmd(empty.path());
        c.env(var, value).env("FORGEJO_TOKEN", "job-t");
        c
    };
    for (what, env) in [
        ("a job", &(|| job(empty.path(), "https://ci.test")) as &dyn Fn() -> Command),
        ("FORGEJO_HOST", &|| named("FORGEJO_HOST", "https://ci.test")),
        ("FJ_FALLBACK_HOST", &|| named("FJ_FALLBACK_HOST", "https://ci.test")),
    ] {
        let answer = credential(env(), "https", "ci.test");
        assert!(answer.contains("password=job-t\n"), "{what}: {answer:?}");
        assert!(answer.contains("username="), "{what}: git needs a name: {answer:?}");
        assert_eq!(credential(env(), "https", "evil.test"), "", "{what}");
        assert_eq!(credential(env(), "http", "ci.test"), "", "{what}: not in the clear");

        env().args(["auth", "token"]).assert().success().stdout("job-t");
        env()
            .args(["auth", "setup-git", "--dry-run"])
            .assert()
            .success()
            .stdout(contains("credential.https://ci.test.helper"));
    }

    // Configured hosts get nothing the environment did not mean for them, active or not.
    let configured = tmp();
    two_hosts(configured.path());
    let token_only = || {
        let mut c = cmd(configured.path());
        c.env("FORGEJO_TOKEN", "job-t");
        c
    };
    for host in ["active.test", "other.test"] {
        assert_eq!(credential(token_only(), "https", host), "", "{host}");
        assert_eq!(credential(job(configured.path(), "https://ci.test"), "https", host), "");
    }
    let mut c = token_only();
    c.env("FORGEJO_HOST", "other.test");
    assert!(credential(c, "https", "other.test").contains("password=job-t"));
}

/// Bug this prevents: `auth status` in a job saying no host is set up, when every other command
/// works — and, on a runner with hosts of its own, trying the job's token on each of them.
#[test]
fn auth_status_reports_the_environments_host() {
    let base = stub(&[("/api/v1/user", r#"{"id":1,"login":"ci-bot","is_admin":false}"#)]);
    let dir = tmp();
    let status = |dir: &std::path::Path| {
        let out = job(dir, &base)
            .args([
                "auth",
                "status",
                "--json",
                "host,url,login,active_host,authenticated,token_source",
            ])
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("JSON")
    };
    let v = status(dir.path());
    assert_eq!(v.as_array().map(Vec::len), Some(1), "{v}");
    let row = &v[0];
    assert_eq!(row["url"], base.as_str());
    assert_eq!(row["login"], "ci-bot", "the server says whose token it is");
    assert_eq!((&row["authenticated"], &row["active_host"]), (&true.into(), &true.into()));
    assert_eq!(row["token_source"], "$FORGEJO_TOKEN");
    job(dir.path(), &base)
        .args(["auth", "status"])
        .assert()
        .success()
        .stdout(contains("account ci-bot").and(contains("Token kept in: $FORGEJO_TOKEN")));

    // The active host's address answers, so `authenticated` there would mean the token was sent.
    let other = stub(&[("/api/v1/user", r#"{"id":1,"login":"leaked","is_admin":false}"#)]);
    let name = other.trim_start_matches("http://");
    std::fs::write(
        dir.path().join("hosts.toml"),
        format!("active = \"{name}\"\n\n[[hosts]]\nname = \"{name}\"\nurl = \"{other}\"\n"),
    )
    .expect("write hosts.toml");
    let v = status(dir.path());
    for row in v.as_array().expect("rows") {
        assert_eq!(row["authenticated"] == true, row["url"] == base.as_str(), "{v}");
        assert_eq!(row["active_host"] == true, row["url"] == base.as_str(), "{v}");
    }
}

/// Bug this prevents: a token stored for `https://host` handed to git for an `http://` remote, for
/// another port, or for a path that only looks like the instance's:
/// three ways of getting git to send it somewhere fjo never would.
#[test]
fn a_stored_token_is_for_its_own_scheme_port_and_path() {
    let dir = tmp();
    let host = |name: &str, url: &str, token: &str| {
        format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"me\"\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"{token}\"\n"
        )
    };
    let hosts = host("tls.test", "https://tls.test", "tls-t")
        + &host("plain.test", "http://plain.test", "plain-t")
        + &host("sub.test/forgejo", "https://sub.test/forgejo", "sub-t");
    std::fs::write(dir.path().join("hosts.toml"), hosts).expect("write hosts.toml");
    let answer = |request: &str| {
        let out = cmd(dir.path())
            .env("FJO_CREDENTIAL_STORE", "file")
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("{request}\n\n"))
            .output()
            .expect("runs");
        assert!(out.status.success(), "a helper never fails");
        let said = String::from_utf8(out.stdout).expect("UTF-8");
        said.lines().find_map(|l| l.strip_prefix("password=")).map(str::to_owned)
    };
    for (request, token) in [
        ("protocol=https\nhost=tls.test", Some("tls-t")),
        ("protocol=https\nhost=tls.test:443", Some("tls-t")),
        ("protocol=https\nhost=tls.test:80", None),
        ("protocol=http\nhost=tls.test", None),
        ("protocol=http\nhost=tls.test:443", None),
        ("host=tls.test", None),
        ("protocol=http\nhost=plain.test:80", Some("plain-t")),
        ("protocol=http\nhost=plain.test:443", None),
        ("protocol=https\nhost=plain.test", None),
        ("protocol=https\nhost=sub.test\npath=forgejo/o/r.git", Some("sub-t")),
        ("protocol=https\nhost=sub.test\npath=forgejo/../other/o/r.git", None),
        ("protocol=https\nhost=sub.test\npath=forgejo/%2E%2e/other/o/r.git", None),
        ("protocol=https\nhost=sub.test\npath=other/o/r.git", None),
        // `host` is a host and a port. One with a path in it names an instance git did not.
        ("protocol=https\nhost=sub.test/forgejo", None),
        ("protocol=https\nhost=tls.test/", None),
        ("protocol=https\nhost=tls.test?.evil.test", None),
        ("protocol=https\nhost=tls.test#.evil.test", None),
        ("protocol=https\nhost=evil.test@tls.test", None),
        ("protocol=https\nhost=tls.test\\.evil.test", None),
        // An instance fjo does not know, below one it does.
        ("protocol=https\nhost=tls.test\npath=o/r.git", Some("tls-t")),
        ("protocol=https\nhost=tls.test\npath=o/r.git/info/lfs", Some("tls-t")),
        ("protocol=https\nhost=tls.test\npath=forgejo/o/r.git", None),
    ] {
        assert_eq!(answer(request).as_deref(), token, "{request}");
    }
}

/// Bug this prevents: of two instances behind one address, the one at the root answering for the
/// other. git leaves the path out unless `setup-git` asked for it, on the root one as well.
#[test]
fn instances_that_share_an_address_are_told_apart_by_the_path_or_not_at_all() {
    let dir = tmp();
    let host = |name: &str, token: &str| {
        format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"https://{name}\"\nactive_login = \"me\"\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = \"{token}\"\n"
        )
    };
    let hosts = host("h.test", "root-t") + &host("h.test/f1", "f1-t") + &host("one.test", "one-t");
    std::fs::write(dir.path().join("hosts.toml"), hosts).expect("write hosts.toml");
    let fjo = || {
        let mut c = cmd(dir.path());
        c.env("FJO_CREDENTIAL_STORE", "file");
        c
    };
    let without = fjo()
        .args(["auth", "git-credential", "get"])
        .write_stdin("protocol=https\nhost=h.test\n\n")
        .output()
        .expect("runs");
    assert!(without.status.success() && without.stdout.is_empty(), "{without:?}");
    let said = String::from_utf8_lossy(&without.stderr).into_owned();
    let hint = said.lines().filter(|l| l.contains("setup-git"));
    assert_eq!(hint.count(), 1, "{said}");

    // git itself, configured in either order, asks in a way that is answered.
    for order in [["h.test", "h.test/f1"], ["h.test/f1", "h.test"], ["h.test/f1", "h.test/f1"]] {
        let home = tmp();
        let config = home.path().join("gitconfig");
        for host in order {
            fjo()
                .env("GIT_CONFIG_GLOBAL", &config)
                .args(["auth", "setup-git", "--host", host])
                .assert()
                .success();
        }
        for (path, token) in [("o/r.git", "root-t"), ("f1/o/r.git", "f1-t")] {
            let mut git = Command::from_std(fjo_testenv::git());
            git.env("GIT_CONFIG_GLOBAL", &config).env("GIT_CONFIG_NOSYSTEM", "1");
            git.env("GIT_TERMINAL_PROMPT", "0").env("FJO_CONFIG_DIR", dir.path());
            git.env("FJO_CREDENTIAL_STORE", "file").current_dir(home.path());
            let out = git
                .args(["credential", "fill"])
                .write_stdin(format!("url=https://h.test/{path}\n\n"))
                .output()
                .expect("git runs");
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            // The root's own helper is only there once it was set up.
            let set_up = path.starts_with("f1") || order.contains(&"h.test");
            let answered = said.contains(&format!("password={token}\n"));
            assert_eq!(answered, set_up, "{order:?} {path}: {out:?}");
        }
    }
    // One instance on an address needs no path.
    fjo()
        .args(["auth", "setup-git", "--host", "one.test", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("useHttpPath").not());
}

/// Bug this prevents: a typo in `FJ_FALLBACK_HOST` silently leaving no host at all.
#[test]
fn an_invalid_fallback_host_is_warned_about_and_skipped() {
    let dir = tmp();
    job(dir.path(), "https://ci.test")
        .env_remove("FORGEJO_ACTIONS")
        .env("FJ_FALLBACK_HOST", "https://")
        .args(["auth", "token"])
        .assert()
        .failure()
        .stderr(contains("ignoring FJ_FALLBACK_HOST"));
    // Reached past the typo: in a job with no token for it to adopt, `hosts.toml` knows the host.
    let two = tmp();
    two_hosts(two.path());
    let text = std::fs::read_to_string(two.path().join("hosts.toml")).unwrap();
    std::fs::write(two.path().join("hosts.toml"), text.replace("active = \"active.test\"\n", ""))
        .unwrap();
    job(two.path(), "https://other.test")
        .env_remove("FORGEJO_TOKEN")
        .env("FJ_FALLBACK_HOST", "https://")
        .args(["api", "-X", "DELETE", "x", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("ignoring FJ_FALLBACK_HOST").count(1))
        .stdout(contains("https://other.test/api/v1/x"));
}

/// Bug this prevents: `fjo raw --dry-run -R unknown.test/o/r` previewing a request to the active
/// host, when the real command refuses.
#[test]
fn a_raw_dry_run_refuses_a_repository_on_an_unknown_host() {
    let dir = tmp();
    two_hosts(dir.path());
    let raw = ["raw", "repo", "delete", "-R"];
    for extra in [&["--dry-run"][..], &[]] {
        cmd(dir.path())
            .args(raw)
            .arg("unknown.test/o/r")
            .args(extra)
            .assert()
            .code(4)
            .stdout("")
            .stderr(contains("unknown.test"));
    }
    cmd(dir.path())
        .args(raw)
        .args(["other.test/o/r", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("https://other.test/api/v1/repos/o/r"));
    // The two hosts have to agree.
    cmd(dir.path())
        .args(raw)
        .args(["other.test/o/r", "--host", "active.test", "--dry-run"])
        .assert()
        .code(2);
    // With nothing set up there is still a preview; only the host is missing.
    cmd(tmp().path())
        .args(raw)
        .args(["o/r", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("DELETE").and(contains("repos/o/r")));
}

/// Bug this prevents: `auth login --web --no-input` opening a browser and waiting two minutes for
/// a click nobody is there to make.
#[test]
fn a_browser_login_is_refused_when_nobody_may_be_asked() {
    cmd(tmp().path())
        .args(["auth", "login", "--host", NOWHERE, "--web", "--no-input"])
        .assert()
        .code(2)
        .stderr(contains("--with-token").and(contains("browser")));
}

/// Bug this prevents: `fjo repo clone --no-input` hanging on git's `Username for …:`, which git
/// asks on /dev/tty whatever its stdin is. A stand-in `git` records what it was told.
#[cfg(unix)]
#[test]
fn git_may_not_ask_when_fjo_may_not() {
    let host = stub(&[(
        "/api/v1/repos/o/r",
        r#"{"id":1,"name":"r","full_name":"o/r","owner":{"login":"o"},"default_branch":"main",
            "clone_url":"https://git.test/o/r.git","ssh_url":"git@git.test:o/r.git"}"#,
    )]);
    let bin = tmp();
    let log = bin.path().join("log");
    // Written by a child process: a script this one had open for writing could still be open in
    // some other test's child when it is run ("Text file busy").
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$1 prompt=$GIT_TERMINAL_PROMPT askpass=${{GIT_ASKPASS-unset}}\" >> '{}'\nexit 1\n",
        log.display()
    );
    let mut write = Command::from_std(fjo_testenv::command("sh"));
    write.args(["-c", "cat > \"$0\" && chmod +x \"$0\""]).arg(bin.path().join("git"));
    write.write_stdin(script).assert().success();
    let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default());

    let told = |config: &str, env: &[(&str, &str)], flags: &[&str]| {
        let dir = tmp();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let _ = std::fs::remove_file(&log);
        let mut c = cmd(dir.path());
        c.env("PATH", &path).env("FJO_HOST", &host).env("FJO_TOKEN", "t");
        c.env_remove("GIT_TERMINAL_PROMPT").env("GIT_ASKPASS", "my-askpass");
        c.envs(env.iter().copied()).env_remove(if env.is_empty() {
            "FJO_PROMPT_DISABLED"
        } else {
            "_"
        });
        c.args(["repo", "clone", "o/r"]).args(flags).assert().failure();
        let log = std::fs::read_to_string(&log).unwrap();
        log.lines().find(|l| l.starts_with("clone")).map(str::to_owned).unwrap_or(log)
    };
    let silent = "clone prompt=0 askpass=";
    assert_eq!(told("", &[], &["--no-input"]), silent);
    assert_eq!(told("", &[("FJO_PROMPT_DISABLED", "1")], &[]), silent);
    assert_eq!(told("prompt = \"disabled\"\n", &[], &[]), silent);
    assert_eq!(told("", &[], &[]), "clone prompt= askpass=my-askpass", "git may ask by default");
}

/// Bug this prevents: secrets in a withheld request's query printed because only the body's
/// fields were masked. `-f` beside `--input` goes to the query.
#[test]
fn a_dry_run_masks_secrets_in_the_query() {
    let dir = tmp();
    let body = dir.path().join("b.json");
    std::fs::write(&body, "{}").unwrap();
    let body = body.to_str().unwrap();
    for args in [
        &[
            "api",
            "-X",
            "POST",
            "x",
            "--input",
            body,
            "-f",
            "password=LEAK",
            "-f",
            "auth_token=LEAK",
        ][..],
        &["api", "-X", "DELETE", "x?secret=LEAK&password=LEAK&api_key=LEAK"],
        &["web", "POST", "o/r?password=LEAK"],
    ] {
        cmd(dir.path())
            .env("FJO_HOST", NOWHERE)
            .env("FJO_TOKEN", "t")
            .args(args)
            .arg("--dry-run")
            .assert()
            .success()
            .stdout(contains("password=<redacted>").and(contains("LEAK").not()));
    }
}

/// Bug this prevents: a dry run sending a `GET` that Forgejo answers by replacing the token
/// runners register with.
#[test]
fn a_dry_run_withholds_a_get_that_writes() {
    let dir = tmp();
    for args in [
        &["api", "admin/runners/registration-token"][..],
        &["api", "repos/o/r/actions/runners/registration-token/?x=1"],
        &["web", "GET", "o/r/settings/actions/runners/reset_registration_token"],
        &["raw", "admin", "get-registration-token"],
    ] {
        cmd(dir.path())
            .env("FJO_HOST", NOWHERE)
            .env("FJO_TOKEN", "t")
            .args(args)
            .arg("--dry-run")
            .assert()
            .success()
            .stdout(contains("would send GET").and(contains("registration")));
    }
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

/// What an unknown path is answered with; the message is as untrusted as any other text.
const NOT_FOUND: &str = r#"{"message":"not\u001b[2J\u009b found"}"#;

/// The body of a route that takes the request and closes the connection without an answer.
const LOST: &str = "(lost)";

/// A loopback instance answering a path with fixed JSON, and 404 for anything else. A route is
/// `/path`, or `METHOD /path` for one that answers a method differently.
fn stub<B: AsRef<[u8]> + Copy + Send + 'static>(routes: &[(&'static str, B)]) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let routes: Vec<(&str, B)> = routes.to_vec();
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
            let exact = format!("{} {path}", head.split(' ').next().unwrap_or("GET"));
            let (status, body) = routes
                .iter()
                .find(|(p, _)| *p == exact)
                .or_else(|| routes.iter().find(|(p, _)| *p == path))
                .map_or((404, NOT_FOUND.as_bytes()), |(_, b)| (200, b.as_ref()));
            if body == LOST.as_bytes() {
                continue;
            }
            let kind = if path.contains("/raw/") { "text/plain" } else { "application/json" };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: {kind}\r\n\
                 Link: <http://{path}?page=1>; rel=\"first\"\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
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
    let host = stub::<&str>(&[]);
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
    let page_2 = ["--page", "2", "-L", "1", "ls", "--jq", "length"];
    cmd(dir.path()).args(page_2).assert().success().stdout("1\n");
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

/// The two lists that ask no server take the same flags as the ones that do.
#[test]
fn the_local_lists_take_the_flags_of_every_list() {
    let dir = tmp();
    for n in 1..=5 {
        let (name, to) = (format!("a{n}"), "issue list");
        cmd(dir.path()).args(["alias", "set", &name, to]).assert().success();
    }
    let keys = |args: &[&str], jq: &str| -> Vec<String> {
        let out = cmd(dir.path()).args(args).args(["--jq", jq]).output().expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
    };
    for (list, jq) in [("alias", ".[].name"), ("config", ".[].key")] {
        let all = keys(&[list, "list"], jq);
        assert!(all.len() >= 5, "{all:?}");
        assert_eq!(keys(&[list, "list", "--paginate"], jq), all);
        assert_eq!(keys(&[list, "list", "-L", "2"], jq), all[..2]);
        assert_eq!(keys(&[list, "list", "--page", "2", "--limit", "2"], jq), all[2..4]);
    }
}

/// Bug this prevents: a list asked for a page past its end printing the header of a table that has
/// no rows there. Every list says which page is empty, and prints nothing.
#[test]
fn a_page_past_the_end_prints_no_header() {
    const PR: &str = r#"{"id":50,"number":5,"title":"t","state":"open","user":{"login":"a"},"head":{"ref":"f","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#;
    const ISSUE: &str = r#"{"id":50,"number":5,"title":"t","state":"open"}"#;
    let host = stub(&[
        ("/api/v1/repos/o/r", r#"{"id":1,"name":"r","full_name":"o/r","owner":{"login":"o"}}"#),
        ("/api/v1/repos/o/r/pulls", "[]"),
        ("/api/v1/repos/o/r/pulls/5", PR),
        ("/api/v1/repos/o/r/pulls/5/files", "[]"),
        ("/api/v1/repos/o/r/issues", "[]"),
        ("/api/v1/repos/o/r/issues/5", ISSUE),
        ("/api/v1/repos/o/r/issues/5/dependencies", "[]"),
        ("/api/v1/repos/o/r/issues/5/blocks", "[]"),
        ("/api/v1/repos/o/r/labels", "[]"),
        ("/api/v1/repos/o/r/milestones", "[]"),
        ("/api/v1/repos/o/r/releases", "[]"),
        ("/api/v1/repos/o/r/topics", r#"{"topics":[]}"#),
        ("/api/v1/user/repos", "[]"),
    ]);
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "a", "issue list"]).assert().success();
    for list in [
        &["alias", "list"][..],
        &["config", "list"],
        &["repo", "list"],
        &["pr", "list", "-R", "o/r"],
        &["pr", "files", "5", "-R", "o/r"],
        &["issue", "list", "-R", "o/r"],
        &["issue", "depends", "list", "5", "-R", "o/r"],
        &["label", "list", "-R", "o/r"],
        &["milestone", "list", "-R", "o/r"],
        &["release", "list", "-R", "o/r"],
        &["topic", "list", "-R", "o/r"],
    ] {
        cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .env("FJO_FORCE_TTY", "100")
            .args(list)
            .args(["--page", "9"])
            .assert()
            .success()
            .stdout("")
            .stderr(contains("page 9 is empty"));
    }
}

/// Bug this prevents: `webhook list --output FILE` (and every command built the same way)
/// printing to stdout and leaving FILE alone, and a failed one emptying FILE.
#[test]
fn output_names_the_file_a_list_is_written_to_and_a_failure_keeps_it() {
    let dir = tmp();
    let file = dir.path().join("out");
    std::fs::write(&file, "yesterday").expect("a file");
    let path = file.to_string_lossy().into_owned();
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["--max-retries", "0", "webhook", "list", "-R", "o/r", "--output", &path])
        .assert()
        .failure();
    assert_eq!(std::fs::read_to_string(&file).expect("still there"), "yesterday");

    let host = stub(&[("/api/v1/repos/o/r/hooks", "[]")]);
    cmd(dir.path())
        .env("FJO_HOST", host)
        .env("FJO_TOKEN", "t")
        .args(["webhook", "list", "-R", "o/r", "--json", "id", "--output", &path])
        .assert()
        .success()
        .stdout("");
    assert_eq!(std::fs::read_to_string(&file).expect("written"), "[]\n");
}

/// Every kind of command that prints: a table, a view, a URL after a write, a confirmation, a
/// list of `--json` field names, a page, a layer-2 answer. What it would say on stdout is what
/// `--output` puts in the file, and stdout is then empty.
#[test]
fn whatever_a_command_prints_goes_to_the_file_output_names() {
    let pr = r#"{"id":7,"number":7,"title":"change","state":"open","merged":false,
        "html_url":"https://x/o/r/pulls/7","url":"u","user":{"login":"ada"},
        "head":{"ref":"topic","label":"topic","sha":"abc"},"base":{"ref":"main","label":"main"}}"#;
    let prs: &str = format!("[{pr}]").leak();
    let repo = r#"{"id":1,"name":"r","full_name":"o/r","owner":{"login":"o"},"description":"d",
        "html_url":"https://x/o/r","default_branch":"main","private":false}"#;
    let repos: &str = format!("[{repo}]").leak();
    let host = stub(&[
        ("/api/v1/repos/o/r", repo),
        ("/api/v1/repos/o/r/pulls", prs),
        ("POST /api/v1/repos/o/r/pulls", pr),
        ("/api/v1/repos/o/r/pulls/7", pr),
        ("/api/v1/repos/o/r/pulls/7/files", r#"[{"filename":"a.rs","status":"added"}]"#),
        ("/api/v1/repos/o/r/issues/7", pr),
        ("/api/v1/repos/o/r/issues/7/comments", r#"{"id":1,"html_url":"https://x/c/1"}"#),
        ("/api/v1/user/repos", repos),
        ("/api/v1/user", r#"{"id":1,"login":"ada"}"#),
        ("/api/v1/orgs/o/repos", repo),
        ("/o/r/labels", r#"{"page":1}"#),
    ]);
    let commands: &[&[&str]] = &[
        &["pr", "list", "-R", "o/r", "-L", "1"],
        &["pr", "files", "7", "-R", "o/r", "-L", "1"],
        &["pr", "view", "7", "-R", "o/r"],
        &["pr", "comment", "7", "-R", "o/r", "-b", "hello"],
        &[
            "pr", "create", "-R", "o/r", "--title", "t", "--body", "b", "--head", "x", "--base",
            "main",
        ],
        &["pr", "list", "--json"],
        &["pr", "files", "7", "--json"],
        &["issue", "list", "--json"],
        &["repo", "list", "-L", "1"],
        &["repo", "view", "o/r"],
        &["repo", "create", "o/r", "--private"],
        &["web", "GET", "/o/r/labels"],
        &["browse", "-R", "o/r", "--no-browser"],
        &["raw", "search", "hook"],
        &["raw", "repo", "get", "o", "r"],
    ];
    let dir = tmp();
    let name = host.trim_start_matches("http://");
    std::fs::write(
        dir.path().join("hosts.toml"),
        format!(
            "active = \"{name}\"\n\n[[hosts]]\nname = \"{name}\"\nurl = \"{host}\"\n\
             active_login = \"ada\"\n\n[[hosts.logins]]\nuser = \"ada\"\n"
        ),
    )
    .expect("write hosts.toml");
    let session = r#"{"v":1,"kind":"web-session","user":"ada","remember":"r","session":"s",
        "remember_expires_at":"2126-10-22T08:00:00Z"}"#;
    let run = |args: &[&str]| {
        let out = cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .env("FJO_WEB_SESSION", session)
            .args(args)
            .output()
            .expect("runs");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?}: {stderr}");
        String::from_utf8(out.stdout).expect("UTF-8")
    };
    let file = dir.path().join("out");
    let path = file.to_str().expect("a UTF-8 path");
    let mut wrong = Vec::new();
    for args in commands {
        let printed = run(args);
        assert_ne!(printed, "", "{args:?} prints something");
        std::fs::write(&file, "yesterday").expect("a file");
        let left = run(&[args, &["--output", path][..]].concat());
        let written = std::fs::read_to_string(&file).expect("the file");
        if !left.is_empty() || written != printed {
            wrong.push(format!("{args:?}: stdout {left:?}, file {written:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What a hostile author would put in a title: a screen clear, a window title, a C1 control, a
/// carriage return, a hidden style, a colour and a link.
const HOSTILE: &str = "x\\u001b[2J\\u001b]0;owned\\u0007\\u009b2J\\ry\\u001b[8mhid\\u001b[31mred\
                       \\u001b]8;;http://e\\u001b\\\\z";

/// Whether a terminal shown `text` would act on it, other than by changing a colour: a title may
/// still colour itself where fjo's own colours are in the same stream, up to the end of its cell
/// or line.
fn acts_on(text: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| c.is_control() && !matches!(c, '\n' | '\t')) {
        let style = rest[at..].strip_prefix("\u{1b}[").and_then(|r| r.split_once('m'));
        match style {
            Some((n, after)) if n != "8" && n.split(';').all(|n| n.parse::<u8>().is_ok()) => {
                rest = after;
            }
            _ => return true,
        }
    }
    false
}

/// Every kind of view, given text that a terminal would act on, shows it instead. In a pipe the
/// bytes are the server's.
#[test]
fn no_view_sends_the_servers_escapes_to_a_terminal() {
    let leak = |s: String| -> &'static str { s.replace("HOSTILE", HOSTILE).leak() };
    let user = r#"{"id":1,"login":"HOSTILE","full_name":"HOSTILE"}"#;
    let issue = format!(
        r##"{{"id":7,"number":7,"title":"HOSTILE","body":"HOSTILE\n# HOSTILE\n- HOSTILE","state":"open",
        "html_url":"https://x/HOSTILE","user":{user},"labels":[{{"id":1,"name":"HOSTILE","color":"00ff00"}}],
        "milestone":{{"id":1,"title":"HOSTILE"}},"assignees":[{user}],
        "head":{{"ref":"HOSTILE","label":"HOSTILE","sha":"abc"}},"base":{{"ref":"HOSTILE","label":"HOSTILE"}}}}"##
    );
    let repo = format!(
        r#"{{"id":1,"name":"r","full_name":"HOSTILE","owner":{user},"description":"HOSTILE",
        "html_url":"https://x/HOSTILE","default_branch":"HOSTILE","website":"HOSTILE"}}"#
    );
    let release = format!(
        r#"{{"id":1,"tag_name":"HOSTILE","name":"HOSTILE","body":"HOSTILE","author":{user},
        "html_url":"HOSTILE","assets":[{{"id":1,"name":"HOSTILE"}}]}}"#
    );
    let comments = format!(r#"[{{"id":1,"body":"HOSTILE","user":{user}}}]"#);
    let package = format!(
        r#"{{"id":1,"name":"HOSTILE","version":"HOSTILE","type":"HOSTILE","owner":{user},"creator":{user}}}"#
    );
    // The same text with the escapes undone, as a body that is not JSON.
    let raw: String = serde_json::from_str(&format!("\"{HOSTILE}\"")).expect("a JSON string");
    let raw: &'static str = format!("{raw}\nmore\n").leak();
    let host = stub(&[
        ("/api/v1/repos/o/r", leak(repo.clone())),
        ("/api/v1/repos/o/r/raw/README.md", raw),
        ("/api/v1/repos/o/r/pulls/7", leak(issue.clone())),
        ("/api/v1/repos/o/r/pulls/7/files", r#"[{"filename":"a\u001b[2J.rs","status":"added"}]"#),
        ("/api/v1/repos/o/r/issues/7", leak(issue.clone())),
        ("/api/v1/repos/o/r/issues/7/comments", leak(comments)),
        ("/api/v1/repos/o/r/releases/latest", leak(release)),
        ("/api/v1/packages/o/generic/p/1", leak(package)),
        ("/api/v1/repos/o/r/issues", leak(format!("[{issue}]"))),
        ("/api/v1/user/repos", leak(format!("[{repo}]"))),
        ("/api/v1/gitignore/templates/x", leak(r#"{"message":"HOSTILE"}"#.to_owned())),
    ]);
    let dir = tmp();
    let run = |args: &[&str], tty: bool| {
        let mut c = cmd(dir.path());
        c.env("FJO_HOST", &host).env("FJO_TOKEN", "t").env("FORCE_HYPERLINK", "1").args(args);
        if tty {
            c.env("FJO_FORCE_TTY", "200").env("PAGER", "cat");
        }
        let out = c.output().expect("runs");
        let text = |b: Vec<u8>| String::from_utf8(b).expect("UTF-8");
        (text(out.stdout), text(out.stderr), out.status.success())
    };
    let views: &[&[&str]] = &[
        &["pr", "view", "7", "-R", "o/r", "--comments"],
        &["issue", "view", "7", "-R", "o/r", "--comments"],
        &["issue", "list", "-R", "o/r", "-L", "1"],
        &["issue", "list", "-R", "o/r", "-L", "1", "--template", "{{range .}}{{.title}}{{end}}"],
        &["repo", "view", "o/r"],
        &["repo", "list", "-L", "1"],
        &["repo", "edit", "o/r", "--description", "d"],
        &["release", "view", "-R", "o/r"],
        &["package", "view", "p", "1", "--type", "generic", "--owner", "o"],
        &["api", "repos/o/r/raw/README.md"],
        &["api", "-i", "repos/o/r/raw/README.md"],
        &["api", "repos/o/r"],
        &["raw", "repo", "get-raw-file", "o", "r", "README.md"],
    ];
    let mut wrong = Vec::new();
    for args in views {
        let (out, err, _) = run(args, true);
        if !(out.contains("owned") || err.contains("owned")) {
            wrong.push(format!("{args:?} shows none of it: {out:?} {err}"));
        }
        // Text laid out as prose, or printed as it came, does not even keep its colour.
        let prose =
            matches!(args, ["pr" | "issue" | "repo" | "release", "view", ..] | ["api" | "raw", ..]);
        for text in [out, err] {
            if acts_on(&text) || (prose && text.contains("\u{1b}[31m")) {
                wrong.push(format!("{args:?}: {text:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));

    // An error quotes the server too.
    let (_, err, ok) = run(&["repo", "view", "o/none"], true);
    assert!(!ok && !acts_on(&err), "{err:?}");
    // Unless that is what was asked for.
    let (out, ..) =
        run(&["pr", "files", "7", "-L", "1", "-R", "o/r", "--allow-escape-sequences"], true);
    assert!(out.contains("a\u{1b}[2J.rs"), "{out:?}");
    // And a pipe has the body as it came.
    let (out, ..) = run(&["api", "repos/o/r/raw/README.md"], false);
    assert_eq!(out, raw);
}

/// Bug this prevents: `fjo pr diff | git apply` failing, or changing the file's text, because the
/// diff was decoded and its lone carriage returns were spelled out on the way.
#[test]
fn a_piped_diff_is_the_bytes_the_server_sent() {
    const DIFF: &[u8] = b"diff --git a/f b/f\n@@ -1 +1 @@\n-caf\xe9\rold\r\n+caf\xc3\xa9\x1b[2J\n";
    let host = stub::<&[u8]>(&[
        ("/api/v1/repos/o/r/pulls/7", br#"{"id":7,"number":7,"title":"t","state":"open"}"#),
        ("/api/v1/repos/o/r/pulls/7.diff", DIFF),
        ("/api/v1/repos/o/r/pulls/7.patch", DIFF),
    ]);
    let dir = tmp();
    let run = |args: &[&str], tty: bool| {
        let mut c = cmd(dir.path());
        c.env("FJO_HOST", &host).env("FJO_TOKEN", "t").args(["pr", "diff", "7", "-R", "o/r"]);
        if tty {
            c.env("FJO_FORCE_TTY", "80");
        }
        let out = c.args(args).output().expect("runs");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let file = dir.path().join("out");
    let path = file.to_str().expect("a UTF-8 path");
    assert_eq!(run(&[], false), DIFF);
    assert_eq!(run(&["--patch"], false), DIFF);
    for tty in [false, true] {
        assert_eq!(run(&["--output", path], tty), b"");
        assert_eq!(std::fs::read(&file).expect("the file"), DIFF, "from a terminal: {tty}");
    }
    assert_eq!(run(&["--allow-escape-sequences", "--color", "never"], true), DIFF);

    // On a terminal, or coloured for one, it is made safe to look at.
    let shown = "-caf\u{fffd}^Mold\r\n+caf\u{e9}^[[2J\n";
    let text = String::from_utf8(run(&["--color", "never"], true)).expect("UTF-8");
    assert!(text.ends_with(shown), "{text:?}");
    let text = String::from_utf8(run(&["--color", "always"], false)).expect("UTF-8");
    assert!(text.contains("^[[2J") && text.contains("^Mold") && text.contains("\u{1b}[32m+"));
}

/// An instance that, like Forgejo since 17.0.4, takes an SSH key only with a password, and what it
/// was asked: `METHOD path scheme` (`none`, `token`, or a Basic header as sent).
fn password_only_host() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = asked.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Ok(clone) = stream.try_clone() else { continue };
            let mut reader = BufReader::new(clone);
            let (mut request, mut auth, mut length) = (String::new(), String::new(), 0);
            let _ = reader.read_line(&mut request);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                match line.split_once(':') {
                    Some((name, v)) if name.eq_ignore_ascii_case("authorization") => {
                        auth = v.trim().to_owned();
                    }
                    Some((name, v)) if name.eq_ignore_ascii_case("content-length") => {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    _ => {}
                }
            }
            let _ = reader.read_exact(&mut vec![0; length]);
            let target = request.rsplit_once(' ').map_or("", |(t, _)| t).to_owned();
            let auth = match auth.split_once(' ') {
                None => "none".to_owned(),
                Some(("Basic", _)) => auth,
                Some(_) => "token".to_owned(),
            };
            let (status, body) = match (target.as_str(), auth.as_str()) {
                ("GET /api/v1/user", _) => (200, r#"{"id":1,"login":"me"}"#),
                ("POST /api/v1/user/keys", "token") => (401, r#"{"message":"unauthorized"}"#),
                ("POST /api/v1/user/keys", _) => (201, r#"{"id":7,"title":"laptop"}"#),
                _ => (404, NOT_FOUND),
            };
            if let Ok(mut log) = log.lock() {
                log.push(format!("{target} {auth}"));
            }
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, asked)
}

/// Bug this prevents: `FJO_CREDENTIAL_STORE=file` with a token in the environment, and nothing
/// stored for the host, sending requests with no token at all.
#[test]
fn an_environment_token_is_sent_whichever_store_is_chosen() {
    for store in ["env", "file"] {
        let dir = tmp();
        let (host, asked) = password_only_host();
        cmd(dir.path())
            .env("FJO_CREDENTIAL_STORE", store)
            .env("FJO_HOST", host)
            .env("FJO_TOKEN", "t")
            .args(["api", "user"])
            .assert()
            .success();
        let asked = asked.lock().expect("the log");
        assert!(asked.contains(&"GET /api/v1/user token".to_owned()), "{store}: {asked:?}");
    }
}

/// Bug this prevents: the password `user ssh-key add` falls back to being asked for by a dry run,
/// which sends nothing it could authenticate, or on a terminal by `--no-input`.
#[test]
fn adding_an_ssh_key_with_a_password_honours_dry_run_and_no_input() {
    let dir = tmp();
    let key = dir.path().join("id.pub");
    std::fs::write(&key, "ssh-ed25519 AAAAC3Nz me@laptop\n").expect("a key file");
    let key = key.to_string_lossy().into_owned();
    let run = |flags: &[&str], file: &str, stdin: &str| {
        let (host, asked) = password_only_host();
        let out = cmd(dir.path())
            .env("FJO_HOST", host)
            .env("FJO_TOKEN", "t")
            .args(["user", "ssh-key", "add", file, "--title", "laptop"])
            .args(flags)
            .write_stdin(stdin)
            .output()
            .expect("runs");
        let posts: Vec<String> = asked
            .lock()
            .expect("the log")
            .iter()
            .filter_map(|r| r.strip_prefix("POST /api/v1/user/keys ").map(str::to_owned))
            .collect();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr), posts)
    };

    let (code, stdout, stderr, posts) = run(&["--dry-run"], &key, "");
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("Dry run: would send POST") && stdout.contains("/user/keys"),
        "{stdout}"
    );
    assert!(!stderr.contains("password"), "{stderr}");
    assert!(posts.is_empty(), "{posts:?}");

    // Nothing to ask and nothing piped: refused, without a request that has an empty password.
    let (code, _, stderr, posts) = run(&["--no-input"], &key, "");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("me's password") && stderr.contains("pipe it in"), "{stderr}");
    assert_eq!(posts, ["token"]);

    // A pipe is not a prompt. `me:pw` in base64.
    let (code, _, stderr, posts) = run(&["--no-input"], &key, "pw\n");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(posts, ["token", "Basic bWU6cHc="]);

    // The pipe already carried the key, so it cannot carry the password.
    let (code, _, stderr, posts) = run(&["--no-input"], "-", "ssh-ed25519 AAAAC3Nz me@laptop\n");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("stdin already carried the key"), "{stderr}");
    assert_eq!(posts, ["token"]);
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

/// Bug this prevents: `fjo raw repo delete o r --jq .` deleting and printing nothing. An operation
/// that answers with no JSON refuses the output flags before it is sent, as does the search.
#[test]
fn an_output_flag_on_a_raw_operation_without_json_sends_nothing() {
    let (host, seen) = counting_host();
    let dir = tmp();
    for (words, answer) in [
        (&["raw", "repo", "delete", "o", "r"][..], "answers with nothing, not JSON"),
        (&["raw", "repo", "get-archive", "o", "r", "main.zip"], "answers with a byte stream"),
        (&["raw", "misc", "render-markdown"], "answers with HTML, not JSON"),
        (&["raw", "search", "delete"], "`raw search` prints"),
    ] {
        for flags in [&["--json"][..], &["--json", "id"], &["--jq", "."], &["-t", "x"]] {
            cmd(dir.path())
                .env("FJO_HOST", &host)
                .env("FJO_TOKEN", "t")
                .args(words)
                .args(flags)
                .write_stdin("{}")
                .assert()
                .code(2)
                .stderr(contains(answer).and(contains("; drop --")));
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
}

/// Bug this prevents: `fjo issue create --output /no/such/dir/x` creating the issue, exiting 1 and
/// never printing its address. A file that could not be written is refused before anything is
/// sent, by every layer, and the check leaves no file behind.
#[test]
fn an_output_that_cannot_be_written_is_refused_before_anything_is_sent() {
    let (host, seen) = counting_host();
    let dir = tmp();
    let file = dir.path().join("file");
    std::fs::write(&file, "yesterday").expect("a file");
    let mut bad = vec![
        dir.path().to_path_buf(),
        dir.path().join("missing").join("out"),
        dir.path().join("missing").join(""),
        dir.path().join("missing/."),
        dir.path().join("missing/.."),
        file.join("out"),
    ];
    #[cfg(unix)]
    let to_nothing = {
        let links = dir.path().join("links");
        std::fs::create_dir(&links).expect("a directory");
        let link = |name: &str, target: &str| {
            let at = links.join(name);
            std::os::unix::fs::symlink(target, &at).expect("a symlink");
            at
        };
        bad.extend([
            link("nowhere", "../missing/out"),
            link("dotted", "../missing/."),
            link("through", "nowhere"),
            link("round", "about"),
            link("about", "round"),
        ]);
        link("relative", "../made");
        link("chained", "relative")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).expect("a directory");
        std::fs::write(locked.join("old"), "").expect("a file");
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        };
        mode(&locked.join("old"), 0o444);
        mode(&locked, 0o555);
        // Root writes there all the same.
        if std::fs::write(locked.join("probe"), "").is_err() {
            bad.extend([locked.join("new"), locked.join("old")]);
            let link = dir.path().join("to-locked");
            std::os::unix::fs::symlink("locked/new", &link).expect("a symlink");
            bad.push(link);
        }
    }
    let create = ["issue", "create", "-R", "o/r", "--title", "t", "--body", "b"];
    let api = ["api", "repos/o/r/issues", "-f", "title=t"];
    let raw = ["raw", "repo", "delete", "o", "r"];
    for path in &bad {
        for words in [&create[..], &api, &raw] {
            cmd(dir.path())
                .env("FJO_HOST", &host)
                .env("FJO_TOKEN", "t")
                .args(words)
                .arg("--output")
                .arg(path)
                .assert()
                .code(2)
                .stderr(contains(format!("cannot write --output {}: ", path.display())));
        }
    }
    // Or it stays when the rest of the directory is removed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let writable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.path().join("locked"), writable).expect("chmod");
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");

    // One that could be written is left alone until there is something to write.
    let fresh = dir.path().join("fresh");
    #[cfg(unix)]
    let writable = [&fresh, &file, &to_nothing];
    #[cfg(not(unix))]
    let writable = [&fresh, &file];
    for path in writable {
        cmd(dir.path())
            .env("FJO_HOST", NOWHERE)
            .env("FJO_TOKEN", "t")
            .args(["--max-retries", "0"])
            .args(create)
            .arg("--output")
            .arg(path)
            .assert()
            .failure()
            .stderr(contains("--output").not());
    }
    assert!(!fresh.exists());
    assert!(!dir.path().join("made").exists());
    assert_eq!(std::fs::read_to_string(&file).expect("still there"), "yesterday");
}

/// Bug this prevents: `pr diff --output F`, or a `raw` operation that answers with a file,
/// replacing F with the part that arrived before the connection broke.
#[test]
fn a_body_cut_short_leaves_the_output_file_alone() {
    use std::io::{BufRead, BufReader, Write};
    const PR: &str = r#"{"id":50,"number":5,"title":"t","state":"open","user":{"login":"a"},"head":{"ref":"f","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let host = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().expect("a clone")).lines();
            let request = lines.next().and_then(Result::ok).unwrap_or_default();
            while lines.next().and_then(Result::ok).is_some_and(|line| !line.is_empty()) {}
            let (body, promised) =
                if request.contains("/pulls/5 ") { (PR, PR.len()) } else { ("diff --git", 4096) };
            let _ = write!(
                stream,
                "HTTP/1.1 200 X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {promised}\r\n\r\n{body}"
            );
        }
    });
    for words in [
        &["pr", "diff", "5", "-R", "o/r"][..],
        &["raw", "misc", "get-signing-key"],
        &["raw", "repo", "get-raw-file", "o", "r", "f.bin"],
    ] {
        let dir = tmp();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::write(&old, "yesterday").expect("a file");
        for file in [&old, &new] {
            cmd(dir.path())
                .env("FJO_HOST", &host)
                .env("FJO_TOKEN", "t")
                .args(["--max-retries", "0"])
                .args(words)
                .arg("--output")
                .arg(file)
                .assert()
                .failure()
                .stderr(contains("cannot write").not());
        }
        assert_eq!(std::fs::read_to_string(&old).expect("still there"), "yesterday", "{words:?}");
        assert!(!new.exists(), "{words:?}");
    }
}

/// Bug this prevents: `pr diff --output` naming a FIFO collecting the whole diff before its reader
/// gets any of it. Only a regular file has to wait for the end.
#[cfg(unix)]
#[test]
fn a_diff_for_a_pipe_is_written_as_it_arrives() {
    use std::io::{BufRead, BufReader, Read, Write};
    const PR: &str = r#"{"id":50,"number":5,"title":"t","state":"open","user":{"login":"a"},"head":{"ref":"f","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#;
    const OWN_REF: &str = r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#;
    let (first_read, wait) = std::sync::mpsc::channel::<()>();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let host = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().expect("a clone")).lines();
            let request = lines.next().and_then(Result::ok).unwrap_or_default();
            while lines.next().and_then(Result::ok).is_some_and(|line| !line.is_empty()) {}
            let head = "HTTP/1.1 200 X\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n";
            let answer = match request.split(' ').nth(1).and_then(|path| path.split_once("/o/r/")) {
                Some((_, "pulls/5")) => PR,
                Some((_, "git/refs/pull/5/head")) => OWN_REF,
                _ => "",
            };
            if !answer.is_empty() {
                let _ = write!(stream, "{head}{answer}");
                continue;
            }
            let _ = writeln!(stream, "{head}first");
            let read = wait.recv_timeout(std::time::Duration::from_secs(60)).is_ok();
            let _ = writeln!(stream, "{}", if read { "second" } else { "too late" });
        }
    });
    let dir = tmp();
    let pipe = dir.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status().expect("mkfifo runs");
    assert!(made.success());
    let mut diff = cmd(dir.path());
    diff.env("FJO_HOST", &host).env("FJO_TOKEN", "t");
    diff.args(["pr", "diff", "5", "-R", "o/r", "--output"]).arg(&pipe);
    let run = std::thread::spawn(move || diff.assert().success());
    let mut reader = BufReader::new(std::fs::File::open(&pipe).expect("the pipe"));
    let mut text = String::new();
    reader.read_line(&mut text).expect("a line");
    let _ = first_read.send(());
    reader.read_to_string(&mut text).expect("the rest");
    run.join().expect("fjo");
    assert_eq!(text, "first\nsecond\n");
}

/// Bug this prevents: a write whose answer could not be printed (a full disk, a `--jq` that fails
/// on it) reading as a write that failed, so it is run again. The error says it succeeded and
/// names what it made.
#[test]
fn a_write_whose_answer_cannot_be_printed_says_what_it_made() {
    let made =
        r#"{"id":9,"number":4,"title":"t","state":"open","html_url":"https://x/o/r/issues/4"}"#;
    let host = stub(&[("POST /api/v1/repos/o/r/issues", made)]);
    let dir = tmp();
    let run = |words: &[&str]| {
        let out = cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .args(words)
            .assert()
            .failure();
        let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        // As one line, wherever the note was wrapped.
        said.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let create = ["issue", "create", "-R", "o/r", "--title", "t", "--body", "b"];
    let api = ["api", "repos/o/r/issues", "-f", "title=t"];
    let raw = ["raw", "issue", "create-issue", "o", "r", "--title", "t"];
    let mut endings = vec![vec!["--jq", ".title.nope"]];
    if Path::new("/dev/full").exists() {
        endings.push(vec!["--output", "/dev/full"]);
    }
    for words in [&create[..], &api, &raw] {
        for ending in &endings {
            let said = run(&[words, ending].concat());
            assert!(
                said.contains("succeeded; only its output is lost: https://x/o/r/issues/4"),
                "{words:?} {ending:?}: {said}"
            );
        }
    }
}

/// Bug this prevents: every run of these tests leaving the drafts of its failed creates in the
/// machine's temporary directory, among a user's own.
#[test]
fn a_draft_a_test_leaves_is_in_the_tests_own_directory() {
    let dir = tmp();
    let create = ["issue", "create", "-R", "o/r", "--title", "t", "--body", "b", "--no-retry"];
    let failed = cmd(dir.path())
        .env("FJO_HOST", "http://127.0.0.1:9")
        .env("FJO_TOKEN", "t")
        .args(create)
        .assert()
        .failure();
    let names = std::fs::read_dir(dir.path()).expect("the directory").flatten();
    let names: Vec<_> = names.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let draft = names.iter().find(|name| name.starts_with("fjo-issue-draft-"));
    let draft = draft.unwrap_or_else(|| panic!("no draft in {names:?}"));
    let said = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(said.contains(draft.as_str()), "{said}");

    // Every other file here that runs the built `fjo` does it the same way.
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for file in std::fs::read_dir(tests).expect("the tests").flatten() {
        let Ok(text) = std::fs::read_to_string(file.path()) else { continue };
        let runs = ["cargo_bin(\"fjo\")", "env!(\"CARGO_BIN_EXE_fjo\")"];
        assert!(
            !runs.iter().any(|run| text.contains(run)) || text.contains(".envs(kept_in("),
            "{} runs fjo without common::kept_in",
            file.path().display()
        );
    }
}

/// The same rule for the porcelain that prints what it wrote: `project` checks its output flags
/// before building anything, so a `--csv` on a board change, which prints a confirmation and no
/// document, is refused and sends nothing.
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
        .stderr(contains("prints a confirmation, not a document").and(contains("drop --csv")));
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

/// Bug this prevents: `fjo schema issue list --jq .` taking `--jq` and `.` for command words, and
/// so on for every word that followed the first.
#[test]
fn flags_may_follow_the_words_of_help_man_and_schema() {
    let dir = tmp();
    cmd(dir.path())
        .args(["schema", "fjo", "issue", "list", "--jq", ".commands[].command"])
        .assert()
        .success()
        .stdout("fjo issue list\n");
    for (word, says) in [("man", ".TH fjo-pr-create"), ("help", "Usage: fjo pr create")] {
        let file = dir.path().join(word);
        cmd(dir.path())
            .args([word, "pr", "create", "--output"])
            .arg(&file)
            .assert()
            .success()
            .stdout("");
        let text = std::fs::read_to_string(&file).expect("--output was written");
        assert!(text.contains(says), "{word}: {text}");
    }
}

/// `--page` before a raw operation is the server's page in the wrong place, and an operation
/// without pages has none at all.
#[test]
fn a_page_flag_before_a_raw_operation_says_where_it_goes() {
    let dir = tmp();
    for argv in [
        &["--page", "2", "raw", "issue", "list-issues", "-R", "o/r"][..],
        &["raw", "--page=2", "issue", "list-issues", "-R", "o/r"],
    ] {
        cmd(dir.path())
            .args(argv)
            .assert()
            .code(2)
            .stderr(contains("`fjo raw issue list-issues --page 2`"));
    }
    cmd(dir.path())
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["raw", "issue", "list-issues", "--page", "2", "-R", "o/r", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("/repos/o/r/issues?page=2"));
    cmd(dir.path())
        .args(["--page", "2", "raw", "misc", "get-version"])
        .assert()
        .code(2)
        .stderr(contains("`fjo raw misc get-version` has no --page"));
}

/// Control characters are made visible for a terminal only: `--output` from a terminal is a
/// file, and gets the bytes the server sent.
#[test]
fn a_file_written_from_a_terminal_keeps_the_servers_bytes() {
    let dir = tmp();
    let host = stub(&[("/api/v1/repos/o/r/labels", r#"[{"id":1,"name":"a\u001b[2Jb"}]"#)]);
    let run = |extra: &[&str]| {
        let out = cmd(dir.path())
            .env("FJO_HOST", &host)
            .env("FJO_TOKEN", "t")
            .env("FJO_FORCE_TTY", "80")
            .args(["api", "repos/o/r/labels"])
            .args(extra)
            .output()
            .expect("runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("UTF-8")
    };
    let file = dir.path().join("out");
    let path = file.to_str().expect("a UTF-8 path");
    for flags in [&["--jq", ".[].name"][..], &["--csv", "name"]] {
        assert!(run(flags).contains("a^[[2Jb"), "{flags:?}");
        assert_eq!(run(&[flags, &["--output", path]].concat()), "");
        assert!(std::fs::read_to_string(&file).unwrap().contains("a\u{1b}[2Jb"), "{flags:?}");
    }
}

/// Passwords for the leak tests, each with the fragments that must not come back: one plain, and
/// one with each character that can end a userinfo early in some reading — `?`, `@`, `/`, `#`,
/// `:` — whose halves on either side of it are distinctive enough to search the output for.
const PASSWORDS: [(&str, &[&str]); 6] = [
    ("hunter2-in-the-url", &["hunter2-in-the-url"]),
    ("S3cr?tZq9", &["S3cr", "tZq9"]),
    ("Pq8x@ssW0rdQ", &["Pq8x", "ssW0rdQ"]),
    ("Ab7k/Cd9Xy", &["Ab7k", "Cd9Xy"]),
    ("Hj4m#Kp2Wz", &["Hj4m", "Kp2Wz"]),
    ("Kx3v:Lm8Ty", &["Kx3v", "Lm8Ty"]),
];

/// Bug this prevents: a password typed inside a URL coming back in the refusal of that URL. Every
/// argument that takes a URL (a pull request, a comment, a `fjo ci` target, a repository, a run,
/// an issue, `status --exclude`, an endpoint, a host, a mirror's address) is handed one with
/// `user:password@` in each shape a URL is typed (`https://`, scheme-relative `//`, bare, with
/// whitespace around it), on another instance and on this one, and the password must appear in
/// neither the text nor the JSON form of whatever the command answers.
///
/// Each of [`PASSWORDS`] is tried, and no fragment of it may come back: the masking and the
/// parsers once disagreed on where the userinfo ends, and printed the half of a password the
/// masking took for a host, a query or a path.
#[test]
fn a_password_in_a_url_never_comes_back_in_a_refusal() {
    // The passwords side by side: a `status` case waits out its retries for seconds.
    std::thread::scope(|scope| {
        for (password, fragments) in PASSWORDS {
            scope.spawn(move || {
                no_fragment_comes_back(&url_argument_cases(&format!("user:{password}@")), fragments)
            });
        }
    });
}

/// Bug this prevents: a userinfo whose end no parser reads where the user meant it printed in
/// part, the half after a `/` taken for a path: a password with an `@` and then a `/` in it, a
/// token with a `/` in it, a secret split by `/`s, and, without a scheme, `user:pass@` in front of
/// `owner/name`. Every URL-taking argument is handed each, and no part of it may come back.
#[test]
fn a_userinfo_no_parser_reads_as_meant_never_comes_back() {
    let shapes: [(&str, &[&str]); 3] = [
        ("u:Pw3d@Qs5x/Ry7z@", &["Pw3d", "Qs5x", "Ry7z"]),
        ("Tk9Qm2/Xv7Lp@", &["Tk9Qm2", "Xv7Lp"]),
        ("Ab3q/Cd4w/Ef5z@", &["Ab3q", "Cd4w", "Ef5z"]),
    ];
    std::thread::scope(|scope| {
        for (userinfo, fragments) in shapes {
            scope.spawn(move || no_fragment_comes_back(&url_argument_cases(userinfo), fragments));
        }
        scope.spawn(|| {
            let cases: Vec<Vec<String>> = [
                &["issue", "list", "-R", "u:Pw7Rk3@o/r"][..],
                &["repo", "view", "u:Pw7Rk3@o/r"],
                &["repo", "view", "u:Pw7Rk3@o"],
                &["status", "--exclude", "u:Pw7Rk3@o/r"],
                &["issue", "list", "--host", "u:Pw7Rk3@o/r"],
            ]
            .iter()
            .map(|argv| argv.iter().map(|a| (*a).to_owned()).collect())
            .collect();
            no_fragment_comes_back(&cases, &["Pw7Rk3"]);
        });
    });
}

/// Bug this prevents: a token in a URL's query printed back, in any case of its name, followed by
/// a fragment or not, or printed in part from its `?` on. Every URL-taking argument is handed one
/// with the query in place.
#[test]
fn a_token_in_a_query_never_comes_back() {
    let queries: [(&str, &[&str]); 7] = [
        ("?token=Qz8Vt4", &["Qz8Vt4"]),
        ("?page=1&access_token=Qz8Vt4", &["Qz8Vt4"]),
        ("?private_token=Qz8Vt4", &["Qz8Vt4"]),
        ("?ToKeN=Qz8Vt4", &["Qz8Vt4"]),
        ("?a=1?token=Qz8Vt4", &["Qz8Vt4"]),
        ("?token=Ab12?Qz8Vt4", &["Ab12", "Qz8Vt4"]),
        ("?token=Ab12?Qz8Vt4&page=2", &["Ab12", "Qz8Vt4"]),
    ];
    std::thread::scope(|scope| {
        for (query, fragments) in queries {
            scope.spawn(move || {
                let cases: Vec<Vec<String>> = url_argument_cases("")
                    .into_iter()
                    .map(|argv| argv.into_iter().map(|a| with_query(&a, query)).collect())
                    .collect();
                no_fragment_comes_back(&cases, fragments);
            });
        }
    });
    // A dry run prints the request it would send, query and all, with or without a scheme.
    for endpoint in
        ["repos/o/r?token=Qz8Vt4", "/repos/o/r?ToKeN=Qz8Vt4#x", "repos/o/r?token=Qz8V?Qz8Vt4"]
    {
        for format in [&["--dry-run"][..], &["--dry-run", "--json"]] {
            let out = cmd(tmp().path())
                .env("FJO_HOST", NOWHERE)
                .env("FJO_TOKEN", "t")
                .args(["api", "-X", "DELETE", endpoint])
                .args(format)
                .output()
                .expect("runs");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{endpoint} {format:?}: {said}");
            assert!(!said.contains("Qz8Vt4"), "{endpoint} {format:?}: {said}");
        }
    }
}

/// `query` put into `arg` where a URL's query goes, in front of any `#fragment`, when `arg` is a
/// URL on one of the hosts [`url_argument_cases`] names.
fn with_query(arg: &str, query: &str) -> String {
    if !(arg.contains("other.example") || arg.contains("127.0.0.1:9")) {
        return arg.to_owned();
    }
    let trimmed = arg.trim_end();
    let (url, tail) = trimmed.split_at(trimmed.find('#').unwrap_or(trimmed.len()));
    format!("{url}{query}{tail}{}", &arg[trimmed.len()..])
}

/// Every URL-taking argument, handed `userinfo` (`user:secret@`, or nothing) in each shape a URL
/// is typed.
fn url_argument_cases(userinfo: &str) -> Vec<Vec<String>> {
    let other = format!("https://{userinfo}other.example");
    let here = format!("https://{userinfo}127.0.0.1:9");
    let relative = format!("//{userinfo}other.example");
    let bare = format!("{userinfo}other.example");
    let comment = |base: &str, tail: &str| format!("{base}/o/r/pulls/1{tail}");
    vec![
        // A pull request, in every `fjo pr` positional.
        vec!["pr".into(), "view".into(), comment(&other, "")],
        vec!["pr".into(), "view".into(), comment(&relative, "")],
        vec!["pr".into(), "view".into(), format!(" {}", comment(&relative, ""))],
        vec!["pr".into(), "checkout".into(), comment(&other, "")],
        vec!["pr".into(), "diff".into(), comment(&other, "/files")],
        vec!["pr".into(), "threads".into(), comment(&other, "")],
        // A comment, in the pull request's slot and in its flag.
        vec!["pr".into(), "resolve".into(), comment(&other, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), comment(&here, "#issuecomment-x")],
        vec!["pr".into(), "resolve".into(), comment(&relative, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&other, "#issuecomment-2")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&here, "")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), comment(&relative, "#x")],
        vec!["pr".into(), "resolve".into(), "--comment".into(), format!("{here}/o/r/issues/1")],
        vec![
            "pr".into(),
            "reply".into(),
            "--to".into(),
            comment(&relative, "#issuecomment-2"),
            "-b".into(),
            "hi".into(),
        ],
        // A `fjo ci` target: a pull request, and what is left over, a branch.
        vec!["ci".into(), "status".into(), comment(&other, "")],
        vec!["ci".into(), "status".into(), comment(&relative, "")],
        vec!["ci".into(), "logs".into(), format!("{here}/o/r")],
        vec!["ci".into(), "rerun".into(), format!("{relative}/o/r")],
        // A repository, as -R and as a positional.
        vec!["issue".into(), "list".into(), "-R".into(), format!("{other}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), format!("{relative}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), format!("{bare}/o/r")],
        vec!["issue".into(), "list".into(), "-R".into(), here.clone()],
        vec!["repo".into(), "view".into(), format!("{other}/o/r")],
        vec!["repo".into(), "view".into(), format!(" {bare}/o/r ")],
        vec!["label".into(), "clone".into(), format!("{other}/o/r"), "-R".into(), "o/r".into()],
        // An issue, a run, and the repositories `status` leaves out.
        vec!["issue".into(), "view".into(), format!("{other}/o/r/issues/1")],
        vec!["issue".into(), "view".into(), format!("{here}/o/r/issues/x")],
        vec!["run".into(), "view".into(), format!("{other}/o/r/actions/runs/1")],
        vec!["run".into(), "view".into(), format!("{here}/o/r/actions/nope")],
        vec!["run".into(), "view".into(), format!("{relative}/o/r/actions/runs/1")],
        vec!["status".into(), "--exclude".into(), format!("{here}/o/r")],
        vec!["status".into(), "--exclude".into(), format!(" {bare}/o")],
        // An endpoint, a host, and a mirror's address.
        vec!["api".into(), format!("{other}/api/v1/version")],
        vec!["api".into(), format!("{relative}/api/v1/version")],
        vec!["issue".into(), "list".into(), "--host".into(), other.clone()],
        vec!["issue".into(), "list".into(), "--host".into(), bare.clone()],
        vec!["mirror".into(), "add".into(), format!("{bare}/o/r.git"), "-R".into(), "o/r".into()],
    ]
}

/// Bug this prevents: a host that does not parse (no host after the credentials, a port that is
/// no number) quoted back whole, password and all, in the refusal of it. A host is typed in
/// `--host` (globally, and to `auth login` and `config`), in `$FJO_HOST`, and as the host of a
/// `-R` repository; each is tried with every one of [`PASSWORDS`].
#[test]
fn a_password_in_a_malformed_host_never_comes_back() {
    for (password, fragments) in PASSWORDS {
        let hosts = [
            format!("https://user:{password}@"),
            format!("user:{password}@:99999"),
            format!("https://user:{password}@h:notaport/"),
        ];
        let mut cases: Vec<Vec<String>> = Vec::new();
        for host in &hosts {
            let host = host.clone();
            cases.push(["issue", "list", "-R", "o/r", "--host", &host].map(String::from).into());
            cases.push(["auth", "login", "--host", &host, "--with-token"].map(String::from).into());
            cases.push(["config", "get", "pager", "--host", &host].map(String::from).into());
            cases.push(vec!["issue".into(), "list".into(), "-R".into(), format!("{host}/o/r")]);
        }
        no_fragment_comes_back(&cases, fragments);
        // `$FJO_HOST`, which no flag overrides here.
        for host in &hosts {
            let out = cmd(tmp().path())
                .env("FJO_HOST", host)
                .env("FJO_TOKEN", "t")
                .args(["issue", "list", "-R", "o/r"])
                .output()
                .expect("runs");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "{host}: {said}");
            assert!(!fragments.iter().any(|f| said.contains(f)), "{host}: {said}");
        }
    }
}

/// Runs each of `cases` in text and JSON error formats; none may succeed, and none may print any
/// of `fragments`.
fn no_fragment_comes_back(cases: &[Vec<String>], fragments: &[&str]) {
    let dir = tmp();
    // One thread per case: each runs the binary twice, and there are hundreds.
    let found: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = cases
            .iter()
            .map(|argv| {
                let dir = dir.path();
                scope.spawn(move || {
                    let mut found = Vec::new();
                    for format in ["text", "json"] {
                        let out = cmd(dir)
                            .current_dir(dir)
                            .env("FJO_HOST", NOWHERE)
                            .env("FJO_TOKEN", "t")
                            .env("FJO_ERROR_FORMAT", format)
                            .args(argv)
                            .output()
                            .expect("runs");
                        let said = format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                        if out.status.success() {
                            found.push(format!("{format} {argv:?} succeeded:\n{said}"));
                        }
                        if let Some(fragment) = fragments.iter().find(|f| said.contains(*f)) {
                            found.push(format!("{format} {argv:?} kept {fragment:?}:\n{said}"));
                        }
                    }
                    found
                })
            })
            .collect();
        runs.into_iter().flat_map(|run| run.join().expect("a case ran")).collect()
    });
    assert!(found.is_empty(), "the password came back:\n{}", found.join("\n"));
}

/// Bug this prevents: `--web` dropping a flag its page has no parameter for, so the address looks
/// as if it had been carried. Said on stderr, terminal or not, with the address on stdout.
#[test]
fn web_names_the_flags_its_page_cannot_be_given() {
    let base = stub(&[
        (
            "/api/v1/repos/o/r/issues/5",
            r#"{"number":5,"html_url":"https://forge.test/o/r/issues/5"}"#,
        ),
        (
            "/api/v1/repos/o/r/actions/runs/6",
            r#"{"id":6,"html_url":"https://forge.test/o/r/run/6"}"#,
        ),
        (
            "/api/v1/repos/o/r/issue_templates",
            r#"[{"name":"Form","file_name":".forgejo/issue_template/form.yaml"},{"name":"Text","file_name":".forgejo/issue_template/text.md"}]"#,
        ),
        ("/api/v1/orgs/acme", r#"{"id":4,"username":"acme"}"#),
    ]);
    let compare = ["pr", "create", "--web", "-B", "main", "-H", "x"];
    let form = ["issue", "create", "--web", "-T", "form"];
    let runs: [(&[&str], &[&str], &str); 8] = [
        (&["pr", "list", "--web"], &["-s", "closed"], "--state closed"),
        (&form, &["-b", "text", "-l", "bug"], "--label, --body"),
        (&form, &["-F", concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")], "--body-file"),
        (&compare, &["--title", "t", "-b", "b", "--draft"], "--title, --body, --draft"),
        (&["pr", "list", "--web"], &["-s", "merged", "-B", "main"], "--state merged, --base"),
        (&["issue", "create", "--web"], &["-l", "bug", "-a", "@me"], "--label, --assignee"),
        (&["issue", "comment", "5", "--web"], &["-b", "text"], "--body"),
        (&["run", "view", "6", "--web"], &["--log"], "--log"),
    ];
    for (argv, extra, named) in runs {
        let dir = tmp();
        let out = cmd(dir.path())
            .args(["--host", &base, "-R", "o/r"])
            .args(argv)
            .args(extra)
            .env("FJO_TOKEN", "t")
            .assert()
            .success();
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(stderr.contains(&format!("cannot be given {named};")), "{argv:?}: {stderr}");
        let stdout = String::from_utf8_lossy(&out.get_output().stdout).into_owned();
        assert!(stdout.starts_with("http") && !stdout.contains("body="), "{argv:?}: {stdout}");
    }
    // A user's page has a search for topics. An organization's searches names and
    // descriptions with them, so the topic is carried, and what that search is like is said.
    for (owner, query, warned) in
        [("alice", "topic=true&q=cli", false), ("acme", "tab=repositories&q=cli", true)]
    {
        let out = cmd(tmp().path())
            .args(["--host", &base, "repo", "list", owner, "--web", "--topic", "cli"])
            .env("FJO_TOKEN", "t")
            .assert()
            .success()
            .stdout(contains(query))
            .stderr(contains("cannot be given").not());
        let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert_eq!(
            stderr.contains("cli in names, descriptions and topics"),
            warned,
            "{owner}: {stderr}"
        );
    }
    // A template that is text is filled in like a blank issue.
    cmd(tmp().path())
        .args(["--host", &base, "-R", "o/r", "issue", "create", "--web", "-T", "text", "-b", "b"])
        .env("FJO_TOKEN", "t")
        .assert()
        .success()
        .stdout(contains("body=b"))
        .stderr(contains("cannot be given").not());
}

/// Bug this prevents: a repository with a workflow said to have no workflow files, because the
/// page asked for is past the end or none of them can be dispatched; and a cut list that does not
/// say how many it left out.
#[test]
fn an_empty_workflow_list_says_why_it_is_empty() {
    let dir = r#"[{"name":"a.yml","path":".forgejo/workflows/a.yml","type":"file"},
                  {"name":"b.yml","path":".forgejo/workflows/b.yml","type":"file"}]"#;
    let push = "on: push\njobs:\n  build:\n    runs-on: docker\n";
    let base = stub(&[
        ("/api/v1/repos/o/r/contents/.forgejo/workflows", dir),
        ("/api/v1/repos/o/r/raw/.forgejo/workflows/a.yml", push),
        ("/api/v1/repos/o/r/raw/.forgejo/workflows/b.yml", push),
        ("/api/v1/repos/o/none/contents/.forgejo/workflows", "[]"),
    ]);
    let absent = "no workflow files in";
    for (repo, flags, said) in [
        ("o/r", &["--page", "3"][..], "page 3 is empty (2 total)"),
        ("o/r", &["--dispatchable"], "no dispatchable workflows found"),
        ("o/r", &["-L", "1"], "Showing 1 of 2 workflows"),
        ("o/none", &[], absent),
    ] {
        let out = cmd(tmp().path())
            .args(["--host", &base, "-R", repo, "workflow", "list"])
            .args(flags)
            .env("FJO_TOKEN", "t")
            .env("FJO_FORCE_TTY", "80")
            .env("PAGER", "cat")
            .output()
            .unwrap();
        let all =
            [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).into_owned()).concat();
        assert!(out.status.success(), "{all}");
        assert!(all.contains(said), "{flags:?}: {all}");
        assert_eq!(all.contains(absent), said == absent, "{flags:?}: {all}");
    }
}

/// `fjo api` fills `{owner}` and `{repo}` from `-R`, and names the placeholder it cannot fill
/// (or the brace it cannot close) as a usage error before any request.
#[test]
fn api_placeholders_are_filled_from_the_repository_or_refused_by_name() {
    let dir = tmp();
    let run = |endpoint: &str| {
        cmd(dir.path())
            .env("FJO_HOST", NOWHERE)
            .env("FJO_TOKEN", "t")
            .args(["api", "-X", "DELETE", endpoint, "-R", "o.w-n/r_e~p", "--dry-run"])
            .assert()
    };
    run("repos/{owner}/{repo}/topics/{owner}.{repo}").success().stdout(contains(
        "Dry run: would send DELETE https://127.0.0.1:9/api/v1/repos/o.w-n/r_e~p/topics/o.w-n.r_e~p",
    ));
    run("repos/{owner}/{nope}/x").code(2).stderr(contains(
        "{nope} is not a placeholder fjo substitutes; it knows {owner}, {repo}, and {branch}",
    ));
    run("repos/{owner}/{repo")
        .code(2)
        .stderr(contains("\"repos/{owner}/{repo\" has an unclosed '{'"));
}

/// An issue, a pull request, a comment thread and a wiki page, read only: any write is a 404.
#[cfg(unix)]
const READABLE: &[(&str, &str)] = &[
    ("GET /api/v1/repos/o/r", r#"{"id":1,"default_branch":"main","full_name":"o/r"}"#),
    ("GET /api/v1/repos/o/r/labels", r#"[{"id":1,"name":"bug"}]"#),
    ("GET /api/v1/repos/o/r/milestones", "[]"),
    ("GET /api/v1/repos/o/r/issues/5", r#"{"number":5,"title":"old","body":"old","state":"open"}"#),
    (
        "GET /api/v1/repos/o/r/pulls/5",
        r#"{"number":5,"title":"old","body":"old","state":"open","head":{"ref":"a","sha":"b"}}"#,
    ),
    ("GET /api/v1/repos/o/r/pulls/5/reviews", r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#),
    (
        "GET /api/v1/repos/o/r/pulls/5/reviews/9/comments",
        r#"[{"id":123,"pull_request_review_id":9,"path":"a.rs","position":1}]"#,
    ),
    ("GET /api/v1/repos/o/r/wiki/page/Home", r#"{"title":"Home","content_base64":"b2xk"}"#),
    ("GET /api/v1/repos/o/r/hooks/git/update", r#"{"name":"update","content":"old"}"#),
];

/// `fjo <argv> -R o/r` on [`READABLE`], in an editor that writes `typed`: what it says on
/// standard error, and whether the editor ran.
#[cfg(unix)]
fn write_in_an_editor(dir: &std::path::Path, argv: &[&str], typed: &str) -> (String, bool) {
    write_in_an_editor_to(READABLE, dir, argv, typed)
}

/// [`write_in_an_editor`], against an instance that answers `routes`.
#[cfg(unix)]
fn write_in_an_editor_to(
    routes: &[(&'static str, &'static str)],
    dir: &std::path::Path,
    argv: &[&str],
    typed: &str,
) -> (String, bool) {
    let (text, ran) = (dir.join("typed"), dir.join("ran"));
    std::fs::write(&text, typed).expect("the text");
    let _ = std::fs::remove_file(&ran);
    let editor = format!("touch {}; cp {}", ran.display(), text.display());
    let out = cmd(dir)
        .env("FJO_HOST", stub(routes))
        .env("FJO_TOKEN", "t")
        .env("TMPDIR", dir)
        .env("FJO_EDITOR", editor)
        .args(argv)
        .args(["-R", "o/r"])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{argv:?}: {said}");
    (said, ran.exists())
}

/// Bug this prevents: what was typed in the editor lost with the request that was to carry it, or
/// with a mistake noticed only after the editor closed. Whatever fails from then on, the text is
/// in a file and the message says how to send it.
#[cfg(unix)]
#[test]
fn a_failure_after_the_editor_closed_keeps_what_was_typed() {
    const TYPED: &str = "First line\n\nSecond paragraph\n";
    const UNTITLED: &str = "\n\nSecond paragraph\n";
    let cases: &[(&[&str], &str, &str)] = &[
        (&["issue", "create", "-e"], TYPED, "--recover"),
        (&["issue", "create", "-e"], UNTITLED, "--recover"),
        (&["issue", "edit", "5", "-e"], TYPED, "--title 'First line' --body-file"),
        (&["issue", "edit", "5", "-e"], UNTITLED, "--body-file"),
        (&["issue", "comment", "5", "-e"], TYPED, "--body-file"),
        (&["issue", "comment", "5", "-e", "--dry-run", "--jq", ".["], TYPED, ""),
        (&["pr", "create", "-H", "a", "-B", "main", "-e"], TYPED, "--recover"),
        (&["pr", "create", "-H", "a", "-B", "main", "-e"], UNTITLED, "--recover"),
        (&["pr", "edit", "5", "-e"], TYPED, "--title 'First line' --body-file"),
        (&["pr", "comment", "5", "-e"], TYPED, "--body-file"),
        (&["pr", "review", "5", "--approve", "-e"], TYPED, "--body-file"),
        (&["pr", "reply", "5", "--to", "123", "-e"], TYPED, "--body-file"),
        (&["milestone", "create", "1.0", "-e"], TYPED, "`--description-file"),
        (&["wiki", "create", "-e"], TYPED, "`'First line' --body-file"),
        (&["wiki", "create", "New", "-e"], TYPED, "--body-file"),
        (&["wiki", "edit", "Home", "-e"], TYPED, "--body-file"),
        (&["git-hook", "edit", "update", "-e"], TYPED, "--body-file"),
    ];
    for (argv, typed, how) in cases {
        let dir = tmp();
        let (said, ran) = write_in_an_editor(dir.path(), argv, typed);
        if how.is_empty() {
            assert!(!ran, "{argv:?}: {said}");
            continue;
        }
        assert!(ran && said.contains(how), "{argv:?}: {said}");
        // The path it names holds the text.
        let from = dir.path().to_str().expect("UTF-8");
        let path = said
            .split(['`', ' ', '(', ')', '\n'])
            .find(|w| w.starts_with(from) && !w.ends_with("typed") && !w.ends_with("ran"));
        let path = path.unwrap_or_else(|| panic!("{argv:?}: {said}"));
        let kept = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert!(kept.contains("Second paragraph"), "{argv:?}: {kept}");
        let titled = said.contains("--title 'First line'") || said.contains("`'First line'");
        assert!(typed == &UNTITLED || titled || kept.contains("First line"), "{argv:?}: {kept}");
    }
}

/// Bug this prevents: `pr review submit -e` opening on nothing, so that what the review said was
/// replaced by the few words added to it; and an emptied editor submitting the review without its
/// text.
#[cfg(unix)]
#[test]
fn a_pending_review_is_submitted_from_its_own_text() {
    let routes = |submitted: &'static str| {
        [
            ("GET /api/v1/user", r#"{"login":"me"}"#),
            ("GET /api/v1/repos/o/r/pulls/5", r#"{"number":5,"head":{"sha":"abc"}}"#),
            (
                "GET /api/v1/repos/o/r/pulls/5/reviews",
                r#"[{"id":9,"state":"PENDING","body":"What I saw.","commit_id":"abc","user":{"login":"me"}}]"#,
            ),
            ("GET /api/v1/repos/o/r/pulls/5/reviews/9", r#"{"id":9,"state":"PENDING"}"#),
            (
                "GET /api/v1/repos/o/r/git/refs/pull/5/head",
                r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#,
            ),
            ("POST /api/v1/repos/o/r/pulls/5/reviews/9", submitted),
        ]
    };
    let verdicts = [
        ("--comment", r#"{"id":9,"state":"COMMENT"}"#),
        ("--approve", r#"{"id":9,"state":"APPROVED"}"#),
    ];
    for (then, code, says) in [(":", 0, ""), (r#": > "$1""#, 130, "no write was sent")] {
        for (verdict, submitted) in verdicts {
            let dir = tmp();
            let seen = dir.path().join("seen");
            let editor = format!(r#"f() {{ cp "$1" {}; {then}; }}; f"#, seen.display());
            let out = cmd(dir.path())
                .env("FJO_HOST", stub(&routes(submitted)))
                .envs([("FJO_TOKEN", "t"), ("FJO_EDITOR", editor.as_str())])
                .env("TMPDIR", dir.path())
                .args(["pr", "review", "submit", "5", verdict, "-e", "-R", "o/r"])
                .output()
                .expect("runs");
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(std::fs::read_to_string(seen).expect("the seed"), "What I saw.", "{said}");
            let sent = String::from_utf8_lossy(&out.stdout).contains("Submitted review 9");
            assert_eq!((out.status.code(), sent), (Some(code), code == 0), "{verdict}: {said}");
            assert!(said.contains(says), "{said}");
        }
    }
}

/// Bug this prevents: `pr reply --resolve` posting the reply, and then stopping for want of the
/// web session that resolving takes.
#[cfg(unix)]
#[test]
fn a_reply_that_is_to_resolve_needs_its_session_first() {
    let argv = ["pr", "reply", "5", "--to", "123", "--resolve", "-e"];
    let dir = tmp();
    let (said, ran) = write_in_an_editor(dir.path(), &argv, "words\n");
    assert!(!ran && said.contains("no web session for"), "{said}");
}

/// Bug this prevents: `repo set-default` failing on a choice saved twice, or saying that an older
/// one is gone while git still reads it from another file, where it is what counts.
#[cfg(unix)]
#[test]
fn a_saved_default_is_removed_wherever_git_reads_it_or_said_to_be_left() {
    let (origin, upstream) = ("remote.origin.fjo-resolved", "remote.upstream.fjo-resolved");
    let twice: &[&[&str]] =
        &[&["config", "--add", upstream, "x/y"], &["config", "--add", upstream, "base"]];
    let own_twice: &[&[&str]] =
        &[&["config", "--add", origin, "x/y"], &["config", "--add", origin, "z/z"]];
    let elsewhere: &[&[&str]] = &[
        &["config", "extensions.worktreeConfig", "true"],
        &["config", "--worktree", upstream, "x/y"],
    ];
    let own_elsewhere: &[&[&str]] = &[
        &["config", "extensions.worktreeConfig", "true"],
        &["config", "--worktree", origin, "x/y"],
    ];
    let unset = &["repo", "set-default", "--unset"][..];
    let set = &["repo", "set-default", "o/r"][..];
    for (setup, argv, code, left) in [
        (twice, unset, 0, ""),
        (twice, set, 0, "remote.origin.fjo-resolved base"),
        (own_twice, set, 0, "remote.origin.fjo-resolved base"),
        (elsewhere, unset, 1, "remote.upstream.fjo-resolved x/y"),
        (elsewhere, set, 1, "remote.origin.fjo-resolved base remote.upstream.fjo-resolved x/y"),
        (own_elsewhere, set, 1, "remote.origin.fjo-resolved base remote.origin.fjo-resolved x/y"),
    ] {
        let (home, checkout) = (tmp(), tmp());
        let git = |args: &[&str]| {
            let mut git = fjo_testenv::git();
            git.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            let out = git.current_dir(checkout.path()).args(args).output().expect("git runs");
            String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(" ")
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "https://h.test/o/r.git"]);
        git(&["remote", "add", "upstream", "https://h.test/x/y.git"]);
        for args in setup {
            git(args);
        }
        let out = cmd(home.path())
            .current_dir(checkout.path())
            .envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")])
            .envs([("FJO_HOST", "https://h.test"), ("FJO_TOKEN", "t")])
            .args(argv)
            .output()
            .expect("runs");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        let now = git(&["config", "--get-regexp", "fjo-resolved"]);
        assert_eq!((out.status.code(), now.as_str()), (Some(code), left), "{argv:?}: {said}");
        let told = said.contains(".fjo-resolved is still x/y") && said.contains("--show-origin");
        assert_eq!(told, code == 1, "{argv:?}: {said}");
    }
}

/// Bug this prevents: a wiki page that comes back from a failed `wiki create -e` without the blank
/// lines and the comment it began with, and a title the shell or fjo would read as a flag.
#[cfg(unix)]
#[test]
fn a_wiki_page_is_kept_byte_for_byte_and_any_title_can_be_given_again() {
    let page = "\n\n<!-- fjo: kept -->\n  text  \n\n";
    for (argv, first, title) in [
        (&["wiki", "create", "-e"][..], "First line", "'First line' --body-file "),
        (&["wiki", "create", "-e"], "-x y", " and `-- '-x y'` at its end"),
        (&["issue", "edit", "5", "-e"], "-x y", "`--title='-x y' --body-file "),
    ] {
        let dir = tmp();
        let (said, _) = write_in_an_editor(dir.path(), argv, &format!("{first}\n{page}"));
        assert!(said.contains(title), "{argv:?}: {said}");
        let from = dir.path().join("fjo-body").display().to_string();
        let path = said.split(['`', ' ']).find(|w| w.starts_with(&from)).expect("a path");
        let kept = std::fs::read_to_string(path).expect("the text");
        assert!(argv[0] != "wiki" || kept == page, "{argv:?}: {kept:?}");
    }
}

/// Bug this prevents: "was not sent" and "retry with" said of a text the server may have taken
/// before the connection was lost, so that sending it as told posts it twice.
#[cfg(unix)]
#[test]
fn a_text_that_may_have_arrived_is_not_said_to_be_unsent() {
    let cases: &[(&[&str], &'static str, &str)] = &[
        (&["issue", "create", "-e"], "POST /api/v1/repos/o/r/issues", "repos/o/r/issues"),
        (
            &["issue", "comment", "5", "-e"],
            "POST /api/v1/repos/o/r/issues/5/comments",
            "repos/o/r/issues/5/comments",
        ),
        (
            &["pr", "create", "-H", "a", "-B", "main", "-e"],
            "POST /api/v1/repos/o/r/pulls",
            "repos/o/r/pulls",
        ),
        (&["wiki", "create", "New", "-e"], "POST /api/v1/repos/o/r/wiki/new", "repos/o/r/wiki/"),
        (
            &["pr", "review", "5", "--comment", "-e"],
            "POST /api/v1/repos/o/r/pulls/5/reviews",
            "repos/o/r/pulls/5/reviews",
        ),
    ];
    for (argv, route, check) in cases {
        let dir = tmp();
        let routes = [&[(*route, LOST)][..], READABLE].concat();
        let (said, ran) = write_in_an_editor_to(&routes, dir.path(), argv, "First line\n\nText\n");
        assert!(ran, "{argv:?}: {said}");
        let arrival = format!("may have arrived: check with `fjo api {check}");
        assert!(said.contains(&arrival), "{argv:?}: {said}");
        assert!(said.contains("before sending it again"), "{argv:?}: {said}");
        for wrong in ["was not sent", "was not created", "retry with"] {
            assert!(!said.contains(wrong), "{argv:?}: {said}");
        }
        assert!(said.contains("--body-file") || said.contains("--recover"), "{argv:?}: {said}");
    }
}

/// Bug this prevents: where the error has words of its own for a write that may have arrived, as for
/// a merge to be scheduled, the line about the saved text saying it as well.
#[cfg(unix)]
#[test]
fn a_text_that_may_have_arrived_is_said_to_once() {
    let dir = tmp();
    let routes = [&[("POST /api/v1/repos/o/r/pulls/5/merge", LOST)][..], READABLE].concat();
    let argv = &["pr", "merge", "5", "--squash", "--auto", "-e"];
    let (said, ran) = write_in_an_editor_to(&routes, dir.path(), argv, "First line\n\nText\n");
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(ran && said.contains("may have arrived: see below. It is saved"), "{said}");
    assert!(said.contains("may be scheduled all the same"), "{said}");
    assert!(!said.contains("may have arrived: check"), "{said}");
}

/// Bug this prevents: a label or a login that is not there noticed only once the text was
/// written. What the flags name is looked up before the editor opens.
#[cfg(unix)]
#[test]
fn a_mistake_in_a_flag_is_found_before_the_editor_opens() {
    let create = &["pr", "create", "-H", "a", "-B", "main", "-e"][..];
    let cases: &[(&[&str], &[&str])] = &[
        (&["issue", "create", "-e"], &["-l", "nope"]),
        (&["issue", "create", "-e"], &["-m", "nope"]),
        (&["issue", "create", "-e"], &["-a", "@me"]),
        (&["issue", "edit", "5", "-e"], &["--add-label", "nope"]),
        (&["issue", "edit", "5", "-e"], &["-m", "nope"]),
        (&["issue", "edit", "5", "-e"], &["--add-assignee", "@me"]),
        (create, &["-l", "nope"]),
        (create, &["-m", "nope"]),
        (create, &["-a", "@me"]),
        (create, &["-r", "@me"]),
        (&["pr", "create", "-B", "main", "-e"], &[]),
        (&["pr", "create", "-B", "main", "-e", "--agit", "--topic", "t"], &[]),
        (&["pr", "edit", "5", "-e"], &["--add-label", "nope"]),
        (&["pr", "edit", "5", "-e"], &["-m", "nope"]),
        (&["pr", "edit", "5", "-e"], &["--add-assignee", "@me"]),
    ];
    for (argv, flags) in cases {
        let dir = tmp();
        let argv = [*argv, *flags].concat();
        let (said, ran) = write_in_an_editor(dir.path(), &argv, "First line\n\nText\n");
        assert!(!ran, "{argv:?}: {said}");
    }
}

/// Bug this prevents: a token asked for on one instance refused for want of a password, with
/// `| fjo user token …` to pipe it into: no command, and pasted it would act on the default host.
#[test]
fn a_password_nobody_can_type_is_piped_into_the_command_that_ran() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_TOKEN", "t")
        .args(["user", "token", "create", "my ci", "--scope", "read:user", "--username", "bob"])
        .args(["--host", NOWHERE])
        .assert()
        .code(2)
        .stderr(contains(
            "`printf '%s' \"$PASS\" | fjo user token create 'my ci' --host \
             https://127.0.0.1:9 --scope read:user --username bob`",
        ));
}

/// Bug this prevents: `fjo --cwd OTHER` from a git alias or a hook acting on the repository that
/// git names in the environment, which is the one the alias was run in.
#[test]
fn cwd_is_another_repository_than_the_one_the_environment_names() {
    let dir = tmp();
    let repo = |name: &str| {
        let at = dir.path().join(name);
        std::fs::create_dir(&at).unwrap();
        let url = format!("{NOWHERE}/o/{name}.git");
        for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
            let out = fjo_testenv::git().current_dir(&at).args(args).output().unwrap();
            assert!(out.status.success());
        }
        at
    };
    let (here, other) = (repo("here"), repo("other"));
    let deleted = |args: &[&str]| {
        let mut c = cmd(&here);
        c.env("FJO_HOST", NOWHERE).env("FJO_TOKEN", "t").env("GIT_DIR", here.join(".git"));
        c.args(args).args(["api", "-X", "DELETE", "repos/{owner}/{repo}", "--dry-run"]);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let there = deleted(&["--cwd", other.to_str().unwrap()]);
    assert!(there.contains("/repos/o/other"), "{there}");
    for same in [&[][..], &["--cwd", "."]] {
        let said = deleted(same);
        assert!(said.contains("/repos/o/here"), "{said}");
    }
}

/// The rule docs/output.md and `fjo help environment` state: `--cwd` moves git, and no file.
#[test]
fn files_are_relative_to_the_shell_and_not_to_cwd() {
    let dir = tmp();
    let [shell, other] = ["shell", "other"].map(|name| dir.path().join(name));
    for (at, text) in [(&shell, "from the shell"), (&other, "from --cwd")] {
        std::fs::create_dir(at).unwrap();
        std::fs::write(at.join("body.md"), text).unwrap();
    }
    cmd(dir.path())
        .current_dir(&shell)
        .env("FJO_HOST", NOWHERE)
        .env("FJO_TOKEN", "t")
        .args(["--cwd", "../other", "issue", "create", "-R", "o/r", "--title", "t"])
        .args(["-F", "body.md", "--dry-run", "--output", "report.txt"])
        .assert()
        .success();
    let report = std::fs::read_to_string(shell.join("report.txt")).unwrap();
    assert!(report.contains("from the shell"), "{report}");
    assert!(!other.join("report.txt").exists());
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    fjo_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_jobs_token_stays_on_the_jobs_instance",
        "instances_that_share_an_address_are_told_apart_by_the_path_or_not_at_all",
        "a_saved_default_is_removed_wherever_git_reads_it_or_said_to_be_left",
    ]);
}
