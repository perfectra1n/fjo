//! The commands that only look, `fjo doctor` and the shell completion engine, driven as a
//! process: what they send, to which host, what they print on which stream, and that the
//! configuration directory is byte-for-byte what it was before.
//!
//! Every instance here is a loopback stub that records each request it is sent, so "no request
//! reached the other host" is an assertion about a socket, not about a fake.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use assert_cmd::Command;

mod common;
use common::kept_in;

/// A token that is easy to grep for and obviously not real.
const PLANTED: &str = "f1cc0nly-planted-token-77c1e0a2";

fn cmd(dir: &Path) -> Command {
    let mut c = Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")));
    c.envs(kept_in(dir))
        .env("FJO_CONFIG_DIR", dir)
        .env("FJO_CREDENTIAL_STORE", "file")
        .env("NO_COLOR", "1")
        .env_remove("FJO_HOST")
        .env_remove("FORGEJO_HOST")
        .env_remove("FJO_TOKEN")
        .env_remove("FORGEJO_TOKEN")
        .env_remove("FJO_REPO")
        .env_remove("FORGEJO_REPO")
        .env_remove("FJO_USER")
        .env_remove("FORGEJO_USER")
        .env_remove("FJO_FALLBACK_HOST")
        .env_remove("FJO_WEB_SESSION")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("FJO_FORCE_TTY")
        .env_remove("FJO_COMPLETE")
        .env_remove("CLICOLOR_FORCE")
        // No installed completion scripts or git configuration of the developer's own.
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir);
    c.timeout(Duration::from_secs(60));
    c
}

/// One line for each request a [`Stub`] was sent.
type Log = Arc<Mutex<Vec<String>>>;

/// A loopback instance answering `routes` by path (404 otherwise), and the requests it was
/// sent, as `METHOD /path`.
struct Stub {
    base: String,
    seen: Log,
    /// The token each request came with, empty for none.
    tokens: Log,
}

impl Stub {
    fn start(routes: &[(&str, u16, &str)]) -> Self {
        Self::start_holding(routes, &[])
    }

    /// [`Stub::start`], never answering any of `held`.
    fn start_holding(routes: &[(&str, u16, &str)], held: &[&str]) -> Self {
        let held: Vec<String> = held.iter().map(|s| (*s).to_owned()).collect();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        let routes: BTreeMap<String, (u16, String)> =
            routes.iter().map(|(p, s, b)| ((*p).to_owned(), (*s, (*b).to_owned()))).collect();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let log = (Arc::clone(&seen), Arc::clone(&tokens));
        // Detached: every test is its own process under nextest, and the thread dies with it.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (routes, log, held) = (routes.clone(), log.clone(), held.clone());
                // One thread per connection, so a held answer holds up no other.
                std::thread::spawn(move || serve(stream, &routes, &log, &held));
            }
        });
        Self { base, seen, tokens }
    }

    /// A healthy instance where `login` is signed in and `o/r` exists.
    fn healthy() -> Self {
        Self::start(&[
            ("/api/v1/version", 200, r#"{"version":"999.0.0+gitea-1.22.0"}"#),
            ("/api/v1/user", 200, r#"{"id":1,"login":"tester","is_admin":false}"#),
            (
                "/api/v1/repos/o/r",
                200,
                r#"{"id":3,"name":"r","full_name":"o/r","default_branch":"main","archived":false,
                    "mirror":false,"permissions":{"admin":true,"push":true,"pull":true}}"#,
            ),
            (
                "/api/v1/repos/o/r/labels",
                200,
                r#"[{"id":1,"name":"kind/bug","description":"a bug","color":"ff0000"}]"#,
            ),
            ("/api/v1/repos/o/r/issues", 200, r#"[{"number":7,"title":"Fix the widget"}]"#),
        ])
    }

    /// The host name `hosts.toml` saves this stub under.
    fn name(&self) -> &str {
        self.base.trim_start_matches("http://")
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn tokens(&self) -> Vec<String> {
        self.tokens.lock().unwrap().clone()
    }
}

/// Answer one connection of a [`Stub`].
fn serve(
    mut stream: std::net::TcpStream,
    routes: &BTreeMap<String, (u16, String)>,
    (log, tokens): &(Log, Log),
    held: &[String],
) {
    use std::io::{BufRead, BufReader, Write};
    let Ok(clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(clone);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let mut words = head.split_whitespace();
    let method = words.next().unwrap_or("?").to_owned();
    let path = words.next().unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
    log.lock().unwrap().push(format!("{method} {path}"));
    // `Basic` is what git sends.
    let sent = head.lines().find_map(|l| {
        let (name, value) = l.split_once(": ")?;
        name.eq_ignore_ascii_case("authorization").then(|| value.split_once(' ')).flatten()
    });
    let token = sent.map(|(_, value)| value.to_owned()).unwrap_or_default();
    tokens.lock().unwrap().push(token.clone());
    while held.contains(&path) {
        std::thread::park();
    }
    // `PATH -` is what a request with no token is told.
    let nobody = routes.get(&format!("{path} -")).filter(|_| token.is_empty());
    let (status, body) =
        nobody.or(routes.get(&path)).cloned().unwrap_or((404, r#"{"message":"not found"}"#.into()));
    // `ada-token` is ada's, and `STUB` where this is served.
    let host = head.lines().find_map(|l| l.strip_prefix("Host: ").or(l.strip_prefix("host: ")));
    let body = body.replace("WHOSE", token.trim_end_matches("-token"));
    let body = body.replace("STUB", host.unwrap_or_default());
    let asks = if status == 401 { "WWW-Authenticate: Basic realm=\"stub\"\r\n" } else { "" };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
         {asks}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// One `[[hosts]]` entry with a login whose token is in the file.
fn host_entry(stub: &Stub, token: &str) -> String {
    format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"tester\"\n\
         credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"tester\"\ntoken = '{token}'\n\n",
        name = stub.name(),
        url = stub.base,
    )
}

fn write_hosts(dir: &Path, active: &Stub, entries: &[String]) {
    let text = format!("active = \"{}\"\n\n{}", active.name(), entries.concat());
    std::fs::write(dir.join("hosts.toml"), text).expect("write hosts.toml");
    restrict(&dir.join("hosts.toml"));
}

#[cfg(unix)]
fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn restrict(_: &Path) {}

/// Every file under `dir` and its bytes, for a before-and-after comparison.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read(&path).unwrap_or_default());
            }
        }
    }
    out
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A git checkout of `o/r` whose `origin` is on `stub`.
fn checkout(dir: &Path, stub: &Stub) -> std::path::PathBuf {
    let repo = dir.join("checkout");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = fjo_testenv::git()
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", &format!("{}/o/r.git", stub.base)]);
    repo
}

// ------------------------------------------------------------------------------------ doctor

/// Two saved hosts; the doctor is pointed at one. The other gets no request — not even a
/// connection — and the configuration directory is exactly what it was.
#[test]
fn doctor_contacts_only_the_selected_host() {
    let dir = tempfile::tempdir().unwrap();
    let chosen = Stub::healthy();
    let other = Stub::healthy();
    write_hosts(dir.path(), &other, &[host_entry(&chosen, PLANTED), host_entry(&other, PLANTED)]);
    let before = snapshot(dir.path());

    let out = cmd(dir.path())
        .args(["doctor", "--host", chosen.name(), "--json", "name,status,detail"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}\n{}", text(&out.stdout), text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = |n: &str| v.as_array().unwrap().iter().find(|c| c["name"] == n).cloned().unwrap();
    assert_eq!(row("instance")["status"], "ok", "{v}");
    assert_eq!(row("account")["status"], "ok", "{v}");
    assert!(row("host")["detail"].as_str().unwrap().contains("from --host"), "{v}");
    assert_eq!(chosen.seen(), ["GET /api/v1/version", "GET /api/v1/user"]);
    assert!(other.seen().is_empty(), "the other host was contacted: {:?}", other.seen());
    assert_eq!(snapshot(dir.path()), before, "doctor changed the configuration directory");
}

/// In a checkout, the repository is checked too, and `--dry-run` changes nothing: the same
/// requests, no report, nothing written.
#[test]
fn doctor_and_dry_run_doctor_read_the_same_and_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let before = snapshot(dir.path());
    let run = |dry: bool| {
        let mut c = cmd(dir.path());
        c.current_dir(&repo);
        if dry {
            c.arg("--dry-run");
        }
        c.args(["doctor", "--json", "name,status"]).output().unwrap()
    };
    let plain = run(false);
    assert!(plain.status.success(), "{}", text(&plain.stderr));
    let first = stub.seen();
    assert!(first.contains(&"GET /api/v1/repos/o/r".to_owned()), "{first:?}");
    let dry = run(true);
    assert!(dry.status.success(), "{}", text(&dry.stderr));
    assert_eq!(text(&dry.stdout), text(&plain.stdout));
    assert!(!text(&dry.stderr).contains("Dry run"), "{}", text(&dry.stderr));
    assert_eq!(stub.seen()[first.len()..], first[..], "the dry run sent other requests");
    assert!(stub.seen().iter().all(|r| r.starts_with("GET ")), "{:?}", stub.seen());
    assert_eq!(snapshot(dir.path()), before, "doctor changed the configuration directory");
}

/// Bug this prevents: the doctor recording which credential store answered, as a command does
/// (`hosts.toml` rewritten). A command here would rewrite it; the doctor must not.
#[test]
fn doctor_does_not_rewrite_hosts_toml() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    // No `credential_store` recorded: finding the token in the file dirties the cache.
    let entry = host_entry(&stub, PLANTED).replace("credential_store = \"file\"\n", "");
    write_hosts(dir.path(), &stub, &[entry]);
    // A preference, not `FJO_CREDENTIAL_STORE`: a store forced for one run is never cached.
    std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
    let before = snapshot(dir.path());
    cmd(dir.path()).env_remove("FJO_CREDENTIAL_STORE").args(["doctor"]).assert().success();
    assert_eq!(snapshot(dir.path()), before, "doctor rewrote hosts.toml");
    // The same configuration, under a command, is rewritten: the doctor's restraint is real.
    cmd(dir.path()).env_remove("FJO_CREDENTIAL_STORE").args(["api", "user"]).assert().success();
    assert_ne!(snapshot(dir.path()), before, "the cache was not dirty after all");
}

/// An OAuth session that lapses in seconds is reported, never renewed: no refresh request, and
/// the stored session untouched.
#[test]
fn doctor_never_refreshes_an_expiring_oauth_session() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let soon = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10)).to_string();
    let blob = format!(
        r#"{{"v":1,"kind":"oauth2","access_token":"{PLANTED}","refresh_token":"r-{PLANTED}","expires_at":"{soon}","client_id":"c","token_endpoint":"{}/login/oauth/access_token"}}"#,
        stub.base
    );
    write_hosts(dir.path(), &stub, &[host_entry(&stub, &blob)]);
    let before = snapshot(dir.path());
    let out = cmd(dir.path()).args(["doctor", "--json", "name,status"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        !stub.seen().iter().any(|r| r.contains("/login/oauth")),
        "refreshed: {:?}",
        stub.seen()
    );
    assert_eq!(snapshot(dir.path()), before);
}

