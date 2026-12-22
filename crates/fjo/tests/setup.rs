//! The setup surface, driven as a process: `auth`, `config`, `alias`, `completion`, `status`.
//!
//! Everything here runs the real executable, because the properties under test are properties of a
//! *process*: the mode of a file it wrote, which stream a secret did or did not reach, the exit
//! code, and — for the alias loop — that it terminates at all. None of those is observable from a
//! unit test.
//!
//! Nothing here touches the network. Where a host is configured it is deliberately one nothing
//! answers on, or one with no credential at all, so the interesting assertion is reached before a
//! socket would be.

use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

mod common;
use common::kept_in;

/// A token that is easy to grep for and obviously not real.
const PLANTED_TOKEN: &str = "f1cc0nly-planted-token-9d2b7a4e";

/// Every environment variable that could otherwise leak the developer's own setup — or their real
/// keyring — into a test.
///
/// `FJO_CREDENTIAL_STORE=file` is not laziness: without it these tests would probe the developer's
/// login keyring, which is both slow and rude.
fn cmd(dir: &Path) -> Command {
    let mut c = Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("FJO_CONFIG_DIR", dir)
        .envs(kept_in(dir))
        .env("FJO_CREDENTIAL_STORE", "file")
        .env("FJO_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env_remove("FJO_HOST")
        .env_remove("FORGEJO_HOST")
        .env_remove("FJO_TOKEN")
        .env_remove("FORGEJO_TOKEN")
        .env_remove("FJO_USER")
        .env_remove("FORGEJO_USER")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("FJO_FORCE_TTY")
        .env_remove("CLICOLOR_FORCE")
        // What `config list` reports as deciding a setting: nothing of whoever runs the tests.
        .env("GIT_CONFIG_GLOBAL", dir.join("no-gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for var in ["BROWSER", "EDITOR", "FJO_EDITOR", "FJO_PAGER", "GIT_EDITOR", "PAGER", "VISUAL"] {
        c.env_remove(var);
    }
    c.timeout(Duration::from_secs(30));
    c
}

/// The same, but pretending stdout is an 80-column terminal, so the human renderers run.
fn tty(dir: &Path) -> Command {
    let mut c = cmd(dir);
    c.env("FJO_FORCE_TTY", "80");
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

/// A `hosts.toml` naming one host and one login, with the token in the file store.
///
/// Port 1 is used deliberately: nothing listens there, so any test that got as far as a request
/// would fail loudly rather than silently talking to something.
fn with_file_token(dir: &Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        format!(
            "active = \"localhost:1\"\n\
             \n\
             [[hosts]]\n\
             name = \"localhost:1\"\n\
             url = \"http://localhost:1\"\n\
             active_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\
             \n\
             [[hosts.logins]]\n\
             user = \"perf3ct\"\n\
             token = \"{PLANTED_TOKEN}\"\n\
             scopes = [\"read:repository\", \"write:issue\"]\n"
        ),
    )
    .expect("write hosts.toml");
}

/// A refresh token that is easy to grep for, and must never appear on any stream.
const PLANTED_REFRESH: &str = "f1cc0nly-planted-refresh-4b8e2c7d";

/// A `hosts.toml` holding an OAuth session in the file store.
///
/// The expiry is far in the future on purpose: a session about to lapse would be refreshed, and
/// these tests must not reach the network. Port 1 keeps that honest — nothing listens there, so
/// a test that did try would fail loudly.
fn with_oauth_session(dir: &Path) {
    // A TOML literal string, so the JSON's own quotes need no escaping.
    let blob = format!(
        concat!(
            r#"{{"v":1,"kind":"oauth2","access_token":"{}","refresh_token":"{}","#,
            r#""expires_at":"2099-01-01T00:00:00Z","#,
            r#""client_id":"a4792ccc-144e-407e-86c9-5e7d8d9c3269","#,
            r#""token_endpoint":"http://localhost:1/login/oauth/access_token"}}"#,
        ),
        PLANTED_TOKEN, PLANTED_REFRESH,
    );
    std::fs::write(
        dir.join("hosts.toml"),
        format!(
            "active = \"localhost:1\"\n\
             \n\
             [[hosts]]\n\
             name = \"localhost:1\"\n\
             url = \"http://localhost:1\"\n\
             active_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\
             \n\
             [[hosts.logins]]\n\
             user = \"perf3ct\"\n\
             kind = \"oauth2\"\n\
             token = '{blob}'\n"
        ),
    )
    .expect("write hosts.toml");
}

/// A host with a recorded login but no credential anywhere.
fn without_any_token(dir: &Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        "active = \"git.example.org\"\n\
         \n\
         [[hosts]]\n\
         name = \"git.example.org\"\n\
         url = \"https://git.example.org\"\n\
         active_login = \"perf3ct\"\n\
         credential_store = \"env\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"perf3ct\"\n\
         scopes = [\"read:repository\", \"write:issue\"]\n",
    )
    .expect("write hosts.toml");
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("hosts.toml exists").permissions().mode() & 0o777
}

// ------------------------------------------------------------------------------------- auth

/// The single most important test in this file, and the reason `--show-token` does not exist.
///
/// Bug it prevents: a token reaching `auth status` output. That output is what people paste into
/// bug reports, screenshots and chat, so one convenience field there turns every such paste into a
/// leaked credential. Both streams are checked, because a "helpful" diagnostic on stderr leaks just
/// as thoroughly as a column on stdout.
#[test]
fn auth_status_never_prints_the_token_on_either_stream() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = tty(dir.path()).args(["auth", "status"]).output().expect("fjo runs");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(PLANTED_TOKEN), "token on stdout:\n{stdout}");
    assert!(!stderr.contains(PLANTED_TOKEN), "token on stderr:\n{stderr}");
    // ...while still being a useful report: it found the login, said where the token lives, and
    // pointed at the one command that will print it.
    assert!(stdout.contains("perf3ct"), "{stdout}");
    assert!(stdout.contains("hosts.toml"), "{stdout}");
    assert!(stdout.contains("Token: hidden"), "{stdout}");
}

/// Bug it prevents: a host saved, by hand, under a name written as a URL with a token in it, that
/// name printed wherever the host is named, `auth status` first. The name is used without the
/// credentials, and the one warning about them masks them.
#[test]
fn auth_status_never_prints_credentials_saved_in_a_host_name() {
    let dir = tmp();
    with_file_token(dir.path());
    let path = dir.path().join("hosts.toml");
    let named = "http://me:N4m3T0k3n@localhost:1";
    let text =
        std::fs::read_to_string(&path).unwrap().replace("\"localhost:1\"", &format!("\"{named}\""));
    std::fs::write(&path, text).unwrap();
    for args in [&["auth", "status"][..], &["auth", "status", "--json", "host,login"]] {
        let out = tty(dir.path()).args(args).output().expect("fjo runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("N4m3T0k3n"), "{args:?}: credentials on stdout:\n{stdout}");
        assert!(!stderr.contains("N4m3T0k3n"), "{args:?}: credentials on stderr:\n{stderr}");
        assert!(stdout.contains("localhost:1"), "{args:?}: {stdout}");
        assert_eq!(stderr.matches("with credentials in its name").count(), 1, "{stderr}");
    }
}

/// `--json` must not become a back door around the previous test.
#[test]
fn auth_status_json_has_no_token_field_at_all() {
    let dir = tmp();
    with_file_token(dir.path());
    // Bare `--json` lists what can be selected. If a token were selectable it would be here.
    let out = cmd(dir.path()).args(["auth", "status", "--json"]).output().expect("fjo runs");
    let listed = String::from_utf8_lossy(&out.stdout);
    for forbidden in ["token\n", "password", "secret"] {
        assert!(!listed.contains(forbidden), "{forbidden:?} is selectable:\n{listed}");
    }
    assert!(listed.contains("token_source"), "where it lives is still selectable:\n{listed}");

    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login,token_source,authenticated"])
        .output()
        .expect("fjo runs");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(!json.contains(PLANTED_TOKEN), "{json}");
}

/// Bug this prevents: a `hosts.toml` warning ending in the generic `fjo --help` remedy, which
/// cannot clear it. Each says what does: the file to remove a saved name's credentials from, and
/// the logouts that remove an entry whose name no longer reads as a host. A warning is never a
/// JSON error report, so `FJO_ERROR_FORMAT=json` leaves both as they are.
#[test]
fn each_hosts_toml_warning_names_its_own_fix() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[
            ("http://me:N4m3T0k3n@localhost:1", "http://localhost:1"),
            ("not a host", "https://h.example"),
        ],
        None,
    );
    let path = dir.path().join("hosts.toml");
    let mut seen = Vec::new();
    for format in ["text", "json"] {
        let out = cmd(dir.path())
            .env("FJO_ERROR_FORMAT", format)
            .args(["config", "get", "pager", "--host", "localhost:1"])
            .output()
            .expect("fjo runs");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{format}: {stderr}");
        assert!(!stderr.contains("fjo --help"), "{format}: {stderr}");
        assert!(!stderr.contains("N4m3T0k3n"), "{format}: {stderr}");
        let credentials = format!(
            "what to do:\n  remove the credentials from `http://<redacted>@localhost:1` in {}\n  \
             a token belongs in fjo auth login --host localhost:1\n",
            path.display()
        );
        assert!(stderr.contains(&credentials), "{format}: {stderr}");
        let unreadable = "what to do:\n  rename or remove the entry with \
                          fjo auth logout --host 'not a host' --login perf3ct\n";
        assert!(stderr.contains(unreadable), "{format}: {stderr}");
        seen.push(stderr);
    }
    assert_eq!(seen[0], seen[1], "a warning reads the same under FJO_ERROR_FORMAT=json");
}