/// The token appears on no stream, in any form of the report.
#[test]
fn doctor_output_never_contains_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(&[
        ("/api/v1/version", 200, r#"{"version":"999.0.0+gitea-1.22.0"}"#),
        ("/api/v1/user", 401, r#"{"message":"token is invalid"}"#),
    ]);
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    for args in [
        &["doctor"][..],
        &["doctor", "--json"],
        &["--debug", "doctor"],
        &["doctor", "--csv", "name,detail,fix"],
    ] {
        let mut args = args.to_vec();
        if args == ["doctor", "--json"] {
            args.push("name,status,detail,fix");
        }
        let out = cmd(dir.path()).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out.stderr));
        for stream in [&out.stdout, &out.stderr] {
            assert!(
                !text(stream).contains(PLANTED),
                "{args:?} printed the token:\n{}",
                text(stream)
            );
        }
    }
    let out = cmd(dir.path()).args(["doctor"]).output().unwrap();
    assert!(text(&out.stderr).contains("checks failed"), "{}", text(&out.stderr));
}

/// `--offline` sends nothing at all.
#[test]
fn doctor_offline_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let out = cmd(dir.path()).args(["doctor", "--offline"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
}

/// With nothing configured, the host check fails with the login command, and the checks that
/// need no host still run.
#[test]
fn doctor_with_no_host_says_how_to_log_in() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(dir.path()).args(["doctor", "--json", "name,status,fix"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let host = v.as_array().unwrap().iter().find(|c| c["name"] == "host").unwrap();
    assert_eq!(host["status"], "failed");
    assert!(host["fix"].as_str().unwrap().contains("fjo auth login"), "{v}");
    let git = v.as_array().unwrap().iter().find(|c| c["name"] == "git").unwrap();
    assert_ne!(git["status"], "skipped", "{v}");
}

/// `fjo doctor <args>` in `cwd` with `vars` set: its rows, and its exit code.
fn doctor(
    dir: &Path,
    cwd: &Path,
    vars: &[(&str, &str)],
    args: &[&str],
) -> (serde_json::Value, Option<i32>) {
    let mut c = cmd(dir);
    c.current_dir(cwd).envs(vars.iter().copied());
    let out = c
        .arg("doctor")
        .args(args)
        .args(["--json", "name,status,detail,fix"])
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    let rows = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}{}", text(&out.stdout), text(&out.stderr)));
    (rows, out.status.code())
}

/// One row of [`doctor`]'s: its status, detail and fix (empty for none).
fn row(rows: &serde_json::Value, name: &str) -> (String, String, String) {
    let row = rows.as_array().unwrap().iter().find(|c| c["name"] == name).cloned();
    let row = row.unwrap_or_else(|| panic!("no {name}: {rows}"));
    let cell = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
    (cell("status"), cell("detail"), cell("fix"))
}

const VERSION: (&str, u16, &str) =
    ("/api/v1/version", 200, r#"{"version":"999.0.0+gitea-1.22.0"}"#);
const REPO: (&str, u16, &str) = (
    "/api/v1/repos/o/r",
    200,
    r#"{"id":3,"name":"r","full_name":"o/r","default_branch":"main","archived":false,
        "mirror":false,"permissions":{"admin":true,"push":true,"pull":true}}"#,
);

/// Bug this prevents: no report from the one command that would say what is wrong, because the
/// aliases in the broken file were read before it started.
#[test]
fn a_configuration_that_does_not_load_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let check = |why: &str, says: &str| {
        let (rows, code) = doctor(dir.path(), dir.path(), &[], &[]);
        assert_eq!(code, Some(1), "{why}: {rows}");
        let (status, detail, _) = row(&rows, "config");
        assert_eq!(status, "failed", "{why}: {rows}");
        assert!(detail.contains(says), "{why}: {detail}");
        cmd(dir.path()).args(["config", "path"]).assert().success();
        // A word that is no command may be an alias, which only the file can say.
        cmd(dir.path()).args(["no-such-word"]).assert().failure();
    };
    std::fs::write(&config, "pager = \n").unwrap();
    check("not TOML", "line 1");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&config, 0o000);
        // Root reads it all the same.
        if std::fs::read(&config).is_err() {
            check("not readable", "config.toml");
        }
        mode(&config, 0o600);
    }
}

/// Every fix names the host that was asked about, not the active one.
#[test]
fn a_fix_is_for_the_host_that_was_checked() {
    let healthy = Stub::healthy();
    let user = ("/api/v1/user", 200, r#"{"id":1,"login":"other","is_admin":false}"#);
    let missing = r#"{"message":"not found"}"#;
    for (what, routes, token) in [
        ("no version", vec![("/api/v1/version", 404, missing)], PLANTED),
        ("version fails", vec![("/api/v1/version", 500, missing)], PLANTED),
        ("version is nonsense", vec![("/api/v1/version", 200, "[]")], PLANTED),
        ("token refused", vec![VERSION, ("/api/v1/user", 401, missing)], PLANTED),
        ("account fails", vec![VERSION, ("/api/v1/user", 500, missing)], PLANTED),
        ("not logged in", vec![VERSION], ""),
        ("another account", vec![VERSION, user, REPO], PLANTED),
        ("no repository", vec![VERSION, user], PLANTED),
        ("repository refused", vec![VERSION, user, ("/api/v1/repos/o/r", 403, missing)], PLANTED),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let stub = Stub::start(&routes);
        let mut entry = host_entry(&stub, token);
        if token.is_empty() {
            entry = entry.replace("token = ''\n", "");
        }
        write_hosts(dir.path(), &healthy, &[host_entry(&healthy, PLANTED), entry]);
        let (rows, _) = doctor(dir.path(), dir.path(), &[], &["--host", stub.name(), "-R", "o/r"]);
        let mut fine = true;
        for name in ["instance", "account", "repository"] {
            let (status, _, fix) = row(&rows, name);
            fine &= status == "ok";
            assert!(
                fix.is_empty() || fix.contains(&format!("--host {}", stub.name())),
                "{what}: {name}: {fix}"
            );
        }
        assert!(!fine, "{what}: {rows}");
        if matches!(what, "token refused" | "not logged in") {
            let (_, _, fix) = row(&rows, "account");
            assert_eq!(fix, format!("fjo auth login --host {}", stub.name()), "{what}");
        }
    }
    assert!(healthy.seen().is_empty(), "{:?}", healthy.seen());
}

/// A key that cannot sign here is the account's problem: the instance is asked without it.
#[test]
fn a_key_that_cannot_sign_says_nothing_of_the_instance() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../forgejo-core/tests/fixtures/ssh");
    for (key, status, says) in [
        ("encrypted_ed25519", "warning", "asks for its passphrase"),
        ("no-such-key", "failed", "no-such-key"),
    ] {
        let signer = format!(
            r#"{{"v":1,"kind":"ssh-signature","key":{{"file":{{"path":{:?}}}}},"key_id":"SHA256:x"}}"#,
            fixtures.join(key)
        );
        write_hosts(dir.path(), &stub, &[host_entry(&stub, &signer)]);
        let (rows, _) = doctor(dir.path(), dir.path(), &[], &[]);
        assert_eq!(row(&rows, "instance").0, "ok", "{key}: {rows}");
        let (found, detail, _) = row(&rows, "account");
        assert_eq!(found, status, "{key}: {rows}");
        assert!(detail.contains(says), "{key}: {detail}");
    }
}

/// An instance that asks everybody to sign in is asked again as the login.
#[test]
fn an_instance_closed_to_nobody_is_asked_as_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let closed = ("/api/v1/version -", 403, r#"{"message":"Only signed in user is allowed"}"#);
    let user = ("/api/v1/user", 200, r#"{"id":1,"login":"tester","is_admin":false}"#);
    let stub = Stub::start(&[VERSION, closed, user]);
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let (rows, code) = doctor(dir.path(), dir.path(), &[], &[]);
    assert_eq!(code, Some(0), "{rows}");
    assert!(row(&rows, "instance").1.contains("Forgejo 999.0.0"), "{rows}");
    assert_eq!(stub.tokens(), ["", PLANTED, PLANTED]);
}

/// A token in the environment that the instance refuses is replaced, not removed; and any other
/// failure is not its fault.
#[test]
fn a_token_in_the_environment_is_blamed_only_when_it_is_refused() {
    let vars = |stub: &Stub| vec![("FJO_TOKEN", PLANTED), ("FJO_HOST", leak(stub.name()))];
    for (status, blamed) in [(401, true), (500, false)] {
        let dir = tempfile::tempdir().unwrap();
        let stub = Stub::start(&[VERSION, ("/api/v1/user", status, r#"{"message":"no"}"#)]);
        let (rows, code) = doctor(dir.path(), dir.path(), &vars(&stub), &[]);
        assert_eq!(code, Some(1), "{rows}");
        let (_, detail, fix) = row(&rows, "account");
        assert_eq!(detail.contains("export a valid token in $FJO_TOKEN"), blamed, "{detail}");
        assert_eq!(fix, "", "{rows}");
    }
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

/// A token made for a job often may not read whose it is, and works all the same.
#[test]
fn a_token_that_may_not_read_its_account_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let denied =
        r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#;
    let stub = Stub::start(&[VERSION, ("/api/v1/user", 403, denied), REPO]);
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let (rows, code) = doctor(dir.path(), dir.path(), &[], &["-R", "o/r"]);
    assert_eq!(code, Some(0), "{rows}");
    let (status, detail, _) = row(&rows, "account");
    assert_eq!(status, "warning", "{rows}");
    assert!(detail.contains("read:user"), "{detail}");
    assert_eq!(row(&rows, "repository").0, "ok", "{rows}");
}

/// Bug this prevents: a checkout git will not read reported as no checkout, with exit code 0.
#[test]
fn a_checkout_git_refuses_is_reported_with_gits_reason() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let refused = |vars: &[(&str, &str)], says: &str| {
        for args in [&[][..], &["--offline"][..]] {
            let (rows, code) = doctor(dir.path(), &repo, vars, args);
            assert_eq!(code, Some(1), "{rows}");
            let (status, detail, _) = row(&rows, "git");
            assert_eq!(status, "failed", "{rows}");
            assert!(detail.contains(says), "{detail}");
            assert_eq!(row(&rows, "repository").0, "skipped", "{rows}");
        }
        let (rows, _) = doctor(dir.path(), &repo, vars, &[]);
        assert!(row(&rows, "repository").1.contains("git refuses"), "{rows}");
    };
    // git's own switch for its tests: the checkout belongs to somebody else.
    refused(&[("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")], "dubious ownership");
    let global = dir.path().join("gitconfig");
    std::fs::write(&global, "[broken\n").unwrap();
    refused(&[], "gitconfig");
    std::fs::remove_file(&global).unwrap();
    std::fs::write(repo.join(".git/config"), "[broken\n").unwrap();
    refused(&[], "config");
    // Outside any checkout nothing is refused.
    let (rows, code) = doctor(dir.path(), dir.path(), &[], &[]);
    assert_eq!(code, Some(0), "{rows}");
}

/// A `PATH` on which `git` waits for ever.
#[cfg(unix)]
fn hung_git(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    // It waits on a pipe nothing writes to, which needs no program from PATH.
    std::fs::write(bin.join("git"), "#!/bin/sh\nread -r line <\"$0.pipe\"\n").unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let made = std::process::Command::new("mkfifo").arg(bin.join("git.pipe")).status().unwrap();
    assert!(made.success());
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// A git that never ends is given up on, once.
#[cfg(unix)]
#[test]
fn a_git_that_hangs_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let path = hung_git(dir.path());
    // That it ends at all is the limit: nothing else ends that git.
    let (rows, code) = doctor(dir.path(), dir.path(), &[("PATH", &path)], &[]);
    assert_eq!(code, Some(1), "{rows}");
    let (status, detail, _) = row(&rows, "git");
    assert_eq!(status, "failed", "{rows}");
    assert!(detail.contains("did not finish"), "{detail}");
    assert_eq!(row(&rows, "account").0, "ok", "{rows}");
}

/// With only the environment read, a login in the file is not found, and another would not be.
#[test]
fn a_login_that_no_store_is_asked_for_is_said_to_be_there() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let (rows, _) = doctor(dir.path(), dir.path(), &[("FJO_CREDENTIAL_STORE", "env")], &[]);
    let (status, detail, fix) = row(&rows, "account");
    assert_eq!(status, "failed", "{rows}");
    assert!(detail.contains("$FJO_CREDENTIAL_STORE is env"), "{detail}");
    assert!(fix.is_empty() && detail.contains("clear it in your shell"), "{rows}");

    // One that names no store is the environment check's alone to report.
    let (rows, _) = doctor(dir.path(), dir.path(), &[("FJO_CREDENTIAL_STORE", "vault")], &[]);
    let naming = rows.to_string().matches("CREDENTIAL_STORE is none of").count()
        + rows.to_string().matches("vault").count();
    assert_eq!(naming, 1, "{rows}");
    assert_eq!(row(&rows, "environment").2, "", "{rows}");
    assert_eq!(row(&rows, "account").0, "ok", "{rows}");
}

/// A web session that cannot be read is said to be there, by the doctor, by `auth status` and by a
/// command that needs one, in the same words.
#[test]
fn a_web_session_that_cannot_be_read_is_not_taken_for_none() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let entry = host_entry(&stub, PLANTED);
    let boards = |vars: &[(&str, &str)]| {
        let mut c = cmd(dir.path());
        c.envs(vars.iter().copied());
        let out = c.args(["project", "list", "-R", "o/r"]).output().unwrap();
        assert!(!text(&out.stderr).contains("c00k1e"), "{}", text(&out.stderr));
        text(&out.stderr)
    };
    let auth_status = |vars: &[(&str, &str)], flags: &[&str]| {
        let mut c = cmd(dir.path());
        let out = c.envs(vars.iter().copied()).args(["auth", "status"]).args(flags).output();
        let said = text(&out.unwrap().stdout);
        assert!(!said.contains("c00k1e"), "{said}");
        said
    };

    write_hosts(dir.path(), &stub, &[entry.trim_end().to_owned() + "\nweb_session = 'c00k1e'\n"]);
    let again = format!("fjo auth login --with-password --host {}", stub.name());
    let unread = format!("the saved web session cannot be read; make a new one: `{again}`");
    assert!(auth_status(&[], &[]).contains(&format!("  - Web session: {unread}\n")));
    let json: serde_json::Value =
        serde_json::from_str(&auth_status(&[], &["--json", "web_session"])).unwrap();
    let web = &json[0]["web_session"];
    assert_eq!((&web["error"], &web["expires_at"]), (&unread.into(), &serde_json::Value::Null));
    assert!(web["source"].as_str().is_some_and(|s| s.contains("hosts.toml")), "{json}");
    let (rows, _) = doctor(dir.path(), dir.path(), &[], &[]);
    let (status, detail, fix) = row(&rows, "account");
    assert_eq!(status, "warning", "{rows}");
    assert!(detail.contains("the saved web session cannot be read"), "{detail}");
    assert_eq!(fix, format!("fjo auth login --with-password --host {}", stub.name()));
    assert!(boards(&[]).contains("the saved web session cannot be read"));

    write_hosts(dir.path(), &stub, &[entry]);
    // A store forced for one run is the only one read, so none is.
    let vars = [("FJO_WEB_SESSION", "c00k1e"), ("FJO_CREDENTIAL_STORE", "")];
    let (rows, _) = doctor(dir.path(), dir.path(), &vars, &[]);
    assert!(!rows.to_string().contains("c00k1e"), "{rows}");
    assert_eq!(rows.to_string().matches("is not a session").count(), 1, "{rows}");
    assert_eq!(row(&rows, "environment").2, "", "{rows}");
    let shown = auth_status(&vars, &[]);
    assert!(shown.contains("Web session: $FJO_WEB_SESSION is not a session"), "{shown}");
    assert!(shown.contains("; clear it in your shell"), "{shown}");
    let said = boards(&vars);
    assert!(said.contains("$FJO_WEB_SESSION is not a session"), "{said}");
}

// ------------------------------------------------------------------------------------- login

/// A host with the logins `ada`, the active one, and `bob`, each with a token of its own name.
fn two_logins(dir: &Path, stub: &Stub) {
    let entry = host_entry(stub, "ada-token").replace("\"tester\"", "\"ada\"");
    write_hosts(
        dir,
        stub,
        &[format!("{entry}[[hosts.logins]]\nuser = \"bob\"\ntoken = 'bob-token'\n\n")],
    );
}

/// `$FJO_USER` is the login a command acts as, for its credential and for what it is about, where
/// `--login` names none.
#[test]
fn the_variable_chooses_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let package = r#"{"id":1,"type":"generic","name":"foo","version":"1.0"}"#;
    let stub = Stub::start(&[
        VERSION,
        ("/api/v1/user", 200, r#"{"id":2,"login":"WHOSE","is_admin":false}"#),
        ("/api/v1/packages/bob/generic/foo/1.0", 200, package),
        ("/api/v1/packages/ada/generic/foo/1.0", 200, package),
    ]);
    two_logins(dir.path(), &stub);
    let run = |vars: &[(&str, &str)], args: &[&str]| {
        let mut c = cmd(dir.path());
        c.envs(vars.iter().copied()).args(args).assert().success();
        (stub.seen().pop().unwrap(), stub.tokens().pop().unwrap())
    };
    let read = ["api", "user"];
    let write = ["package", "delete", "--type", "generic", "foo", "1.0", "--yes"];
    for (vars, args, whose) in [
        (vec![], vec![], "ada"),
        (vec![("FJO_USER", "bob")], vec![], "bob"),
        (vec![("FORGEJO_USER", "bob")], vec![], "bob"),
        (vec![("FJO_USER", "bob"), ("FORGEJO_USER", "nobody")], vec![], "bob"),
        (vec![("FJO_USER", "")], vec![], "ada"),
        (vec![("FJO_USER", "nobody")], vec!["--login", "bob"], "bob"),
        (vec![("FJO_USER", "bob")], vec!["--login", "ada"], "ada"),
    ] {
        let (_, token) = run(&vars, &[&args[..], &read[..]].concat());
        assert_eq!(token, format!("{whose}-token"), "{vars:?} {args:?}");
        let (request, token) = run(&vars, &[&args[..], &write[..]].concat());
        assert_eq!(request, format!("DELETE /api/v1/packages/{whose}/generic/foo/1.0"), "{vars:?}");
        assert_eq!(token, format!("{whose}-token"), "{vars:?} {args:?}");
    }

    // What says who a command acts as says so.
    let (rows, _) = doctor(dir.path(), dir.path(), &[("FJO_USER", "bob")], &[]);
    assert!(row(&rows, "account").1.contains("chosen by $FJO_USER"), "{rows}");
    let mut c = cmd(dir.path());
    let out = c.env("FJO_USER", "bob").args(["auth", "status", "--json", "login,chosen_by"]);
    let rows: serde_json::Value = serde_json::from_slice(&out.output().unwrap().stdout).unwrap();
    assert_eq!(
        rows,
        serde_json::json!([
            {"login": "ada", "chosen_by": null},
            {"login": "bob", "chosen_by": "FJO_USER"}
        ])
    );
}

/// Bug this prevents: `FJO_USER=bob`, a token of bob's that the server refuses, and a login to
/// make for whoever the active one is, since `fjo auth login` ignores the variable.
#[test]
fn a_login_a_variable_chose_is_named_in_the_way_out() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start(&[
        VERSION,
        ("/api/v1/user", 401, r#"{"message":"invalid username, password or token"}"#),
    ]);
    let as_bob = format!("fjo auth login --host {} --login bob", stub.name());
    let at_other = "fjo auth login --host other.test";
    let ways = [(&[("FJO_USER", "bob")][..], &[][..]), (&[][..], &["--login", "bob"][..])];
    let is_the_fix = |command: &str| {
        for (vars, flags) in ways {
            let (rows, _) = doctor(dir.path(), dir.path(), vars, flags);
            let (status, detail, fix) = row(&rows, "account");
            assert_ne!(status, "ok", "{rows}");
            assert!(detail.contains("login bob, chosen by"), "{detail}");
            assert_eq!(fix, command);
        }
    };

    two_logins(dir.path(), &stub);
    is_the_fix(&as_bob);
    for (vars, flags) in ways {
        let mut c = cmd(dir.path());
        let out = c.envs(vars.iter().copied()).args(flags).args(["api", "user"]).output().unwrap();
        assert!(text(&out.stderr).contains(&as_bob), "{}", text(&out.stderr));
    }
    // Another host has logins of its own.
    let mut c = cmd(dir.path());
    let out = c.env("FJO_USER", "bob").args(["api", "user", "--host", "other.test"]).output();
    let said = text(&out.unwrap().stderr);
    assert!(said.contains(at_other) && !said.contains("--login"), "{said}");

    let hosts = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    let with = |of_bob: &str| {
        let text = hosts.replace("token = 'bob-token'\n", of_bob);
        std::fs::write(dir.path().join("hosts.toml"), text).unwrap();
    };
    // None, one that ended for good, and a web session that cannot be read.
    with("");
    is_the_fix(&as_bob);
    let ended = format!(
        r#"{{"v":1,"kind":"oauth2","access_token":"x","expires_at":"2020-01-01T00:00:00Z","client_id":"c","token_endpoint":"{}/t"}}"#,
        stub.base
    );
    with(&format!("token = '{ended}'\n"));
    let web = as_bob.replace("login --host", "login --web --host");
    is_the_fix(&web);
    with("token = 'bob-token'\nweb_session = 'c00k1e'\n");
    let (rows, _) = doctor(dir.path(), dir.path(), &[("FJO_USER", "bob")], &[]);
    let again = as_bob.replace("login --host", "login --with-password --host");
    assert!(rows.to_string().contains(&as_bob) || rows.to_string().contains(&again), "{rows}");
    let mut c = cmd(dir.path());
    let out = c.env("FJO_USER", "bob").args(["project", "list", "-R", "o/r"]).output().unwrap();
    assert!(text(&out.stderr).contains(&again), "{}", text(&out.stderr));
}

/// Bug this prevents: `FJO_USER=bob fjo repo clone`, which asks the API as bob and has git ask
/// the credential helper for nobody in particular, so for the active login.
#[test]
fn git_acts_as_the_login_that_was_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let repo = r#"{"id":3,"name":"r","full_name":"o/r","default_branch":"main","has_wiki":true,
        "has_wiki_contents":true,"clone_url":"http://STUB/o/r.git",
        "wiki_clone_url":"http://STUB/o/r.wiki.git","permissions":{"pull":true}}"#;
    let stub = Stub::start(&[
        VERSION,
        ("/api/v1/repos/o/r", 200, repo),
        ("/o/r.git/info/refs", 401, ""),
        ("/o/r.wiki.git/info/refs", 401, ""),
    ]);
    two_logins(dir.path(), &stub);
    let helper = format!(
        "[credential \"{}\"]\n\thelper = \n\thelper = !'{}' auth git-credential\n",
        stub.base,
        env!("CARGO_BIN_EXE_fjo")
    );
    std::fs::write(dir.path().join("gitconfig"), helper).unwrap();
    let origin = checkout(dir.path(), &stub);
    // `<user>:<user>-token`, as git sends it.
    let (ada, bob) = ("YWRhOmFkYS10b2tlbg==", "Ym9iOmJvYi10b2tlbg==");
    let clone = &["repo", "clone", "o/r", "into"][..];
    for (vars, args, whose) in [
        (vec![], clone.to_vec(), ada),
        (vec![("FJO_USER", "bob")], clone.to_vec(), bob),
        (vec![("FORGEJO_USER", "bob")], vec!["wiki", "clone", "-R", "o/r", "w"], bob),
        (vec![("FJO_USER", "ada")], [clone, &["--login", "bob"]].concat(), bob),
    ] {
        let before = stub.seen().len();
        let mut c = cmd(dir.path());
        c.envs(vars.iter().copied()).env("GIT_TERMINAL_PROMPT", "0").args(&args);
        let out = c.output().unwrap();
        assert!(!out.status.success(), "{}", text(&out.stderr));
        let seen = stub.seen();
        let wiki = if args[0] == "wiki" { ".wiki" } else { "" };
        let asked = format!("GET /o/r{wiki}.git/info/refs");
        assert_eq!(seen[before..].last(), Some(&asked), "{seen:?} {args:?}");
        assert_eq!(stub.tokens().pop().unwrap(), whose, "{vars:?} {args:?}: {}", text(&out.stderr));
    }
    // The dry run shows the git it would run.
    let mut c = cmd(dir.path());
    let out = c.env("FJO_USER", "bob").arg("--dry-run").args(clone).output().unwrap();
    let shown = text(&out.stdout) + &text(&out.stderr);
    assert!(shown.contains(&format!("-c credential.{}.username=bob clone", stub.base)), "{shown}");
    // Nothing of it stays where the user runs git.
    let kept = std::fs::read_to_string(origin.join(".git/config")).unwrap();
    assert!(!kept.contains("credential"), "{kept}");
}