/// Bug this prevents: a saved name with credentials in it that does not read as a host renamed to
/// its masked form, which no command could select, so the logout its warning named failed. It is
/// kept as written and printed masked everywhere (a listing, `--json`), and the logout its one
/// warning names, carrying the masked form, removes it.
#[test]
fn a_masked_name_that_is_not_a_host_is_logged_out_as_printed() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("https://u:Ab7k/Cd9Xy@h.example", "https://h.example")], None);
    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login"])
        .output()
        .expect("fjo runs");
    let (stdout, stderr) =
        (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!format!("{stdout}{stderr}").contains("Cd9Xy"), "{stdout}{stderr}");
    assert!(stdout.contains("\"https://<redacted>@h.example\""), "{stdout}");
    let logout = "fjo auth logout --host 'https://<redacted>@h.example' --login perf3ct";
    assert!(stderr.contains(&format!("rename or remove the entry with {logout}")), "{stderr}");
    assert!(!stderr.contains("remove the credentials from"), "only the logout: {stderr}");

    cmd(dir.path())
        .args(["auth", "logout", "--host", "https://<redacted>@h.example", "--yes"])
        .assert()
        .success()
        .stdout(contains("Logged perf3ct out of https://<redacted>@h.example"));
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!after.contains("h.example"), "{after}");
}

/// Bug this prevents: a saved name with credentials renamed onto another entry's name, so both
/// answered to one name and one logout removed both. The credential name is kept, printed
/// masked; its warning names the file and the logout that removes it alone, which does.
#[test]
fn a_name_with_credentials_colliding_with_another_entry_is_logged_out_alone() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[
            ("http://me:N4m3T0k3n@localhost:1", "http://localhost:1"),
            ("localhost:1", "http://localhost:1"),
        ],
        None,
    );
    let shown = "http://<redacted>@localhost:1";
    let out =
        cmd(dir.path()).args(["auth", "status", "--json", "host"]).output().expect("fjo runs");
    let (stdout, stderr) =
        (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!format!("{stdout}{stderr}").contains("N4m3T0k3n"), "{stdout}{stderr}");
    let fix = format!(
        "what to do:\n  remove the credentials from `{shown}` in {}\n  or remove the entry with \
         fjo auth logout --host '{shown}' --login perf3ct\n",
        dir.path().join("hosts.toml").display()
    );
    assert!(stderr.contains(&fix), "{stderr}");

    cmd(dir.path()).args(["auth", "logout", "--host", shown, "--yes"]).assert().success();
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!after.contains("N4m3T0k3n"), "{after}");
    assert!(after.contains("name = \"localhost:1\""), "the other entry stays: {after}");
}

/// Bug this prevents: a token in a file every local account can read.
///
/// Also covers the repair path: `Hosts::save` writes through a fresh 0600 temporary file plus
/// `rename`, so any command that touches `hosts.toml` fixes a file that had been left loose — which
/// is what makes the permission warning actionable in one step.
#[test]
#[cfg(unix)]
fn hosts_toml_is_written_mode_0600_and_a_loose_file_is_repaired() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tmp();
    with_file_token(dir.path());
    let path = dir.path().join("hosts.toml");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let out = cmd(dir.path())
        .args(["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"])
        .output()
        .expect("fjo runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    assert_eq!(mode_of(&path), 0o600, "hosts.toml must not be readable by other accounts");
    // The loose mode it started with is reported rather than silently fixed, because a token that
    // *was* world-readable may already have been read.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("can be read by other users"), "{stderr}");
}

/// Bug this prevents: `auth status --json` exiting non-zero when a host fails.
///
/// `gh` exits 0 there and scripts depend on it: the user asked for a machine-readable report and
/// received a correct one, so the *report* succeeded even though the host did not. Without `--json`
/// the failure is reported through the taxonomy, so a shell `if` still works.
#[test]
fn auth_status_reports_a_failure_but_exits_zero_under_json() {
    let dir = tmp();
    without_any_token(dir.path());

    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "host,login,authenticated,error"])
        .output()
        .expect("fjo runs");
    assert!(out.status.success(), "--json must exit 0; got {:?}", out.status.code());
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON even on failure");
    assert_eq!(json[0]["authenticated"], serde_json::json!(false), "{json}");
    assert!(json[0]["error"].is_string(), "the reason has to be in the payload: {json}");

    // The same state, without a machine flag, is a failure the shell can see.
    cmd(dir.path()).args(["auth", "status"]).assert().failure();
}

/// Two hosts that both fail, in a chosen order.
///
/// `broken_first` puts the unreachable host at the top of `hosts.toml`. The two failures are
/// deliberately of *different* kinds so the exit code names which one was reported: the host with
/// no credential anywhere fails with `NotAuthenticated` (exit 4) without touching the network,
/// while `localhost:1` — where nothing listens — fails to connect (exit 6).
///
/// The reachable-looking host also carries two logins, so the human report has a host whose
/// stanzas must stay adjacent.
fn two_failing_hosts(dir: &Path, broken_first: bool) {
    let no_token = "[[hosts]]\n\
         name = \"aaa.example.org\"\n\
         url = \"https://aaa.example.org\"\n\
         active_login = \"perf3ct\"\n\
         credential_store = \"file\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"perf3ct\"\n\
         scopes = [\"read:repository\"]\n\
         \n\
         [[hosts.logins]]\n\
         user = \"alice\"\n\
         scopes = [\"read:repository\"]\n";
    let unreachable = format!(
        "[[hosts]]\n\
         name = \"localhost:1\"\n\
         url = \"http://localhost:1\"\n\
         active_login = \"bob\"\n\
         credential_store = \"file\"\n\
         \n\
         [[hosts.logins]]\n\
         user = \"bob\"\n\
         token = \"{PLANTED_TOKEN}\"\n\
         scopes = [\"read:repository\"]\n"
    );
    let (first, second) = if broken_first {
        (unreachable.as_str(), no_token)
    } else {
        (no_token, unreachable.as_str())
    };
    std::fs::write(
        dir.join("hosts.toml"),
        format!("active = \"aaa.example.org\"\n\n{first}\n{second}"),
    )
    .expect("write hosts.toml");
}

/// Bug this prevents: the concurrent per-host checks deciding which failure the shell sees.
///
/// `auth status` checks every host at once now, because each iteration targets a *different*
/// server and one decommissioned entry used to burn its whole connect-timeout × retry budget
/// before the next host was tried. The order of the *results* is still `hosts.toml` order, and two
/// observable things depend on that: `write_human` opens a new stanza whenever the host changes,
/// so an interleaved result set prints a host header twice; and the process's error is the first
/// failing row's, so an interleaved result set hands a script whichever host happened to answer
/// first. That is precisely what `buffer_unordered` would do and `buffered` does not.
#[test]
fn auth_status_reports_the_first_host_in_the_file_when_several_fail() {
    for (broken_first, expected) in [(false, 4), (true, 6)] {
        let dir = tmp();
        two_failing_hosts(dir.path(), broken_first);
        let out = cmd(dir.path()).args(["auth", "status"]).output().expect("fjo runs");
        let stdout = String::from_utf8_lossy(&out.stdout);

        // (a) Stanza order follows the file, and each host opens exactly one stanza.
        let a = stdout.find("aaa.example.org (https://aaa.example.org)").expect(&stdout);
        let b = stdout.find("localhost:1 (http://localhost:1)").expect(&stdout);
        assert_eq!(a < b, !broken_first, "stanzas must follow hosts.toml order:\n{stdout}");
        for header in ["aaa.example.org (https://", "localhost:1 (http://"] {
            assert_eq!(
                stdout.matches(header).count(),
                1,
                "a host's rows must stay together, or its stanza opens twice:\n{stdout}"
            );
        }
        // Both logins of the multi-login host are reported, in the order the file lists them.
        let perf3ct = stdout.find("account perf3ct").expect(&stdout);
        let alice = stdout.find("account alice").expect(&stdout);
        assert!(perf3ct < alice, "logins must follow the file too:\n{stdout}");

        // (b) The first failing row is the one the exit code comes from: 4 when the host with no
        // credential leads, 6 when the unreachable one does.
        assert_eq!(
            out.status.code(),
            Some(expected),
            "broken_first={broken_first}\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Bug this prevents: a non-interactive `auth login` hanging on a prompt nobody can answer, or
/// failing with a message that does not name the flag to use instead.
#[test]
fn a_login_with_no_token_and_no_terminal_names_with_token() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "git.example.org"])
        .assert()
        .code(2)
        .stderr(contains("--with-token"));
}

/// The never-hang guarantee, and it is only observable as a process.
///
/// Bug this prevents: `--web` blocking forever on a loopback socket nothing will ever connect
/// to. On a build server, in a container, or over an SSH session with no browser, the redirect
/// cannot arrive, and a wait with no deadline is indistinguishable from a crash. The deadline is
/// what turns that into an error that names the way out.
///
/// The URL goes to stderr before any of that, because it is the one thing that unblocks a user
/// in every failure mode this command has.
#[test]
fn a_web_login_without_a_browser_prints_the_url_and_does_not_hang() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--timeout", "1"])
        .assert()
        .code(4)
        .stderr(contains("/login/oauth/authorize").and(contains("code_challenge_method=S256")));
}

/// `--no-browser` hands the reply back by hand, which needs somewhere to type. Without a
/// terminal it must say so rather than wait for input that cannot come.
#[test]
fn a_web_login_with_no_browser_and_no_terminal_says_so() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--no-browser"])
        .assert()
        .code(2)
        .stderr(contains("--no-browser"));
}

/// The two ways of logging in are alternatives, not a combination, and clap should say so
/// before anything touches the network.
#[test]
fn a_web_login_conflicts_with_a_token_login() {
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", "localhost:1", "--web", "--with-token"])
        .assert()
        .code(2)
        .stderr(contains("--web").and(contains("--with-token")));
}

/// `--host` is required when there is no terminal to ask on, and the message has to say so.
#[test]
fn a_login_with_no_host_and_no_terminal_names_host() {
    let dir = tmp();
    cmd(dir.path()).args(["auth", "login"]).assert().code(2).stderr(contains("--host"));
}

/// THE bug an OAuth session introduces to this command.
///
/// `auth token` used to print the stored value verbatim, which was right when every stored value
/// was a token. An OAuth session is stored as a document carrying *both* tokens, and the refresh
/// token is the session itself — an access token is one hour of it. Printing the document would
/// put the long-lived half on a terminal, in scrollback, and in whatever the user piped it into.
#[test]
fn auth_token_on_an_oauth_session_prints_the_access_token_and_not_the_refresh_token() {
    let dir = tmp();
    with_oauth_session(dir.path());
    let out = cmd(dir.path()).args(["auth", "token"]).assert().success().get_output().clone();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout.trim(), PLANTED_TOKEN, "the access token is what git and curl want");
    for stream in [&stdout, &stderr] {
        assert!(!stream.contains(PLANTED_REFRESH), "the refresh token escaped: {stream}");
        assert!(!stream.contains("\"v\":1"), "the stored document escaped: {stream}");
    }
}

/// `auth status` reads the credential store, not the advisory `kind` in hosts.toml, and must
/// report an OAuth session as one without letting any part of it reach the output.
#[test]
fn auth_status_reports_an_oauth_session_without_printing_it() {
    let dir = tmp();
    with_oauth_session(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "status", "--json", "credential_kind,expires_at,login"])
        .output()
        .expect("fjo runs");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("oauth2"), "{stdout}");
    assert!(stdout.contains("2099-01-01"), "the expiry is useful and is not a secret: {stdout}");
    assert!(!stdout.contains(PLANTED_REFRESH), "{stdout}");
    assert!(!stdout.contains(PLANTED_TOKEN), "{stdout}");
}

/// Logging out of an OAuth session must remove the whole document. This is the payoff of storing
/// it as one value: there is no second key to forget and no way to leave a live refresh token
/// behind.
#[test]
fn auth_logout_removes_the_whole_oauth_session() {
    let dir = tmp();
    with_oauth_session(dir.path());
    cmd(dir.path()).args(["auth", "logout", "--yes"]).assert().success();

    let left = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!left.contains(PLANTED_REFRESH), "a live refresh token survived logout: {left}");
    assert!(!left.contains(PLANTED_TOKEN), "{left}");
}

/// Bug this prevents: a logout on a machine without a keyring saying so once for each kind of
/// credential, with a login command for no host, and nothing of what the keyring still has.
#[cfg(target_os = "linux")]
#[test]
fn a_logout_without_a_keyring_says_once_what_may_be_left() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "logout", "--host", "localhost:1", "--yes"])
        .env_remove("FJO_CREDENTIAL_STORE")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .assert()
        .success();
    let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(said.matches("OS keyring is unavailable").count(), 1, "{said}");
    let settings = "http://localhost:1/user/settings/applications";
    for words in ["--host localhost:1", "delete the entry fjo:perf3ct@localhost:1", settings] {
        assert!(said.contains(words), "{words}: {said}");
    }
}

/// Bug this prevents: `auth logout` proceeding without confirmation in a script.
#[test]
fn logout_demands_yes_when_there_is_no_terminal() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["auth", "logout", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("--yes"));
    // ...and the credential is still there afterwards.
    assert!(
        std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap().contains(PLANTED_TOKEN)
    );
}

/// Logout removes the token *and* the login. Leaving either behind is a distinct bug: a token with
/// no login is unreachable dead weight, and a login with no token reports "you are not logged in"
/// on every later command without saying why.
#[test]
fn logout_removes_both_halves_of_the_credential() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["auth", "logout", "--host", "localhost:1", "--yes"])
        .assert()
        .success()
        .stdout(contains("Logged perf3ct out"));

    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap_or_default();
    assert!(!after.contains(PLANTED_TOKEN), "the token survived logout:\n{after}");
    assert!(!after.contains("perf3ct"), "the login survived logout:\n{after}");
}

/// Bug this prevents: `fjo auth logout` in a CI job whose host and token come from the
/// environment alone (no `hosts.toml`) taking the host it adopted for the run for a saved one with
/// no login, "removing" it from a file it was never in (and writing that file), and saying nothing
/// of the token that is still exported. Nothing is saved, so nothing is removed or written, and
/// the exported token is named.
#[test]
fn logout_of_a_host_from_the_environment_removes_nothing_and_names_the_token() {
    let dir = tmp();
    for (var, value) in
        [("FORGEJO_SERVER_URL", "http://127.0.0.1:1"), ("FJ_FALLBACK_HOST", "http://127.0.0.1:1")]
    {
        let out = cmd(dir.path())
            .env("FORGEJO_ACTIONS", "true")
            .env(var, value)
            .env("FORGEJO_TOKEN", PLANTED_TOKEN)
            .args(["auth", "logout", "--yes"])
            .output()
            .unwrap();
        let (stdout, stderr) =
            (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{var}: {stderr}");
        assert!(stdout.contains("nothing to remove"), "{var}: {stdout}");
        assert!(!stdout.contains("removed from hosts.toml"), "{var}: {stdout}");
        assert!(stderr.contains("a token is still exported"), "{var}: {stderr}");
        assert!(!stderr.contains(PLANTED_TOKEN), "{var}: {stderr}");
        assert!(!dir.path().join("hosts.toml").exists(), "{var}: hosts.toml was written");
    }
}

/// `auth token` is the one deliberate exit for a secret, and it must be exactly the token when
/// piped — no trailing newline, no banner — or `$(fjo auth token)` and `curl --config -` disagree.
#[test]
fn auth_token_prints_exactly_the_token_when_piped() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "token", "--host", "localhost:1"])
        .output()
        .expect("fjo runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), PLANTED_TOKEN);
    // The scrollback warning is for terminals only; in a pipe it would corrupt nothing but it
    // would be noise in every script that uses this.
    assert!(!String::from_utf8_lossy(&out.stderr).contains("scrollback"));
}