/// Bug this prevents: `FJO_USER=bob`, who is no login there, and the active login's package
/// deleted.
#[test]
fn a_variable_that_names_no_login_stops_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let other = Stub::healthy();
    write_hosts(
        dir.path(),
        &other,
        &[host_entry(&stub, PLANTED), host_entry(&other, PLANTED).replace("\"tester\"", "\"bob\"")],
    );
    let repo = checkout(dir.path(), &stub);
    let delete = ["package", "delete", "--type", "generic", "foo", "1.0", "--yes"];
    for (cwd, host) in [(&repo, None), (&dir.path().to_path_buf(), Some(stub.name()))] {
        for args in [&["api", "user"][..], &delete[..], &["issue", "list", "-R", "o/r"][..]] {
            let mut c = cmd(dir.path());
            c.current_dir(cwd).env("FJO_USER", "bob").args(args);
            if let Some(host) = host {
                c.args(["--host", host]);
            } else if args[0] == "issue" {
                continue; // `-R` names no host there, and the active one has a bob.
            }
            let out = c.output().unwrap();
            let said = text(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "{args:?}: {said}");
            for part in ["bob", "$FJO_USER", stub.name(), "tester", "clear $FJO_USER in", "--login"]
            {
                assert!(!said.contains("unset"), "{said}");
                assert!(said.contains(part), "{args:?}: no {part}: {said}");
            }
        }
    }
    assert!(stub.seen().is_empty() && other.seen().is_empty(), "{:?}", stub.seen());

    let (rows, code) =
        doctor(dir.path(), dir.path(), &[("FJO_USER", "bob")], &["--host", stub.name()]);
    assert_eq!(code, Some(1), "{rows}");
    let (status, detail, fix) = row(&rows, "account");
    assert_eq!((status.as_str(), fix.as_str()), ("failed", ""), "{rows}");
    assert!(detail.contains("$FJO_USER"), "{detail}");
    assert_eq!(row(&rows, "instance").0, "ok", "{rows}");

    // A TAB asks nothing as somebody else, and says nothing.
    let before = stub.seen().len();
    let mut c = cmd(dir.path());
    c.current_dir(&repo).env("FJO_USER", "bob").env("FJO_COMPLETE", "fish");
    let out = c.args(["--", "fjo", "issue", "view", ""]).output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!(stub.seen().len(), before, "{:?}", stub.seen());
}