/// `setup-git` must name *this* executable, not the bare word `fjo`, and its `--dry-run` has to
/// print a line a reader can actually paste.
#[test]
fn setup_git_dry_run_shows_a_pasteable_git_config_command() {
    let dir = tmp();
    with_file_token(dir.path());
    let out = cmd(dir.path())
        .args(["auth", "setup-git", "--host", "localhost:1", "--dry-run"])
        .output()
        .expect("fjo runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("credential.http://localhost:1.helper"), "{stdout}");
    assert!(stdout.contains("auth git-credential"), "{stdout}");
    // The empty argument of the `--replace-all` step is quoted, or the line looks truncated.
    assert!(stdout.contains("--replace-all credential.http://localhost:1.helper ''"), "{stdout}");
    // Nothing was written: `--dry-run` means dry.
    assert!(!stdout.contains("git will now authenticate"), "{stdout}");
}

/// Bug this prevents: the dry run's `git config` lines printed on stdout while the `--output`
/// file the user named stayed empty.
#[test]
fn setup_git_dry_run_writes_its_report_to_output() {
    let dir = tmp();
    with_file_token(dir.path());
    let file = dir.path().join("setup-git.txt");
    let out = cmd(dir.path())
        .args(["auth", "setup-git", "--host", "localhost:1", "--dry-run", "--output"])
        .arg(&file)
        .output()
        .expect("fjo runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let written = std::fs::read_to_string(&file).unwrap();
    assert!(written.contains("credential.http://localhost:1.helper"), "{written}");
}

/// `fjo auth setup-git` with `extra`, whose global git configuration is `dir`'s `gitconfig` and
/// never that of whoever runs the tests.
fn setup_git(dir: &Path, extra: &[&str]) -> Command {
    let mut c = cmd(dir);
    c.args(["auth", "setup-git"]).args(extra);
    c.env("GIT_CONFIG_GLOBAL", dir.join("gitconfig")).env("GIT_CONFIG_NOSYSTEM", "1");
    c
}

/// Real git, on that same configuration: whether it succeeded, and the lines it printed.
fn git_config(dir: &Path, args: &[&str]) -> (bool, Vec<String>) {
    let out = fjo_testenv::git()
        .arg("config")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .output()
        .expect("git runs");
    let stdout = String::from_utf8(out.stdout).unwrap();
    (out.status.success(), stdout.lines().map(str::to_owned).collect())
}

const HELPER: &str = "credential.http://localhost:1.helper";

/// Bug this prevents: `--keep-helpers` wiping a password manager's helper, losing the entry that
/// `(` or `.` in a path makes a pattern of, or asking an earlier fjo, since moved, first.
#[test]
fn keep_helpers_replaces_only_fjos_own() {
    let dir = tmp();
    with_file_token(dir.path());
    let add = |v: &str| assert!(git_config(dir.path(), &["--global", "--add", HELPER, v]).0, "{v}");
    let helpers = || git_config(dir.path(), &["--global", "--get-all", HELPER]).1;
    let gh = "!/usr/bin/gh auth git-credential";
    for old in [gh, "!'/old (x86)/[1]/fjo' auth git-credential", "!/o/fjo auth git-credential"] {
        add(old);
    }
    add("store --file=/x+y");
    let said = setup_git(dir.path(), &["--keep-helpers"]).assert().success().get_output().clone();
    // git gives every helper what one of them answered.
    assert!(String::from_utf8_lossy(&said.stderr).contains("keeps a copy"), "{said:?}");
    let now = helpers();
    assert_eq!(now[..2], [gh, "store --file=/x+y"], "{now:?}");
    assert!(now.len() == 3 && now[2].ends_with("fjo auth git-credential"), "{now:?}");
    setup_git(dir.path(), &["--keep-helpers"]).assert().success();
    assert_eq!(helpers(), now, "a second run changes nothing");

    // The default replaces them all; keeping after it drops the entry that empties git's list.
    setup_git(dir.path(), &[]).assert().success();
    assert_eq!(helpers(), ["", &now[2]]);
    setup_git(dir.path(), &["--keep-helpers"]).assert().success();
    assert_eq!(helpers(), now[2..]);
}

/// Bug this prevents: `--local` writing the global configuration, or that of the directory fjo
/// was started in rather than the one `--cwd` names; or a repository looked for and not found
/// failing with git's own words.
#[test]
fn setup_git_local_writes_the_checkouts_configuration_alone() {
    let dir = tmp();
    with_file_token(dir.path());
    let work = tmp();
    setup_git(dir.path(), &["--local", "--cwd"])
        .arg(work.path())
        .env("GIT_CEILING_DIRECTORIES", work.path().parent().unwrap())
        .assert()
        .code(2)
        .stderr(contains("--cwd"));

    let init = fjo_testenv::git()
        .args(["init", "--quiet"])
        .current_dir(work.path())
        .env_remove("GIT_DIR")
        .status();
    assert!(init.unwrap().success());
    let dry = setup_git(dir.path(), &["--local", "--dry-run", "--cwd"]).arg(work.path()).output();
    let dry = String::from_utf8(dry.unwrap().stdout).unwrap();
    assert!(dry.contains(&format!("git -C {}", work.path().display())), "{dry}");
    assert!(dry.contains("config --local --add"), "{dry}");
    assert!(git_config(work.path(), &["--local", "--get-all", HELPER]).1.is_empty(), "dry");

    setup_git(dir.path(), &["--local", "--cwd"]).arg(work.path()).assert().success();
    assert_eq!(git_config(work.path(), &["--local", "--get-all", HELPER]).1.len(), 2);
    assert!(!dir.path().join("gitconfig").exists());
}

/// Bug this prevents: `--all` configuring a host whose login has nothing for git, or stopping at
/// one; or saying "log in" to somebody logged in everywhere.
#[test]
fn setup_git_all_covers_every_host_git_can_use() {
    let dir = tmp();
    setup_git(dir.path(), &["--all"]).assert().code(4);
    setup_git(dir.path(), &["--all", "--host", "a.test"])
        .assert()
        .code(2)
        .stderr(contains("--host"));

    let host = |name: &str, kind: &str| {
        format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"https://{name}\"\nactive_login = \"ada\"\n\
             [[hosts.logins]]\nuser = \"ada\"\nkind = \"{kind}\"\n"
        )
    };
    let write = |hosts: &[String]| {
        std::fs::write(dir.path().join("hosts.toml"), hosts.concat()).unwrap();
    };
    let signs = host("signs.test", "ssh-signature");
    write(std::slice::from_ref(&signs));
    setup_git(dir.path(), &["--all"])
        .assert()
        .code(2)
        .stderr(contains("fjo config set git_protocol ssh"));
    assert!(!dir.path().join("gitconfig").exists());

    let no_login = "[[hosts]]\nname = \"none.test\"\nurl = \"https://none.test\"\n".to_owned();
    write(&[host("a.test", "pat"), signs, no_login, host("b.test/forge", "pat")]);
    setup_git(dir.path(), &["--all"])
        .assert()
        .success()
        .stdout(contains("authenticate to a.test").and(contains("authenticate to b.test/forge")))
        .stderr(contains("signs.test is left out"));
    let text = std::fs::read_to_string(dir.path().join("gitconfig")).unwrap();
    assert!(text.contains("https://a.test\"") && text.contains("https://b.test/forge\""), "{text}");
    assert!(!text.contains("signs.test") && !text.contains("none.test"), "{text}");
}

/// Bug this prevents: a host's CA reaching fjo and not git, or its `insecure` reaching the git of
/// every program; a CA since removed from the host left for git to fail on; or a setting the user
/// wrote for git themselves removed as if it were fjo's.
#[test]
fn setup_git_gives_git_the_hosts_ca_and_never_turns_checks_off() {
    let dir = tmp();
    with_file_token(dir.path());
    let get = |name: &str| {
        let key = format!("http.http://localhost:1/.{name}");
        git_config(dir.path(), &["--global", "--get-all", &key]).1
    };
    let ca = dir.path().join("my ca.pem");
    std::fs::copy(tls_fixture("ca.pem"), &ca).unwrap();
    let set = |key: &str, value: &str| {
        let args = ["config", "set", key, value, "--host", "localhost:1"];
        cmd(dir.path()).args(args).assert().success();
    };
    set("ca_file", ca.to_str().unwrap());
    set("insecure", "true");
    setup_git(dir.path(), &[]).assert().success().stderr(
        contains("certificate checks are off")
            .and(contains("ca_file alone"))
            .and(contains("git remote set-url")),
    );
    assert_eq!(get("sslCAInfo"), [ca.to_str().unwrap()]);
    assert_eq!(get("followRedirects"), ["false"]);
    assert!(get("sslVerify").is_empty());

    let unset = ["config", "unset", "ca_file", "--host", "localhost:1"];
    cmd(dir.path()).args(unset).assert().success();
    let unset_of = |name: &str| format!("--unset-all http.http://localhost:1/.{name}");
    let both = contains(unset_of("sslCAInfo")).and(contains(unset_of("followRedirects")));
    setup_git(dir.path(), &[]).assert().success().stderr(both);
    assert_eq!(get("sslCAInfo").len(), 1, "the file is there, so it may be the user's own");
    assert_eq!(get("followRedirects"), ["false"], "and git would follow one with that CA");
    std::fs::remove_file(&ca).unwrap();
    let verify = "http.http://localhost:1/.sslVerify";
    assert!(git_config(dir.path(), &["--global", verify, "false"]).0);
    setup_git(dir.path(), &[]).assert().success();
    assert!(get("sslCAInfo").is_empty() && get("followRedirects").is_empty());
    assert_eq!(get("sslVerify"), ["false"], "the user's own");
    setup_git(dir.path(), &[]).assert().success().stderr(contains("git still has").not());

    // Left behind by whoever removed the rest with git, or the user's own: named, not removed.
    let follow = "http.http://localhost:1/.followRedirects";
    assert!(git_config(dir.path(), &["--global", follow, "false"]).0);
    setup_git(dir.path(), &[]).assert().success().stderr(contains(unset_of("followRedirects")));
    assert_eq!(get("followRedirects"), ["false"]);
}

/// Bug this prevents: a host that could not be set up answered with "the command again naming only
/// these", which `--all` cannot do; or `useHttpPath` written twice by hand failing the host.
#[test]
fn setup_git_all_gives_the_command_for_each_host_that_failed() {
    let dir = tmp();
    let host = |name: &str| {
        format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"https://{name}\"\nactive_login = \"ada\"\n\
             [[hosts.logins]]\nuser = \"ada\"\nkind = \"pat\"\n"
        )
    };
    let hosts = [host("a.test"), host("b.test/forge")].concat();
    std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
    let path = "credential.https://b.test/forge.useHttpPath";
    for _ in 0..2 {
        assert!(git_config(dir.path(), &["--global", "--add", path, "false"]).0);
    }
    setup_git(dir.path(), &["--all"]).assert().success();
    assert_eq!(git_config(dir.path(), &["--global", "--get-all", path]).1, ["true"]);

    // What git leaves when it is stopped while writing, and what another one writing looks like.
    std::fs::write(dir.path().join("gitconfig.lock"), "").unwrap();
    let out = setup_git(dir.path(), &["--all", "--keep-helpers"]).output().unwrap();
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    for again in
        ["1. fjo auth setup-git --host a.test", "2. fjo auth setup-git --host b.test/forge"]
    {
        assert!(said.contains(&format!("{again} --keep-helpers")), "{said}");
    }
}

/// Bug this prevents: a write that fails halfway leaving the host with no helper at all, not even
/// the one it had, and the failure read as a mistake on the command line.
#[cfg(unix)]
#[test]
fn a_setup_git_that_fails_halfway_puts_the_old_helpers_back() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp();
    with_file_token(dir.path());
    let old = ["", "store", "cache --timeout=60"];
    for value in old {
        assert!(git_config(dir.path(), &["--global", "--add", HELPER, value]).0);
    }
    // git, but for the step that adds fjo's helper.
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *--add*git-credential*) echo 'disk full' >&2; exit 4;; esac\n\
         PATH='{path}' exec git \"$@\"\n"
    );
    std::fs::write(bin.join("git"), script).unwrap();
    std::fs::set_permissions(bin.join("git"), PermissionsExt::from_mode(0o755)).unwrap();
    let out = setup_git(dir.path(), &["--host", "localhost:1", "--keep-helpers"])
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .unwrap();
    let keep = String::from_utf8_lossy(&out.stderr).into_owned();
    let out = setup_git(dir.path(), &["--host", "localhost:1"])
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert_eq!(git_config(dir.path(), &["--global", "--get-all", HELPER]).1, old, "{said}");
    for words in ["disk full", "as it was", "fjo auth setup-git --host localhost:1` again"] {
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(said.contains(words), "{words}: {said}");
    }
    assert!(keep.contains("--keep-helpers"), "{keep}");
}

// ----------------------------------------------------------------------------------- config

/// Bug this prevents: rejecting a mistyped key without saying what the real ones are.
#[test]
fn config_rejects_an_unknown_key_by_listing_the_valid_ones() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "get", "credentials_store"])
        .assert()
        .code(2)
        .stderr(contains("credential_store"))
        .stderr(contains("editor"))
        .stderr(contains("prompt"));
}

/// A per-host override must win for that host and not leak to any other.
#[test]
fn config_set_get_honours_per_host_overrides() {
    let dir = tmp();
    cmd(dir.path()).args(["config", "set", "editor", "hx"]).assert().success();
    cmd(dir.path())
        .args(["config", "set", "pager", "cat", "--host", "git.example.org"])
        .assert()
        .success();

    let value = |args: &[&str]| -> String {
        let out = cmd(dir.path()).args(args).output().expect("fjo runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(value(&["config", "get", "editor"]), "hx");
    // `get` prints the stored value, so an unset key is empty rather than the default. That is what
    // lets a script tell "unset" from "explicitly set to the default".
    assert_eq!(value(&["config", "get", "pager"]), "");
    assert_eq!(value(&["config", "get", "pager", "--host", "git.example.org"]), "cat");
    assert_eq!(value(&["config", "get", "pager", "--host", "codeberg.org"]), "");

    // Tokens are never in config.toml, which is why it is safe to paste into a bug report.
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(!text.contains("token"), "{text}");
}

/// Bug this prevents: a `hosts.toml` that does not load (not TOML, or naming one instance twice)
/// breaking `fjo config get/set/unset/list` with no `--host`, which only `config.toml` is read for.
/// With `--host`, `hosts.toml` is read to name the host's section, and its refusal stands.
#[test]
fn config_without_a_host_reads_config_toml_alone() {
    let dir = tmp();
    std::fs::write(dir.path().join("hosts.toml"), "this is not = = toml").unwrap();
    cmd(dir.path()).args(["config", "set", "editor", "hx"]).assert().success();
    cmd(dir.path()).args(["config", "get", "editor"]).assert().success().stdout("hx\n");
    cmd(dir.path()).args(["config", "list"]).assert().success().stdout(contains("hx"));
    cmd(dir.path()).args(["config", "unset", "editor"]).assert().success();
    cmd(dir.path())
        .args(["config", "get", "editor", "--host", "git.example.org"])
        .assert()
        .code(2)
        .stderr(contains("hosts.toml is not valid TOML"));
}

/// Bug this prevents: `config set prompt off` being accepted and silently ignored forever.
#[test]
fn config_set_rejects_a_value_outside_a_keys_vocabulary() {
    let dir = tmp();
    cmd(dir.path())
        .args(["config", "set", "prompt", "off"])
        .assert()
        .code(2)
        .stderr(contains("enabled"));
}

// ------------------------------------------------------------------------------- saved hosts

/// A `hosts.toml` saving each `(name, url)` as written, each with one login whose token is in the
/// file store, and `active` as written.
fn with_saved_hosts(dir: &Path, hosts: &[(&str, &str)], active: Option<&str>) {
    let mut text = active.map(|a| format!("active = \"{a}\"\n\n")).unwrap_or_default();
    for (name, url) in hosts {
        text.push_str(&format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"perf3ct\"\n\
             credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"perf3ct\"\n\
             token = \"{PLANTED_TOKEN}\"\n\n"
        ));
    }
    let path = dir.join("hosts.toml");
    std::fs::write(&path, text).expect("write hosts.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn stdout_of(dir: &Path, args: &[&str]) -> String {
    let out = cmd(dir).args(args).output().expect("fjo runs");
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Bug this prevents: `fjo config set --host` writing a host saved under an earlier spelling
/// (`bücher.example`) a second section under the spelling typed, which `unset` then missed, so
/// one host had two sections and a setting nothing could remove. Every per-host setting is kept
/// in the saved host's own section, however `--host` spells it.
#[test]
fn config_keeps_a_saved_hosts_settings_in_its_own_section() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("bücher.example", "https://bücher.example")], None);
    cmd(dir.path())
        .args(["config", "set", "pager", "cat", "--host", "xn--bcher-kva.example"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("[hosts.\"bücher.example\"]"), "{text}");
    assert_eq!(text.matches("[hosts.").count(), 1, "{text}");
    for spelling in ["bücher.example", "BÜCHER.example", "https://xn--bcher-kva.example/"] {
        assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", spelling]), "cat");
    }

    cmd(dir.path())
        .args(["config", "unset", "pager", "--host", "BÜCHER.example"])
        .assert()
        .success();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "bücher.example"]), "");
}

/// Bug this prevents: `fjo config set --host` refusing a saved host whose name no longer reads
/// as a host, which only that exact name selects, so its section could not be written at all.
#[test]
fn config_sets_and_unsets_for_a_saved_name_that_is_no_longer_a_host() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("not a host", "https://h.example")], None);
    let host = ["--host", "not a host"];
    cmd(dir.path()).args(["config", "set", "pager", "cat"]).args(host).assert().success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("[hosts.\"not a host\"]"), "{text}");
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "not a host"]), "cat");
    cmd(dir.path()).args(["config", "unset", "pager"]).args(host).assert().success();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "not a host"]), "");
}