/// A job has a token and no saved login, so the variable has nothing to choose from; and git,
/// which runs the credential helper far from any shell, is not told by it.
#[test]
fn the_variable_changes_nothing_for_a_job_or_for_git() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let mut c = cmd(dir.path());
    c.env("FJO_HOST", stub.name()).env("FJO_TOKEN", "job-token").env("FJO_USER", "anybody");
    c.args(["api", "user"]).assert().success();
    assert_eq!(stub.tokens(), ["job-token"]);

    two_logins(dir.path(), &stub);
    for var in ["bob", "nobody"] {
        let out = cmd(dir.path())
            .env("FJO_USER", var)
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("protocol=http\nhost={}\n\n", stub.name()))
            .output()
            .unwrap();
        assert!(text(&out.stdout).contains("password=ada-token"), "{var}: {}", text(&out.stderr));
    }
}

// -------------------------------------------------------------------------------- completion

/// Bug this prevents: a shell left with the variable set, in which every command printed a script
/// or candidates and exited 0 without having done anything.
#[test]
fn a_command_runs_as_usual_with_the_variable_left_set() {
    let dir = tempfile::tempdir().unwrap();
    for shell in ["powershell", "bash", "tcsh"] {
        let out = cmd(dir.path()).env("FJO_COMPLETE", shell).args(["config", "path"]).output();
        let out = out.unwrap();
        assert!(text(&out.stdout).starts_with("config\t"), "{}", text(&out.stdout));
        let out = cmd(dir.path()).env("FJO_COMPLETE", shell).args(["nosuch"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stdout));
    }
}

/// Bug this prevents: a TAB waiting on a git that hangs. Nothing is asked of an instance then:
/// which one this checkout is on is not known.
#[cfg(unix)]
#[test]
fn completion_gives_up_on_a_git_that_hangs() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let path = hung_git(dir.path());
    for line in [
        &["fjo", "pr", "checkout", "--branch", ""][..],
        &["fjo", "repo", "view", ""],
        &["fjo", "--login", ""],
        &["fjo", "user", "view", "a"],
        &["fjo", "issue", "view", ""],
    ] {
        let mut c = cmd(dir.path());
        c.env("PATH", &path).env("FJO_COMPLETE", "fish").arg("--").args(line);
        let out = c.output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    }
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
}

/// `FJO_COMPLETE=bash fjo -- <words>` as bash's script runs it, the cursor on the last word.
fn tab(dir: &Path, cwd: &Path, words: &[&str]) -> std::process::Output {
    let mut c = cmd(dir);
    c.current_dir(cwd)
        .env("FJO_COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", (words.len() - 1).to_string())
        .env("_CLAP_IFS", "\n")
        .arg("--")
        .args(words);
    c.output().unwrap()
}

/// Values from the selected instance, nothing on stderr, and the configuration directory
/// untouched.
#[test]
fn completion_offers_issue_numbers_and_says_nothing_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let before = snapshot(dir.path());
    let out = tab(dir.path(), &repo, &["fjo", "issue", "view", ""]);
    assert!(out.status.success());
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let out = tab(dir.path(), &repo, &["fjo", "--debug", "issue", "edit", "7", "--add-label", ""]);
    assert!(text(&out.stdout).lines().any(|l| l == "kind/bug"), "{}", text(&out.stdout));
    assert!(out.stderr.is_empty(), "--debug on the line printed: {}", text(&out.stderr));
    assert!(stub.seen().iter().all(|r| r.starts_with("GET ")), "{:?}", stub.seen());
    assert_eq!(snapshot(dir.path()), before, "completion changed the configuration directory");
    for stream in [&out.stdout, &out.stderr] {
        assert!(!text(stream).contains(PLANTED));
    }
}

/// A warning a command would print (here, a `hosts.toml` others can read) stays off the
/// prompt while completing.
#[cfg(unix)]
#[test]
fn completion_keeps_warnings_off_the_prompt() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let hosts = dir.path().join("hosts.toml");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o644)).unwrap();
    let repo = checkout(dir.path(), &stub);
    let out = tab(dir.path(), &repo, &["fjo", "issue", "view", ""]);
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
}

/// Only the selected host is asked; a host typed on the line that hosts.toml does not save is
/// asked nothing, and neither is any other.
#[test]
fn completion_asks_only_the_selected_saved_host() {
    let dir = tempfile::tempdir().unwrap();
    let chosen = Stub::healthy();
    let other = Stub::healthy();
    write_hosts(dir.path(), &other, &[host_entry(&chosen, PLANTED), host_entry(&other, PLANTED)]);
    let out = tab(
        dir.path(),
        dir.path(),
        &["fjo", "--host", chosen.name(), "-R", "o/r", "issue", "view", ""],
    );
    assert!(text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(other.seen().is_empty(), "{:?}", other.seen());

    let before = (chosen.seen().len(), other.seen().len());
    let out =
        tab(dir.path(), dir.path(), &["fjo", "-R", "unsaved.example/o/r", "issue", "view", ""]);
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!((chosen.seen().len(), other.seen().len()), before, "an unsaved host was asked for");
    // A command adopts an unsaved --host when a token is in the environment. A TAB does not: the
    // name may be half typed, and is no address to send the token to.
    let unsaved = Stub::healthy();
    let mut c = cmd(dir.path());
    c.env("FJO_TOKEN", PLANTED).env("FJO_COMPLETE", "fish");
    let out = c
        .args(["--", "fjo", "--host", unsaved.name(), "-R", "o/r", "issue", "view", ""])
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert!(unsaved.seen().is_empty(), "{:?}", unsaved.seen());
    // The environment's own host is what a job's commands use, and asked.
    let mut c = cmd(dir.path());
    c.env("FJO_TOKEN", PLANTED).env("FJO_COMPLETE", "fish").env("FJO_HOST", unsaved.name());
    let out = c.args(["--", "fjo", "-R", "o/r", "issue", "view", ""]).output().unwrap();
    assert!(text(&out.stdout).lines().any(|l| l.starts_with("7\t")), "{}", text(&out.stdout));
}

/// `api_completion = "disabled"` turns the instance off and leaves the rest.
#[test]
fn api_completion_disabled_asks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    std::fs::write(dir.path().join("config.toml"), "api_completion = \"disabled\"\n").unwrap();
    let repo = checkout(dir.path(), &stub);
    let out = tab(dir.path(), &repo, &["fjo", "issue", "view", ""]);
    assert!(!text(&out.stdout).lines().any(|l| l == "7"), "{}", text(&out.stdout));
    assert!(stub.seen().is_empty(), "{:?}", stub.seen());
    let out = tab(dir.path(), &repo, &["fjo", "issue", "list", "--json", "num"]);
    assert_eq!(text(&out.stdout).trim(), "number", "offline sources still answer");
}

/// A server that never answers holds up no prompt, and what is known locally (the checkout's own
/// branch) is still offered.
#[test]
fn a_server_that_never_answers_leaves_the_offline_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::start_holding(&[], &["/api/v1/repos/o/r/branches"]);
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let git = |args: &[&str]| {
        fjo_testenv::git()
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
    };
    git(&["-c", "user.name=t", "-c", "user.email=t@e", "commit", "-q", "--allow-empty", "-m", "x"]);
    git(&["branch", "-M", "local-one"]);
    // That it ends at all is the deadline: nothing else ends a request nobody answers.
    let out = tab(dir.path(), &repo, &["fjo", "branch", "view", ""]);
    assert!(out.status.success(), "{:?}", out.status);
    assert!(text(&out.stdout).lines().any(|l| l == "local-one"), "{}", text(&out.stdout));
    assert_eq!(stub.seen(), ["GET /api/v1/repos/o/r/branches"], "asked once, and not again");
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
}

/// An unknown shell is refused, as clap's engine refuses it: a variable set by mistake must not
/// make every command silently do nothing.
#[test]
fn an_unknown_shell_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(dir.path()).env("FJO_COMPLETE", "tcsh").args(["--", "fjo", ""]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).contains("FJO_COMPLETE"), "{}", text(&out.stderr));
    // `0` and empty are "not completing": the command runs as usual.
    let out = cmd(dir.path()).env("FJO_COMPLETE", "0").arg("--version").output().unwrap();
    assert!(text(&out.stdout).starts_with("fjo "), "{}", text(&out.stdout));
}

/// A script `fjo completion` writes (as an install or `fjo upgrade` writes it) is one the doctor
/// calls current; one an older fjo left is a warning with the command that regenerates it.
#[test]
fn doctor_tells_a_current_completion_script_from_a_stale_one() {
    let dir = tempfile::tempdir().unwrap();
    let script = cmd(dir.path()).args(["completion", "bash"]).output().unwrap();
    assert!(script.status.success());
    let installed = dir.path().join("data/bash-completion/completions/fjo");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&installed, &script.stdout).unwrap();
    let row = |out: &std::process::Output| -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array().unwrap().iter().find(|c| c["name"] == "completion").cloned().unwrap()
    };
    let args = ["doctor", "--offline", "--json", "name,status,fix"];
    let current = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!(current["status"], "ok", "{current}");
    // With a line of the user's own under it, it is still this version's.
    let changed = format!("{}alias f=fjo\n", text(&script.stdout));
    std::fs::write(&installed, &changed).unwrap();
    let current = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!(current["status"], "ok", "{current}");
    // Of another version, writing it again would lose that line.
    let older = |script: &str| script.replace(env!("CARGO_PKG_VERSION"), "0.0.1");
    std::fs::write(&installed, older(&changed)).unwrap();
    let mine = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!((&mine["status"], mine["fix"].is_null()), (&"warning".into(), true), "{mine}");
    std::fs::write(&installed, older(&text(&script.stdout))).unwrap();
    let stale = row(&cmd(dir.path()).args(args).output().unwrap());
    assert_eq!(stale["status"], "warning", "{stale}");
    // `fjo`, or this executable's path when the `fjo` on PATH is another file.
    let fix = stale["fix"].as_str().unwrap();
    let fjo = assert_cmd::cargo::cargo_bin("fjo");
    let program = fjo.to_string_lossy();
    assert!(
        fix.starts_with("fjo completion bash > ")
            || fix.starts_with(&format!("{program} completion bash > ")),
        "{stale}"
    );
}

/// Bug this prevents: every TAB reading the keyring (a D-Bus round trip, perhaps a dialog) on a
/// line that was never going to ask the instance. With `api_completion` off, the credential is
/// not looked for at all; with it on, it is (which is what shows the test can tell).
#[cfg(unix)]
#[test]
fn completion_reads_no_credential_when_it_will_not_ask() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    let entry = host_entry(&stub, PLANTED).replace("token = '", "# token = '");
    write_hosts(
        dir.path(),
        &stub,
        &[entry.replace("credential_store = \"file\"", "credential_store = \"keyring\"")],
    );
    let repo = checkout(dir.path(), &stub);
    // A session bus that counts who knocks and answers nobody.
    let socket = dir.path().join("bus");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let knocks = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&knocks);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(stream);
        }
    });
    let bus = format!("unix:path={}", socket.display());
    let run = |disabled: bool| {
        let config = if disabled { "api_completion = \"disabled\"\n" } else { "" };
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let mut c = cmd(dir.path());
        c.current_dir(&repo)
            .env_remove("FJO_CREDENTIAL_STORE")
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .env("FJO_COMPLETE", "fish")
            .args(["--", "fjo", "issue", "view", ""]);
        c.output().unwrap()
    };
    let out = run(true);
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    assert_eq!(knocks.load(Ordering::SeqCst), 0, "the keyring was read with api_completion off");
    run(false);
    assert!(knocks.load(Ordering::SeqCst) > 0, "the test cannot see a keyring read");
}

/// Bug this prevents: a program completion runs (git) inheriting `FJO_COMPLETE`, so a `fjo` it
/// started would answer as a completion engine instead of running.
#[cfg(unix)]
#[test]
fn programs_completion_runs_do_not_inherit_the_request() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let repo = checkout(dir.path(), &stub);
    let real_git = String::from_utf8(
        fjo_testenv::command("sh").args(["-c", "command -v git"]).output().unwrap().stdout,
    )
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let seen = dir.path().join("seen");
    let shim = bin.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho \"[${{FJO_COMPLETE-unset}}]\" >> '{}'\nexec '{}' \"$@\"\n",
            seen.display(),
            real_git.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("PATH", path)
        .env("FJO_COMPLETE", "fish")
        .args(["--", "fjo", "branch", "view", ""])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let calls = std::fs::read_to_string(&seen).unwrap_or_default();
    assert!(!calls.is_empty(), "completion ran no git, so the test proves nothing");
    assert!(calls.lines().all(|l| l == "[unset]"), "{calls}");
}

/// Complete `line` in a real bash with fjo's own script loaded: `COMP_WORDS` split at bash's
/// break characters as readline splits them, and `COMPREPLY` printed one per line.
#[cfg(unix)]
fn bash_tab(dir: &Path, cwd: &Path, line: &str) -> Vec<String> {
    let fjo = assert_cmd::cargo::cargo_bin("fjo");
    let bin = fjo.parent().unwrap().display().to_string();
    let script = r#"eval "$(fjo completion bash)"
line="$1"
COMP_LINE="$line"; COMP_POINT=${#line}
# Split as readline does: whitespace, and each break character as a word of its own.
read -r -a COMP_WORDS <<< "$(printf '%s' "$line" | sed -E 's/([:=@])/ \1 /g')"
[[ "$line" == *" " ]] && COMP_WORDS+=("")
COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 ))
COMP_TYPE=9
_fjo_complete fjo "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
printf '%s\n' "${COMPREPLY[@]}""#;
    let out = fjo_testenv::command("bash")
        .args(["--norc", "--noprofile", "-c", script, "bash", line])
        .current_dir(cwd)
        .env("PATH", format!("{bin}:{}", std::env::var("PATH").unwrap_or_default()))
        .env("FJO_CONFIG_DIR", dir)
        .env("FJO_CREDENTIAL_STORE", "file")
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("FJO_HOST")
        .env_remove("FJO_TOKEN")
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    text(&out.stdout).lines().map(str::to_owned).filter(|l| !l.is_empty()).collect()
}

/// Bug this prevents: bash splitting `-R 127.0.0.1:PORT/o/r` at `:` and `--json=num` at `=`, so
/// fjo read the wrong words, and handing back whole values readline puts after the break.
#[cfg(unix)]
#[test]
fn bash_reads_values_with_colons_and_equals_whole() {
    let dir = tempfile::tempdir().unwrap();
    let stub = Stub::healthy();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let line = format!("fjo -R {}/o/r issue view ", stub.name());
    assert!(bash_tab(dir.path(), dir.path(), &line).contains(&"7".to_owned()));
    assert_eq!(bash_tab(dir.path(), dir.path(), "fjo issue list --json=numb"), ["number"]);
    // A host with a port: readline keeps `127.0.0.1:`, and the candidate is the rest.
    let (address, port) = stub.name().rsplit_once(':').unwrap();
    let found = bash_tab(dir.path(), dir.path(), &format!("fjo --host {address}:"));
    assert_eq!(found, [port]);
}