/// A host that is not saved has its section under the parser's spelling, and a hand-written one
/// under another spelling still applies, key by key.
#[test]
fn config_reads_a_hand_written_section_for_a_host_that_is_not_saved() {
    let dir = tmp();
    std::fs::write(
        dir.path().join("config.toml"),
        "[hosts.\"0x7f.1\"]\npager = \"cat\"\n[hosts.\"127.0.0.1\"]\neditor = \"ed\"\n",
    )
    .unwrap();
    assert_eq!(stdout_of(dir.path(), &["config", "get", "pager", "--host", "127.0.0.1"]), "cat");
    cmd(dir.path())
        .args(["config", "set", "browser", "w3m", "--host", "http://0x7f.1/"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    let section = |name: &str| {
        text.split("[hosts.").find(|s| s.starts_with(&format!("\"{name}\"]"))).unwrap_or_default()
    };
    assert!(section("127.0.0.1").contains("browser = \"w3m\""), "{text}");
    assert_eq!(text.matches("browser").count(), 1, "{text}");
}

/// Bug this prevents: `config --host http://NAME` reading and writing the settings of the https
/// instance saved under the same name, and a hand-written section for the http address applying
/// to it.
#[test]
fn config_host_keeps_the_schemes_of_one_name_apart() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("h.example", "https://h.example")], None);
    std::fs::write(
        dir.path().join("config.toml"),
        "[hosts.\"http://h.example\"]\npager = \"more\"\neditor = \"ed\"\n",
    )
    .unwrap();
    let get =
        |key: &str, host: &str| stdout_of(dir.path(), &["config", "get", key, "--host", host]);
    assert_eq!(get("pager", "h.example"), "");
    // Bug this prevents: a section that stopped applying when its host moved to https, ignored
    // with nothing said.
    for args in [&["config", "list"][..], &["config", "list", "--host", "h.example"]] {
        cmd(dir.path()).args(args).assert().success().stderr(
            contains("the settings for http://h.example in")
                .and(contains("are not applied: fjo reaches h.example at https://h.example"))
                .and(contains("run fjo config set editor ed --host h.example\n"))
                .and(contains("and fjo config set pager more --host h.example\n")),
        );
    }
    let set = |host: &str| {
        cmd(dir.path()).args(["config", "set", "pager", "cat", "--host", host]).assert()
    };
    set("http://h.example").code(2).stderr(predicates::str::contains(
        "http://h.example is not how fjo reaches h.example, which it knows as https://h.example",
    ));
    set("https://h.example").success();
    assert_eq!(get("pager", "h.example"), "cat");
    assert_eq!(get("editor", "https://h.example"), "");
    // Bug this prevents: a setting made for the host since then offered to be overwritten with
    // the one from before.
    cmd(dir.path()).args(["config", "list"]).assert().success().stderr(
        contains("run fjo config set editor ed --host h.example\n")
            .and(contains("config set pager").not()),
    );
    cmd(dir.path())
        .args(["config", "set", "editor", "vi", "--host", "h.example"])
        .assert()
        .success();
    cmd(dir.path()).args(["config", "list"]).assert().success().stderr("");
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("pager = \"more\""), "{text}");
}

/// Bug this prevents: for a host that is not saved, `config get --host https://NAME` reading the
/// section written for `http://NAME`, and `config set --host http://NAME` writing the section of
/// the https one. Get, set and unset name one section, and it says which instance it is for.
#[test]
fn config_host_keeps_the_schemes_of_an_unsaved_name_apart() {
    let dir = tmp();
    let run = |args: &[&str]| cmd(dir.path()).args(args).assert().success();
    let get = |host: &str| stdout_of(dir.path(), &["config", "get", "pager", "--host", host]);
    run(&["config", "set", "pager", "cat", "--host", "http://Git.lan/"]);
    let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(text.contains("[hosts.\"http://git.lan\"]"), "{text}");
    assert_eq!(get("http://git.lan"), "cat");
    assert_eq!(get("https://git.lan"), "");
    assert_eq!(get("git.lan"), "", "fjo would reach it over https");

    run(&["config", "set", "pager", "more", "--host", "https://git.lan"]);
    assert_eq!(get("https://git.lan"), "more");
    assert_eq!(get("git.lan"), "more");
    assert_eq!(get("http://git.lan"), "cat");
    run(&["config", "unset", "pager", "--host", "https://git.lan"]);
    assert_eq!(get("git.lan"), "");
    assert_eq!(get("http://git.lan"), "cat");

    // Saved over http, it is the instance the section was written for.
    with_saved_hosts(dir.path(), &[("git.lan", "http://git.lan")], None);
    assert_eq!(get("git.lan"), "cat");
}

/// Bug this prevents: `active` written under another spelling of a saved host compared as
/// written, so `auth status` marked no host active and logging it out left `active` naming a
/// host that is gone.
#[test]
fn active_under_another_spelling_is_that_saved_host() {
    let dir = tmp();
    with_saved_hosts(
        dir.path(),
        &[("0x7f.1:1", "http://127.0.0.1:1"), ("localhost:2", "http://localhost:2")],
        Some("127.0.0.1:1"),
    );
    let status = stdout_of(dir.path(), &["auth", "status", "--json", "host,active_host"]);
    let rows: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(
        rows,
        serde_json::json!([
            { "host": "0x7f.1:1", "active_host": true },
            { "host": "localhost:2", "active_host": false },
        ])
    );

    cmd(dir.path()).args(["auth", "logout", "--host", "127.0.0.1:1", "--yes"]).assert().success();
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(after.starts_with("active = \"localhost:2\""), "{after}");
    assert!(!after.contains("0x7f.1"), "{after}");
}

/// Bug this prevents: `setup-git` taking a saved host's subpath from its name as written, so a
/// name saved with its scheme (`https://Git.Example.Org/`) read as a subpath install and got
/// `credential.useHttpPath`, and the helper then matched it by path.
#[test]
fn setup_git_reads_a_saved_hosts_subpath_as_the_host_reads() {
    for (name, typed, subpath) in [
        ("https://Git.Example.Org/", "git.example.org", false),
        ("https://Bücher.Example/forgejo/", "xn--bcher-kva.example/forgejo", true),
    ] {
        let dir = tmp();
        with_saved_hosts(dir.path(), &[(name, "http://localhost:1")], None);
        let out = stdout_of(dir.path(), &["auth", "setup-git", "--host", typed, "--dry-run"]);
        assert_eq!(out.contains("useHttpPath"), subpath, "{name}:\n{out}");
    }
}

/// The TLS fixtures forgejo-core's tests use: a test CA and a client certificate with its key.
fn tls_fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../forgejo-core/tests/fixtures/tls").join(name)
}