/// `--login` completes the logins of the host the command would use, here the checkout's, not
/// the active one.
#[test]
fn login_completes_for_the_host_the_command_would_use() {
    let dir = tempfile::tempdir().unwrap();
    let active = Stub::healthy();
    let checkout_host = Stub::healthy();
    let other = host_entry(&checkout_host, PLANTED).replace("tester", "other-login");
    write_hosts(dir.path(), &active, &[host_entry(&active, PLANTED), other]);
    let repo = checkout(dir.path(), &checkout_host);
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("FJO_COMPLETE", "fish")
        .args(["--", "fjo", "--login", ""])
        .output()
        .unwrap();
    let found = text(&out.stdout);
    assert!(found.lines().any(|l| l.starts_with("other-login")), "{found}");
    assert!(!found.contains("tester"), "{found}");
}

/// The checkout's remotes are offered as `-R` takes them: `owner/name` on the host the command
/// would use, `host/owner/name` on another saved host.
#[test]
fn checkout_repositories_on_another_host_carry_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = Stub::healthy();
    let second = Stub::healthy();
    write_hosts(dir.path(), &first, &[host_entry(&first, PLANTED), host_entry(&second, PLANTED)]);
    let repo = checkout(dir.path(), &first);
    let git = fjo_testenv::git()
        .args(["remote", "add", "upstream", &format!("{}/them/r.git", second.base)])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(git.success());
    std::fs::write(dir.path().join("config.toml"), "api_completion = \"disabled\"\n").unwrap();
    let out = cmd(dir.path())
        .current_dir(&repo)
        .env("FJO_COMPLETE", "fish")
        .args(["--", "fjo", "repo", "view", ""])
        .output()
        .unwrap();
    let found: Vec<String> =
        text(&out.stdout).lines().map(|l| l.split('\t').next().unwrap_or("").to_owned()).collect();
    // Resolution prefers `upstream`, so its host is the one the command would use: its
    // repository is bare, and `origin`'s carries its host.
    assert!(found.contains(&"them/r".to_owned()), "{found:?}");
    assert!(found.contains(&format!("{}/o/r", first.name())), "{found:?}");
}

/// Remotes that rank the same and are on two saved instances leave open which one the checkout is
/// on: completion asks neither, and says nothing, and the doctor names both and how to choose.
#[test]
fn remotes_on_two_instances_are_reported_and_neither_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (Stub::healthy(), Stub::healthy());
    write_hosts(dir.path(), &first, &[host_entry(&first, PLANTED), host_entry(&second, PLANTED)]);
    let repo = checkout(dir.path(), &first);
    let git = |args: &[&str]| {
        let done = fjo_testenv::git()
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status();
        assert!(done.unwrap().success(), "{args:?}");
    };
    git(&["remote", "rename", "origin", "one"]);
    git(&["remote", "add", "two", &format!("{}/them/r.git", second.base)]);
    for line in [&["fjo", "issue", "view", ""][..], &["fjo", "user", "view", "a"]] {
        let out = tab(dir.path(), &repo, line);
        assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    }
    assert!(first.seen().is_empty() && second.seen().is_empty(), "{:?}", first.seen());
    let (rows, _) = doctor(dir.path(), &repo, &[], &["--offline"]);
    let (status, detail, fix) = row(&rows, "host");
    assert_eq!((status.as_str(), fix.as_str()), ("warning", ""), "{rows}");
    for said in [format!("{}/o/r", first.name()), format!("{}/them/r", second.name())] {
        assert!(detail.contains(&said), "{detail}");
    }
    assert!(detail.contains("-R HOST/OWNER/NAME"), "{detail}");
}

/// Bug this prevents: an alias saved before fjo had a command of the same name (`doctor`)
/// silently replacing the new command. The command runs, the alias is reported once with how to
/// rename it, and completion neither expands nor offers it.
#[test]
fn an_alias_a_new_command_shadows_is_reported_and_not_expanded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[aliases]\ndoctor = \"pr list\"\nd = \"doctor --offline\"\n",
    )
    .unwrap();
    let out = cmd(dir.path())
        .args(["doctor", "--offline", "--json", "name,status,detail,fix"])
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(stderr.matches("the alias doctor is never used").count(), 1, "{stderr}");
    assert!(stderr.contains("fjo alias delete doctor"), "{stderr}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor ran");
    let config = v.as_array().unwrap().iter().find(|c| c["name"] == "config").unwrap();
    assert!(config["detail"].as_str().unwrap().contains("alias doctor"), "{v}");
    // Its fix is both steps: save it under a free name, then remove it.
    assert_eq!(
        config["fix"].as_str(),
        Some("fjo alias set doctor-alias 'pr list'; fjo alias delete doctor"),
        "{v}"
    );
    // Reached through another alias, the command still wins, and says so.
    let out = cmd(dir.path()).args(["d", "--json", "name"]).output().unwrap();
    assert!(text(&out.stderr).contains("the alias doctor is never used"), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor ran");
    assert!(v.as_array().unwrap().iter().any(|c| c["name"] == "instance"), "{v}");

    let out =
        cmd(dir.path()).env("FJO_COMPLETE", "fish").args(["--", "fjo", "doc"]).output().unwrap();
    assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    let found = text(&out.stdout);
    assert!(found.lines().any(|l| l.starts_with("doctor\t") && !l.contains("alias:")), "{found}");
}

/// Label names a server might hold, each of which a shell would split, expand or run as it stands.
#[cfg(unix)]
const HOSTILE: &[&str] = &[
    "a good first",
    "b's",
    "c\"quoted\"",
    "d\\e",
    "f`touch pwned`",
    "g$(touch pwned)",
    "h$HOME",
    "i!x",
    "j*",
    "k[a-z]?",
    "l{a,b}",
    "m;touch pwned",
    "n&touch pwned",
    "o|tee pwned",
    "p>pwned",
    "q ~ # ^",
    "größe",
];

/// A stub whose repository has the labels [`HOSTILE`], and three a shell is never handed: two that
/// cannot be typed and one that would be a flag.
#[cfg(unix)]
fn hostile_labels() -> Stub {
    let names = HOSTILE.iter().chain(&["two\nlines", "\u{1b}[31mred", "--force"]);
    let labels: Vec<_> = names.map(|name| serde_json::json!({ "name": name })).collect();
    let labels = serde_json::Value::from(labels).to_string();
    Stub::start(&[("/api/v1/repos/o/r/labels", 200, &labels)])
}

/// What `shell` makes of `line`, whose program is a function that prints its last argument. A name
/// that ran anything would leave a file in `dir`.
#[cfg(unix)]
fn last_argument(shell: &str, script: &str, dir: &Path, line: &str) -> String {
    let bare: &[&str] = if shell == "fish" { &["--no-config"] } else { &[] };
    let out = fjo_testenv::command(shell)
        .args(bare)
        .args(["-c", script, line])
        .current_dir(dir)
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{line}: {}", text(&out.stderr));
    text(&out.stdout)
}

/// Whether `shell` is here to be asked; the tests that ask it say so when it is not. It is asked
/// for its version alone, which runs nothing of the user's own configuration.
#[cfg(unix)]
fn has_shell(shell: &str) -> bool {
    let found = fjo_testenv::command(shell).arg("--version").output();
    let found = found.is_ok_and(|out| out.status.success());
    if !found {
        eprintln!("skipped: no {shell} on this machine");
    }
    found
}

/// Bug this prevents: a name a server chose running a command, or reaching fjo as other words,
/// once bash has inserted it: bash inserts a candidate as it is, so fjo quotes it for the place it
/// goes to. bash is asked here to read back each one.
#[cfg(unix)]
#[test]
fn bash_reads_back_every_name_a_server_sent() {
    let dir = tempfile::tempdir().unwrap();
    let stub = hostile_labels();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let here = tempfile::tempdir().unwrap();
    // What `j*` would become if anything took it for a pattern.
    std::fs::write(here.path().join("jam"), "").unwrap();
    let repo = format!("-R {}/o/r", stub.name());
    for flag in ["--add-label ", "--add-label="] {
        for quote in ["", "\"", "'"] {
            let typed = format!("fjo {repo} issue edit 7 {flag}{quote}");
            let found = bash_tab(dir.path(), here.path(), &typed);
            let read: Vec<String> = found
                .iter()
                .map(|candidate| {
                    let line = format!("{typed}{candidate}{quote}");
                    let script = "fjo() { printf %s \"${@: -1}\"; }; eval \"$0\"";
                    let last = last_argument("bash", script, here.path(), &line);
                    last.strip_prefix(flag).map_or(last.clone(), str::to_owned)
                })
                .collect();
            // After `--flag=` even a name that starts with a dash is a value.
            let mut wanted = HOSTILE.to_vec();
            wanted.extend(flag.ends_with('=').then_some("--force"));
            assert_eq!(read, wanted, "{typed}");
        }
    }
    assert!(!here.path().join("pwned").exists(), "a name ran as a command");
}

/// The same of fish, which quotes what it inserts itself.
#[cfg(unix)]
#[test]
fn fish_reads_back_every_name_a_server_sent() {
    if !has_shell("fish") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let stub = hostile_labels();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let here = tempfile::tempdir().unwrap();
    std::fs::write(here.path().join("jam"), "").unwrap();
    let typed = format!("fjo -R {}/o/r issue edit 7 --add-label ", stub.name());
    let script = "fjo completion fish | source; complete --escape -C $argv[1]";
    let complete = |line: &str| {
        let bin = Path::new(env!("CARGO_BIN_EXE_fjo")).parent().unwrap().display().to_string();
        let out = fjo_testenv::command("fish")
            .args(["--no-config", "-c", script, line])
            .current_dir(here.path())
            .env("PATH", format!("{bin}:{}", std::env::var("PATH").unwrap_or_default()))
            .env("FJO_CONFIG_DIR", dir.path())
            .env("FJO_CREDENTIAL_STORE", "file")
            .env("HOME", dir.path())
            .env_remove("FJO_HOST")
            .env_remove("FJO_TOKEN")
            .output()
            .unwrap();
        assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
        text(&out.stdout).lines().map(|l| l.split('\t').next().unwrap().to_owned()).collect()
    };
    let found: Vec<String> = complete(&typed);
    let read: Vec<String> = found
        .iter()
        .map(|candidate| {
            let script = "function fjo; printf %s $argv[-1]; end; eval $argv[1]";
            last_argument("fish", script, here.path(), &format!("{typed}{candidate}"))
        })
        .collect();
    let sorted = |mut names: Vec<String>| {
        names.sort();
        names
    };
    let wanted = HOSTILE.iter().map(|n| (*n).to_owned()).collect();
    assert_eq!(sorted(read), sorted(wanted));
    // Half typed in quotes, it is still found.
    assert_eq!(complete(&format!("{typed}\"a goo")), ["\"a good first\""]);
    assert!(!here.path().join("pwned").exists(), "a name ran as a command");
}

/// Bug this prevents: an error on the prompt at each TAB once `fjo` is gone, or is one from before
/// the script.
#[cfg(unix)]
#[test]
fn fish_says_nothing_when_fjo_is_gone_or_older() {
    use std::os::unix::fs::PermissionsExt;
    if !has_shell("fish") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = cmd(dir.path()).args(["completion", "fish"]).output().unwrap().stdout;
    std::fs::write(dir.path().join("fjo.fish"), script).unwrap();
    let older = dir.path().join("older");
    std::fs::create_dir(&older).unwrap();
    std::fs::write(older.join("fjo"), "#!/bin/sh\necho 'error: no such option' >&2\nexit 2\n")
        .unwrap();
    std::fs::set_permissions(older.join("fjo"), std::fs::Permissions::from_mode(0o755)).unwrap();
    for path in [dir.path(), &older] {
        let out = fjo_testenv::command("fish")
            .args([
                "--no-config",
                "-c",
                "source fjo.fish; set PATH $argv[1]; complete -C 'fjo iss'",
            ])
            .arg(path)
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .output()
            .unwrap();
        assert_eq!((text(&out.stdout), text(&out.stderr)), (String::new(), String::new()));
    }
}

/// PowerShell itself, with fjo's script loaded: `$script` completes each line at its `|`.
/// Bugs this prevents, each once in the script clap generates: a TAB carrying out a redirection or
/// a `$(…)` on the line, a quote still open leaving the variable set for the rest of the session,
/// and a command that is not the first on the line completed at the wrong word.
#[cfg(unix)]
#[test]
fn powershell_completes_what_is_typed_and_runs_none_of_it() {
    if !has_shell("pwsh") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let stub = hostile_labels();
    write_hosts(dir.path(), &stub, &[host_entry(&stub, PLANTED)]);
    let here = tempfile::tempdir().unwrap();
    std::fs::write(here.path().join("keep.txt"), "kept").unwrap();
    let driver = r#"
fjo completion powershell | Out-String | Invoke-Expression
Remove-Variable LASTEXITCODE -Scope Global
$typed = 'fjo issue cre'
$null = [System.Management.Automation.CommandCompletion]::CompleteInput($typed, $typed.Length, $null)
$made = Test-Path Variable:global:LASTEXITCODE
$global:LASTEXITCODE = 7
foreach ($line in [IO.File]::ReadAllLines("$PSScriptRoot/lines")) {
    $at = $line.IndexOf('|')
    $typed = $line.Remove($at, 1)
    $r = & {
        Set-StrictMode -Version Latest
        [System.Management.Automation.CommandCompletion]::CompleteInput($typed, $at, $null)
    }
    $read = foreach ($match in $r.CompletionMatches) {
        $whole = $typed.Remove($r.ReplacementIndex, $r.ReplacementLength)
        $whole = $whole.Insert($r.ReplacementIndex, $match.CompletionText)
        $tokens = $errors = $null
        $ast = [System.Management.Automation.Language.Parser]::ParseInput($whole, [ref]$tokens, [ref]$errors)
        $command = $ast.EndBlock.Statements[-1].PipelineElements[0]
        $last = $command.CommandElements[-1]
        if ($errors) { "ERROR $whole" } elseif ($null -ne $last.Value) { $last.Value } else { $last.Extent.Text }
    }
    ConvertTo-Json -Compress @{ line = $line; read = @($read); left = "$env:FJO_COMPLETE$env:_FJO_COMP_WORDS"; code = $LASTEXITCODE; made = $made; errors = $global:Error.Count }
}
"#;
    std::fs::write(dir.path().join("driver.ps1"), driver).unwrap();
    let edit = format!("fjo -R {}/o/r issue edit 7", stub.name());
    let lines = [
        format!("{edit} --add-label |"),
        format!("{edit} --add-label=|"),
        format!("{edit} --add-label \"|"),
        format!("{edit} --add-label 'a go|"),
        format!("{edit} --add-label \"b'|"),
        format!("$x = 1; {edit} --add-label a|"),
        format!("{edit} > keep.txt $(New-Item ran) (New-Item ran) --add-label a|"),
        "fjo issue list --json title,numb|".to_owned(),
        "fjo issue list --json=title,numb|".to_owned(),
        "fjo issue cre| --title x".to_owned(),
        "fjo issue create --title \"Fix|".to_owned(),
        "fjo issue list --json \"$x,ti|".to_owned(),
        "fjo issue list --json=$x,ti|".to_owned(),
        format!("{edit} --add-label \"$x|"),
        format!("{edit} --add-label='a go|"),
        format!("{edit} --add-label 'a go'|"),
    ];
    std::fs::write(dir.path().join("lines"), lines.join("\n")).unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_fjo")).parent().unwrap().display().to_string();
    let mut shell = Command::from_std(fjo_testenv::command("pwsh"));
    shell
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"])
        .arg(dir.path().join("driver.ps1"));
    let out = shell
        .envs(kept_in(dir.path()))
        .env("PATH", format!("{bin}:{}", std::env::var("PATH").unwrap()))
        .env("FJO_CONFIG_DIR", dir.path())
        .env("FJO_CREDENTIAL_STORE", "file")
        .env("HOME", dir.path())
        .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
        .env("POWERSHELL_UPDATECHECK", "Off")
        .env_remove("FJO_COMPLETE")
        .current_dir(here.path())
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let answers: Vec<serde_json::Value> =
        said.lines().map(|l| serde_json::from_str(l).expect("one answer a line")).collect();
    let read = |at: usize| -> Vec<String> {
        let read = answers[at]["read"].as_array().unwrap();
        read.iter().map(|v| v.as_str().unwrap_or_default().to_owned()).collect()
    };
    assert_eq!(answers.len(), lines.len(), "{said}");
    assert!(answers.iter().all(|a| a["left"] == "" && a["code"] == 7), "{said}");
    assert_eq!(read(0), HOSTILE, "{said}");
    let attached: Vec<String> = HOSTILE.iter().map(|n| format!("--add-label={n}")).collect();
    let offered: Vec<String> = read(1).into_iter().filter(|n| !n.ends_with("--force")).collect();
    assert_eq!(offered, attached, "{said}");
    assert_eq!(read(2), HOSTILE, "{said}");
    assert_eq!((read(3), read(4)), (vec![HOSTILE[0].to_owned()], vec![HOSTILE[1].to_owned()]));
    assert_eq!((read(5), read(6)), (read(3), read(3)), "{said}");
    assert_eq!(read(7), ["title,number"], "{said}");
    assert_eq!(read(8), ["--json=title,number"], "{said}");
    assert!(answers[9]["read"].to_string().contains("x"), "{said}");
    // PowerShell replaces such a string whole, and only it knows what is in the variable.
    assert!(read(11).is_empty() && read(13).is_empty(), "{said}");
    assert_eq!(read(12), ["--json=$x,title"], "{said}");
    assert_eq!((read(14), read(15)), (vec![attached[0].clone()], read(3)), "{said}");
    assert!(answers.iter().all(|a| a["made"] == false && a["errors"] == 0), "{said}");
    let left: Vec<_> =
        std::fs::read_dir(here.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["keep.txt"], "a TAB ran something on the line");
    assert_eq!(std::fs::read_to_string(here.path().join("keep.txt")).unwrap(), "kept");
}