/// Bug this prevents: a CA path stored relative to wherever `config set` ran, so it stops
/// resolving from any other directory, or hosts.toml left readable by other accounts.
#[test]
fn set_ca_file_stores_an_absolute_path_in_hosts_toml_at_0600() {
    let dir = tmp();
    with_file_token(dir.path());
    let cwd = tmp();
    std::fs::copy(tls_fixture("ca.pem"), cwd.path().join("ca.pem")).unwrap();
    cmd(dir.path())
        .current_dir(cwd.path())
        .args(["config", "set", "ca_file", "ca.pem", "--host", "localhost:1"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    let want = cwd.path().join("ca.pem");
    assert!(text.contains(&format!("ca_file = {:?}", want.display().to_string())), "{text}");
    assert!(text.contains(PLANTED_TOKEN), "the login survives: {text}");
    #[cfg(unix)]
    assert_eq!(mode_of(&dir.path().join("hosts.toml")), 0o600);
    let out = cmd(dir.path())
        .args(["config", "get", "ca_file", "--host", "localhost:1", "--json", "value,source"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["source"], "instance");
    assert_eq!(v["value"], want.display().to_string());
}

#[test]
fn instance_settings_are_checked_when_set() {
    let dir = tmp();
    with_file_token(dir.path());
    std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
    let junk = dir.path().join("junk.pem");
    cmd(dir.path())
        .args(["config", "set", "ca_file", junk.to_str().unwrap(), "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("ca_file"));
    cmd(dir.path())
        .args(["config", "set", "ca_file", "/x.pem"])
        .assert()
        .code(2)
        .stderr(contains("--host"))
        .stderr(contains("localhost:1"));
    let key = tls_fixture("client.key");
    cmd(dir.path())
        .args(["config", "set", "client_key", key.to_str().unwrap(), "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("client_cert"));
    cmd(dir.path())
        .args(["config", "set", "headers", "Authorization: x", "--host", "localhost:1"])
        .assert()
        .code(2)
        .stderr(contains("login"));
}

#[test]
fn unsetting_client_cert_clears_client_key_and_headers_print_masked() {
    let dir = tmp();
    with_file_token(dir.path());
    let set = |key: &str, value: &str| {
        cmd(dir.path())
            .args(["config", "set", key, value, "--host", "localhost:1"])
            .assert()
            .success();
    };
    set("client_cert", tls_fixture("client.pem").to_str().unwrap());
    set("client_key", tls_fixture("client.key").to_str().unwrap());
    // A value given as it is gets a note that it is stored, and what to do instead.
    cmd(dir.path())
        .args(["config", "set", "headers", "X-Secret: hunter2", "--host", "localhost:1"])
        .assert()
        .success()
        .stderr(contains("'x-secret: $NAME'").and(contains("hunter2").not()));
    set("headers", "X-Ref: $SOME_VAR");
    let out = cmd(dir.path())
        .args(["config", "get", "headers", "--host", "localhost:1"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&out.stdout);
    assert_eq!(shown, "x-ref: $SOME_VAR\nx-secret: <set>\n");
    let out = cmd(dir.path()).args(["config", "list", "--host", "localhost:1"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains("hunter2"));
    cmd(dir.path())
        .args(["config", "unset", "client_cert", "--host", "localhost:1"])
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!text.contains("client_key"), "{text}");
}

/// Bug this prevents: `config set ca_file` leaving the user to find out that git, unlike fjo,
/// trusts the file in place of the system's CAs rather than beside them.
#[test]
fn setting_ca_file_says_git_trusts_it_alone() {
    let dir = tmp();
    with_file_token(dir.path());
    cmd(dir.path())
        .args(["config", "set", "ca_file", tls_fixture("ca.pem").to_str().unwrap()])
        .args(["--host", "localhost:1"])
        .assert()
        .success()
        .stderr(contains("git"))
        .stderr(contains("alone"));
}

/// Bug this prevents: `config set client_cert` refusing another certificate as a mismatch with
/// the old one's saved key, or clearing that key without a word.
#[test]
fn a_new_client_cert_replaces_the_pair_and_says_the_old_key_was_cleared() {
    let dir = tmp();
    with_file_token(dir.path());
    let set = |key: &str, file: &str| {
        cmd(dir.path())
            .args(["config", "set", key, tls_fixture(file).to_str().unwrap()])
            .args(["--host", "localhost:1"])
            .assert()
            .success()
    };
    set("client_cert", "client.pem");
    set("client_key", "client.key");
    set("client_cert", "server.pem").stderr(contains("client_key cleared"));
    set("client_key", "server.key");
    let text = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(text.contains("server.key") && !text.contains("client.key"), "{text}");
}

// ------------------------------------------------------------------------------------ alias

/// The end-to-end claim this whole feature makes: `fjo alias set X '<command>'` then `fjo X`.
///
/// `completion fish` is the expansion because it is the only layer-3 command that needs neither a
/// network nor a configured host, so the test proves expansion rather than anything about the
/// command it expanded to.
#[test]
fn an_alias_is_expanded_before_the_command_line_is_parsed() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("FJO_COMPLETE=fish"));
    // And a global flag before the alias must not stop it being found.
    cmd(dir.path()).args(["--color", "never", "shell"]).assert().success();
}

/// Bug this prevents: `fjo alias set pr 'pr list'` succeeding, after which `fjo pr create`
/// expands to `pr list create` and the only clue is a clap error about `create`.
#[test]
fn an_alias_that_shadows_a_real_command_is_refused_by_name() {
    let dir = tmp();
    cmd(dir.path())
        .args(["alias", "set", "pr", "pr list"])
        .assert()
        .code(2)
        .stderr(contains("already a real fjo command"))
        .stderr(contains("fjo pr --help"));
    cmd(dir.path()).args(["alias", "set", "raw", "api version"]).assert().code(2);
}

/// Bug this prevents: `alias set` silently replacing an alias someone tuned by hand.
#[test]
fn alias_set_over_a_different_expansion_needs_clobber() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path()).args(["alias", "set", "shell", "completion fish"]).assert().success();
    cmd(dir.path())
        .args(["alias", "set", "shell", "completion bash"])
        .assert()
        .code(2)
        .stderr(contains("already expands to \"completion fish\""))
        .stderr(contains("--clobber"));
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("FJO_COMPLETE=fish"));
    cmd(dir.path())
        .args(["alias", "set", "shell", "completion bash", "--clobber"])
        .assert()
        .success();
    cmd(dir.path()).arg("shell").assert().success().stdout(contains("FJO_COMPLETE=fish").not());
}

/// `alias delete` checks every name before deleting any, and `--all` needs `--yes` with no
/// terminal to ask.
#[test]
fn alias_delete_takes_several_names_or_all() {
    let dir = tmp();
    for (name, expansion) in [("a", "pr list"), ("b", "issue list"), ("c", "repo view")] {
        cmd(dir.path()).args(["alias", "set", name, expansion]).assert().success();
    }
    let names = || {
        let out = cmd(dir.path()).args(["alias", "list", "--json", "name"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    cmd(dir.path())
        .args(["alias", "delete", "a", "nope", "b"])
        .assert()
        .code(2)
        .stderr(contains("\"nope\""))
        .stderr(contains("nothing was deleted"));
    assert_eq!(names(), r#"[{"name":"a"},{"name":"b"},{"name":"c"}]"#.to_owned() + "\n");

    cmd(dir.path()).args(["alias", "delete", "a", "b"]).assert().success();
    assert_eq!(names(), "[{\"name\":\"c\"}]\n");

    let unasked = cmd(dir.path()).args(["alias", "delete", "--all"]).assert().code(2);
    unasked.stderr(contains("--yes")).stderr(contains("delete the alias c"));
    assert_eq!(names(), "[{\"name\":\"c\"}]\n", "nothing deleted unasked");
    cmd(dir.path()).args(["alias", "delete", "--all", "--yes"]).assert().success();
    assert_eq!(names(), "[]\n");
    // Nothing left is not an error.
    cmd(dir.path()).args(["alias", "delete", "--all"]).assert().success();
    cmd(dir.path()).args(["alias", "delete"]).assert().code(2);
}

/// The worst failure this file guards against: an alias loop hanging the process before it prints
/// anything. Detected at `set` time, and again at expansion time because `config.toml` can be
/// hand-edited — which is exactly what this test does.
///
/// The 30-second `Command::timeout` is the assertion: without the cycle check this never returns.
#[test]
fn a_hand_edited_alias_loop_fails_instead_of_hanging() {
    let dir = tmp();
    std::fs::write(dir.path().join("config.toml"), "[aliases]\na = \"b --x\"\nb = \"a --y\"\n")
        .expect("write config.toml");
    cmd(dir.path())
        .arg("a")
        .assert()
        .code(2)
        .stderr(contains("loop"))
        .stderr(contains("a -> b -> a"));
    // Set-time refusal covers the ordinary case.
    cmd(dir.path()).args(["alias", "set", "c", "a"]).assert().code(2).stderr(contains("loop"));
}

/// `$1` is positional, and arguments no placeholder consumed are appended — otherwise
/// `fjo co 42 --force` would silently drop `--force`.
#[test]
fn placeholders_consume_positionally_and_the_rest_is_appended() {
    let dir = tmp();
    cmd(dir.path()).args(["alias", "set", "shell", "completion $1"]).assert().success();
    cmd(dir.path())
        .args(["shell", "fish"])
        .assert()
        .success()
        .stdout(contains("FJO_COMPLETE=fish"));
    // A missing placeholder names the alias and how many arguments it wants, rather than sending
    // a literal `$1` on to the command.
    cmd(dir.path()).arg("shell").assert().code(2).stderr(contains("$1"));
}

/// Import installs what it can and reports what it could not, rather than refusing the whole file
/// over one bad entry.
#[test]
fn alias_import_skips_what_it_cannot_use_and_keeps_the_rest() {
    let dir = tmp();
    let file = dir.path().join("aliases.toml");
    std::fs::write(
        &file,
        "[aliases]\n\
         mine = \"issue list --assignee @me\"\n\
         pr = \"pr list\"\n",
    )
    .expect("write");

    let out = cmd(dir.path()).args(["alias", "import"]).arg(&file).output().expect("fjo runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("skipped pr"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Named fields, not bare `--json`: a bare one is field discovery and prints names, which is
    // fjo's documented divergence from `gh` (docs/output.md, divergence 2).
    let listed = cmd(dir.path())
        .args(["alias", "list", "--json", "name,expansion"])
        .output()
        .expect("fjo runs");
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("valid JSON");
    assert_eq!(json.as_array().map(Vec::len), Some(1), "{json}");
    assert_eq!(json[0]["name"], serde_json::json!("mine"));
}

// ------------------------------------------------------------------------------- completion

/// Bug this prevents: silently omitting layer 2 from completions. The default script calls back
/// into fjo, which completes every layer; the `--static` one omits raw operations, deliberately,
/// and the help text has to say so — a completion that quietly covers half the tool teaches users
/// the other half does not exist.
#[test]
fn completion_covers_layers_one_and_three_and_admits_what_it_omits() {
    let dir = tmp();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let out = cmd(dir.path()).args(["completion", shell]).output().expect("fjo runs");
        assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("FJO_COMPLETE"), "{shell}");
        let out =
            cmd(dir.path()).args(["completion", shell, "--static"]).output().expect("fjo runs");
        assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
        let script = String::from_utf8_lossy(&out.stdout);
        for word in ["auth", "config", "alias", "status", "upgrade", "api", "raw"] {
            assert!(script.contains(word), "{shell} script omits {word}");
        }
    }
    cmd(dir.path())
        .args(["completion", "--help"])
        .assert()
        .success()
        .stdout(contains("Individual raw operations are not included"))
        .stdout(contains("fjo raw search"));
}

/// Completions must be generatable with no configuration at all — it is the first thing a user
/// runs, often before `auth login`.
#[test]
fn completion_needs_no_host_no_token_and_no_network() {
    let dir = tmp();
    cmd(dir.path()).args(["completion", "fish"]).assert().success();
    assert!(!dir.path().join("hosts.toml").exists());
}

// ---------------------------------------------------------------------------------- goldens

/// Human output for the three commands that render without a network, as one snapshot.
///
/// A golden rather than assertions because layout is the thing being fixed: column alignment, the
/// order of the stanza's fields, and the fact that an unset key still gets a row.
#[test]
fn human_output_goldens() {
    let dir = tmp();
    without_any_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list --json number,title\"\nco = \"pr checkout $1\"\n\n[hosts.\"git.example.org\"]\npager = \"cat\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["auth", "status"][..],
        &["config", "list"][..],
        &["config", "list", "--host", "git.example.org"][..],
        &["alias", "list"][..],
    ] {
        let out = tty(dir.path()).args(args).output().expect("fjo runs");
        report.push_str(&format!("== fjo {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout));
        report.push('\n');
    }
    insta::assert_snapshot!(report);
}

/// The same three commands piped, which is the stable machine-readable contract: TSV with no
/// header, no padding, and empty cells preserved.
#[test]
fn piped_output_goldens() {
    let dir = tmp();
    without_any_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["config", "list"][..],
        &["alias", "list"][..],
        &["auth", "status", "--json", "host,login,authenticated,scopes"][..],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("fjo runs");
        report.push_str(&format!("== fjo {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout));
        report.push('\n');
    }
    insta::assert_snapshot!(report);
}

/// What every local leaf prints in each output mode: human (piped), `--json <fields>`, `--jq`,
/// bare `--json`, and the leaves that ignore the output flags, with the exit code.
#[test]
fn local_leaves_in_every_output_mode() {
    let dir = tmp();
    with_file_token(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
    )
    .expect("write config.toml");

    let mut report = String::new();
    for args in [
        &["alias", "list"][..],
        &["alias", "list", "--json", "name"][..],
        &["alias", "list", "--jq", ".[].expansion"][..],
        &["alias", "list", "--json"][..],
        &["config", "list", "--json", "key,value"][..],
        &["config", "list", "--jq", ".[0].key"][..],
        &["config", "list", "--json"][..],
        &["config", "get", "editor"][..],
        &["config", "get", "editor", "--json", "value,source"][..],
        &["auth", "status", "--json"][..],
        &["auth", "status", "--jq", ".[].login"][..],
        &["auth", "token", "--jq", "."][..],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"][..],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct", "--json", "x"][..],
        &["schema", "topic", "list"][..],
        &["schema", "topic", "list", "--jq", ".commands[0].command"][..],
        &["help", "environment", "--json", "x"][..],
    ] {
        let out = cmd(dir.path()).args(args).output().expect("fjo runs");
        report.push_str(&format!("== fjo {}\n", args.join(" ")));
        report.push_str(&String::from_utf8_lossy(&out.stdout).replace(PLANTED_TOKEN, "<token>"));
        report.push_str(&format!("-> {:?}\n\n", out.status.code()));
    }
    insta::assert_snapshot!(report);
}

/// `--output` receives exactly what stdout would have, and stdout receives nothing, for every
/// local leaf that prints something.
#[test]
fn local_leaves_write_to_output_what_they_would_print() {
    let runs: &[&[&str]] = &[
        &["alias", "list"],
        &["alias", "list", "--json", "name"],
        &["config", "list"],
        &["config", "get", "editor"],
        &["auth", "status", "--json", "host,login"],
        &["auth", "token"],
        &["auth", "switch", "--host", "localhost:1", "--login", "perf3ct"],
        &["auth", "logout", "--host", "localhost:1", "--yes"],
        &["schema"],
        &["help", "environment"],
        &["completion", "bash"],
        &["man", "pr", "list"],
    ];
    for args in runs {
        let setup = || {
            let dir = tmp();
            with_file_token(dir.path());
            std::fs::write(
                dir.path().join("config.toml"),
                "editor = \"hx\"\n\n[aliases]\nprs = \"pr list\"\n",
            )
            .expect("write config.toml");
            dir
        };
        let dir = setup();
        let printed = cmd(dir.path()).args(*args).output().expect("fjo runs");
        assert!(
            printed.status.success(),
            "fjo {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&printed.stderr)
        );
        assert!(!printed.stdout.is_empty(), "fjo {} printed nothing", args.join(" "));

        let dir = setup();
        let file = dir.path().join("out");
        let saved =
            cmd(dir.path()).arg("--output").arg(&file).args(*args).output().expect("fjo runs");
        assert!(
            saved.status.success(),
            "fjo {} --output: {}",
            args.join(" "),
            String::from_utf8_lossy(&saved.stderr)
        );
        assert!(saved.stdout.is_empty(), "fjo {} --output still printed", args.join(" "));
        assert_eq!(
            std::fs::read(&file).expect("--output was written"),
            printed.stdout,
            "fjo {}",
            args.join(" ")
        );
    }
}

/// Bug this prevents: a user name and password typed into `--host` printed in the command a
/// message suggests, on the screen and in a CI log. Every command here suggests one, before the
/// host is looked up, after it, and for a host that is not saved.
#[test]
fn a_password_typed_into_host_is_in_no_suggested_command() {
    const SAVED: &str = "http://u:s3cretpw@127.0.0.1:9/sub";
    const UNSAVED: &str = "http://u:s3cretpw@127.0.0.1:19/other";
    let run = |host: &str, args: &[&str]| {
        let dir = tmp();
        with_saved_hosts(dir.path(), &[("127.0.0.1:9/sub", "http://127.0.0.1:9/sub")], None);
        let mut c = cmd(dir.path());
        c.args(args).args(["--host", host]).write_stdin("");
        if args.contains(&"token") {
            c.env("FJO_FORCE_TTY", "200");
        }
        let out = c.output().expect("fjo runs");
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    let commands: &[(&[&str], &str)] = &[
        (&["git-hook", "delete", "update", "-R", "o/r"], "git-hook disable update"),
        (&["auth", "import", "--web"], "auth export --web"),
        (&["auth", "export"], "auth export"),
        (&["auth", "token"], "auth token"),
        (&["auth", "login", "--web", "--no-input"], "auth login --with-token"),
        (&["auth", "login", "--with-password"], "auth export --web"),
        (&["auth", "status"], "auth token"),
        (&["pr", "reply", "42", "-b", "x", "-R", "o/r"], "pr threads"),
        (&["pr", "resolve", "42", "-R", "o/r"], "pr threads"),
        (&["repo", "rename", "o/r", "x/y"], "transfer start"),
        (&["secret", "get", "TOKEN", "-R", "o/r"], "secret list"),
        (&["secret", "list", "--user"], "auth login"),
        (&["project", "card", "move", "3", "--to", "Done", "-R", "o/r"], "--with-password"),
        (&["stopwatch", "stop"], ""),
        (&["api", "user"], ""),
        (&["repo", "view", "o/r"], ""),
        (&["config", "get", "pager"], ""),
    ];
    for (args, suggests) in commands {
        for host in [SAVED, UNSAVED] {
            let said = run(host, args);
            assert!(!said.contains("s3cretpw"), "{args:?} {host}: {said}");
            if host == SAVED {
                assert!(said.contains(suggests), "{args:?}: suggests nothing: {said}");
            }
        }
    }
}

/// Bug this prevents: `auth status` naming a command that fails. The account of a credential in
/// the environment is saved nowhere, so `--login` cannot name it; and an address the host's name
/// alone would not read back to is given with its scheme. The suggestion, run, prints the token.
#[test]
fn auth_status_suggests_a_command_that_works_for_a_token_in_the_environment() {
    const HOST: &str = "https://127.0.0.1:9/sub";
    let dir = tmp();
    let with_token = || {
        let mut c = cmd(dir.path());
        c.envs([("FJO_HOST", HOST), ("FJO_TOKEN", "t0ken-from-env"), ("FORGEJO_USER", "me")]);
        c
    };
    let out = with_token().args(["auth", "status"]).output().expect("fjo runs");
    let said = String::from_utf8_lossy(&out.stdout);
    let suggested = said
        .split('`')
        .find(|said| said.starts_with("fjo auth token"))
        .unwrap_or_else(|| panic!("no suggestion: {said}"));
    assert_eq!(suggested, format!("fjo auth token --host {HOST}"));
    let args: Vec<&str> = suggested.split(' ').skip(1).collect();
    let out = with_token().args(args).output().expect("fjo runs");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "t0ken-from-env", "{out:?}");
}

/// Bug this prevents: a failure on an instance served under a path, run as a chosen account,
/// advising commands for the root instance and the default account. Following the login advice
/// replaced the root instance's token.
#[test]
fn a_failure_advises_commands_for_the_same_address_and_account() {
    let dir = tmp();
    with_saved_hosts(dir.path(), &[("127.0.0.1:9/sub", "http://127.0.0.1:9/sub")], None);
    let said = |args: &[&str]| {
        let out = cmd(dir.path())
            .args(args)
            .args(["--host", "127.0.0.1:9/sub", "--login", "perf3ct", "--sudo", "bob"])
            .output()
            .expect("fjo runs");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let refused = said(&["repo", "view", "o/r"]);
    assert!(refused.contains(" http://127.0.0.1:9/sub/api/v1/version\n"), "{refused}");
    assert!(
        refused.contains("fjo auth login --host http://127.0.0.1:3000/sub --login perf3ct\n"),
        "{refused}"
    );
    let no_session = said(&["project", "list", "-R", "o/r"]);
    assert!(
        no_session
            .contains("fjo auth login --host 127.0.0.1:9/sub --login perf3ct --with-password\n"),
        "{no_session}"
    );
}
