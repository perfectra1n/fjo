//! `fjo auth login` against a loopback instance, driven as a process: what is sent where, what is
//! saved, and what is said.
//!
//! The server keeps every request whole, so a test can say that a secret was in one and in no
//! other. Several instances can share its address, each under a path prefix, which is where a
//! credential matched by host name alone goes to the wrong one.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;

mod common;
use common::kept_in;

/// One request as it arrived.
#[derive(Debug, Clone, Default)]
struct Asked {
    method: String,
    /// The path and query.
    path: String,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: String,
}

impl Asked {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// Everything the request carried, to look for a secret in.
    fn whole(&self) -> String {
        format!("{self:?}")
    }
}

/// What the server answers with: a status, extra headers and a JSON body.
struct Answer(u16, Vec<(&'static str, String)>, String);

impl Answer {
    fn ok(body: impl Into<String>) -> Self {
        Self(200, Vec::new(), body.into())
    }

    fn to(location: impl Into<String>) -> Self {
        Self(302, vec![("Location", location.into())], String::new())
    }

    /// `GET /user`'s answer for `login`.
    fn user(login: &str) -> Self {
        Self::ok(format!(r#"{{"id":1,"login":"{login}"}}"#))
    }
}

/// A loopback server that answers as told and keeps every request.
struct Server {
    /// `http://127.0.0.1:PORT`.
    base: String,
    seen: Arc<Mutex<Vec<Asked>>>,
}

impl Server {
    /// Detached: every test is its own process under nextest, and the thread dies with it.
    fn start(answer: impl Fn(&Asked) -> Answer + Send + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("an address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Ok(clone) = stream.try_clone() else { continue };
                let asked = read(&mut BufReader::new(clone));
                // Before the answer, so it is here by the time the command that asked has exited.
                log.lock().expect("the log").push(asked.clone());
                let Answer(status, headers, body) = answer(&asked);
                let extra: String = headers.iter().map(|(n, v)| format!("{n}: {v}\r\n")).collect();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n\
                     {extra}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { base, seen }
    }

    /// An instance that knows one account, whoever asks.
    fn of(login: &'static str) -> Self {
        Self::start(move |_| Answer::user(login))
    }

    /// The requests since the last call, without a login's first: whether the instance is at
    /// `https://`, asked as nobody.
    fn take(&self) -> Vec<Asked> {
        let mut asked = std::mem::take(&mut *self.seen.lock().expect("the log"));
        asked.retain(|a| {
            !(a.path.ends_with("/api/v1/version") && a.header("authorization").is_none())
        });
        asked
    }
}

fn read(from: &mut impl BufRead) -> Asked {
    let mut asked = Asked::default();
    let mut line = String::new();
    if from.read_line(&mut line).is_ok() {
        let mut words = line.split_whitespace();
        asked.method = words.next().unwrap_or_default().to_owned();
        asked.path = words.next().unwrap_or_default().to_owned();
    }
    loop {
        line.clear();
        if from.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            asked.headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let length = asked.header("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    if from.read_exact(&mut body).is_ok() {
        asked.body = String::from_utf8_lossy(&body).into_owned();
    }
    asked
}

/// `fjo` with a configuration directory of its own and nothing of the developer's: no keyring, no
/// token, no ssh-agent.
fn cmd(dir: &Path) -> Command {
    let mut c = Command::from_std(cmd_std(dir));
    c.timeout(Duration::from_secs(60));
    c
}

/// [`cmd`], for a test that runs several at once.
fn cmd_std(dir: &Path) -> std::process::Command {
    let mut c = fjo_testenv::command(assert_cmd::cargo::cargo_bin!("fjo"));
    c.current_dir(dir)
        .env("FJO_CONFIG_DIR", dir)
        .envs(kept_in(dir))
        .env("HOME", dir)
        .env("FJO_CREDENTIAL_STORE", "file")
        .env("FJO_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1");
    for var in [
        "FJO_HOST",
        "FORGEJO_HOST",
        "FJO_TOKEN",
        "FORGEJO_TOKEN",
        "GITHUB_TOKEN",
        "FJO_USER",
        "FORGEJO_USER",
        "FORGEJO_SERVER_URL",
        "GITHUB_SERVER_URL",
        "GITHUB_ACTIONS",
        "FORGEJO_ACTIONS",
        "XDG_CONFIG_HOME",
        "FJO_FORCE_TTY",
        "CLICOLOR_FORCE",
        "SSH_AUTH_SOCK",
    ] {
        c.env_remove(var);
    }
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

fn hosts_toml(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("hosts.toml")).unwrap_or_default()
}

/// The TLS fixtures forgejo-core's tests use: a test CA, and certificates with their keys.
fn tls_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../forgejo-core/tests/fixtures/tls").join(name)
}

// ----------------------------------------------------------------------------- connection flags

/// Bug this prevents: `--header` sent on the checking request and not after, sent to another
/// instance on the same address (by its own command, or by a redirect), or its `$NAME` written to
/// `hosts.toml` as the secret it stands for.
#[test]
fn a_login_header_is_for_its_instance_and_its_secret_is_never_written() {
    const SECRET: &str = "proxy-secret-value";
    let server = Server::start(|asked| match asked.path.as_str() {
        "/one/api/v1/away" => Answer::to("/two/api/v1/user"),
        _ => Answer::user("me"),
    });
    let dir = tmp();
    let fjo = |args: &[&str]| {
        let out = cmd(dir.path())
            .env("PROXY_SECRET", SECRET)
            .args(args)
            .write_stdin("tok\n")
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "fjo {args:?}: {said}");
        assert!(!said.contains(SECRET), "fjo {args:?} printed the header's value: {said}");
        server.take()
    };
    let (one, two) = (format!("{}/one", server.base), format!("{}/two", server.base));

    let login = ["auth", "login", "--with-token", "--host"];
    let asked = fjo(&[&login[..], &[&one, "--header", "X-Proxy: $PROXY_SECRET"]].concat());
    assert!(asked.iter().all(|a| a.header("x-proxy") == Some(SECRET)), "{asked:?}");
    let asked = fjo(&[&login[..], &[&two]].concat());
    assert!(!asked.is_empty() && !asked[0].whole().contains(SECRET), "{asked:?}");
    let saved = hosts_toml(dir.path());
    assert!(saved.contains("$PROXY_SECRET") && !saved.contains(SECRET), "{saved}");

    let asked = fjo(&["api", "user", "--host", &one, "--debug"]);
    assert_eq!(asked[0].header("x-proxy"), Some(SECRET), "a later command sends it");
    let asked = fjo(&["api", "user", "--host", &two, "--debug"]);
    assert_eq!(asked[0].header("x-proxy"), None, "another instance never gets it");
    let asked = fjo(&["api", "away", "--host", &one]);
    let there = asked.iter().find(|a| a.path.starts_with("/two/")).expect("the redirect");
    assert!(!there.whole().contains(SECRET) && !there.whole().contains("tok"), "{there:?}");
}

/// Bug this prevents: an answer from wherever a redirect led printed as the instance's, or taken
/// for the success of a write that nobody carried out. `fjo api` alone goes there, for a read, and
/// says so; what it asks there carries no token.
#[test]
fn an_answer_from_outside_the_instance_is_not_the_instances() {
    let other = Server::start(|_| {
        let total = ("X-Total-Count", "1".to_owned());
        Answer(200, vec![total], r#"[{"login":"somebody"}]"#.to_owned())
    });
    let away = format!("{}/api/v1/user", other.base);
    let server = Server::start(move |asked| match asked.path.as_str() {
        "/api/v1/user" if asked.header("authorization") == Some("token tok") => Answer::user("me"),
        _ => Answer::to(&away),
    });
    let dir = tmp();
    let login = ["auth", "login", "--host", &server.base, "--with-token"];
    cmd(dir.path()).args(login).write_stdin("tok\n").assert().success();
    server.take();
    for args in [
        &["repo", "view", "me/r"][..],
        &["label", "create", "bug", "-c", "ff0000", "-R", "me/r"],
        &["api", "-X", "DELETE", "repos/me/r"],
        &["api", "-f", "a=b", "repos/me/r"],
        &["issue", "attachment", "list", "4", "-R", "me/r"],
        &["issue", "attachment", "upload", "4", "hosts.toml", "-R", "me/r"],
        &["issue", "timeline", "4", "-R", "me/r"],
        &["issue", "edit", "4", "--deadline", "2030-01-02", "-R", "me/r"],
        &["issue", "lock", "4", "-r", "spam", "-R", "me/r"],
        &["milestone", "view", "m", "-R", "me/r"],
    ] {
        let out = cmd(dir.path()).args(args).assert().code(1).stdout("");
        let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
        assert!(err.contains("fjo did not follow") && err.contains(&other.base), "{args:?}: {err}");
        assert!(err.contains("log in there") && !err.contains("auth login"), "{args:?}: {err}");
        assert!(other.take().is_empty(), "{args:?}");
    }
    for args in [&["api", "moved"][..], &["api", "--paginate", "moved"]] {
        let warned = contains("warning: the instance redirected this to").count(1);
        let ok = cmd(dir.path()).args(args).assert().success().stderr(warned);
        ok.stdout(contains("somebody"));
        let there = other.take();
        assert!(!there.is_empty() && !there[0].whole().contains("tok"), "{there:?}");
    }
}

/// Bug this prevents: git asking for one account's credential and being given the active one's, so
/// that a push went out as somebody else, and, once refused, git had nothing to ask.
#[test]
fn git_is_given_the_token_of_the_account_it_names() {
    let dir = tmp();
    let text = "active = \"h.example\"\n[[hosts]]\nname = \"h.example\"\nurl = \"https://h.example\"\n\
                active_login = \"ada\"\n[[hosts.logins]]\nuser = \"ada\"\ntoken = \"adas\"\n\
                [[hosts.logins]]\nuser = \"bot\"\ntoken = \"bots\"\n";
    std::fs::write(dir.path().join("hosts.toml"), text).expect("write hosts.toml");
    let ask = |operation: &str, name: &str, env: Option<&str>, login: &[&str]| {
        let named = if name.is_empty() { String::new() } else { format!("username={name}\n") };
        let mut c = cmd(dir.path());
        if let Some(token) = env {
            c.env("FJO_HOST", "h.example").env("FJO_TOKEN", token);
        }
        let asked = format!("protocol=https\nhost=h.example\n{named}\n");
        let out = c.args(["auth", "git-credential", operation]).args(login).write_stdin(asked);
        String::from_utf8_lossy(&out.assert().success().get_output().stdout).into_owned()
    };
    for (name, password) in [
        ("", "adas"),
        ("ada", "adas"),
        ("bot", "bots"),
        ("Bot", "bots"),
        ("oauth2", "adas"),
        ("x-access-token", "adas"),
        ("git", "adas"),
        ("token", "adas"),
    ] {
        let said = ask("get", name, None, &[]);
        assert!(said.contains(&format!("password={password}\n")), "{name}: {said}");
    }
    assert_eq!(ask("get", "eve", None, &[]), "");
    assert_eq!(ask("get", "bot", None, &["--login", "ada"]), "");
    assert!(ask("get", "git", None, &["--login", "bot"]).contains("password=bots\n"));
    // Nobody saved: the token exported for this host is its own answer.
    assert!(ask("get", "eve", Some("exported"), &[]).contains("password=exported\n"));
    // A refused password is no reason to forget anybody's.
    for operation in ["erase", "store"] {
        assert_eq!(ask(operation, "eve", None, &[]), "");
    }
    assert_eq!(hosts_toml(dir.path()), text);
}

/// `hosts.toml` in `dir` as a link to a file in `kept`, holding `text`.
#[cfg(unix)]
fn hosts_elsewhere(dir: &Path, kept: &Path, text: &str) -> PathBuf {
    let target = kept.join("fjo-hosts.toml");
    std::fs::write(&target, text).expect("write the target");
    chmod(&target, 0o600);
    std::os::unix::fs::symlink(&target, dir.join("hosts.toml")).expect("a link");
    target
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// Bug this prevents: a logout that put a new file in place of a link to `hosts.toml` and said
/// "Logged out", with the token still in the file the link had led to.
#[cfg(unix)]
#[test]
fn a_logout_through_a_link_takes_the_token_out_of_the_target() {
    let server = Server::of("me");
    let (dir, dotfiles) = (tmp(), tmp());
    let target = hosts_elsewhere(dir.path(), dotfiles.path(), "");
    let login = ["auth", "login", "--host", &server.base, "--with-token"];
    cmd(dir.path()).args(login).write_stdin("s3cret-token\n").assert().success();
    assert!(std::fs::read_to_string(&target).unwrap().contains("s3cret-token"));
    let logout = ["auth", "logout", "--host", &server.base, "--yes"];
    cmd(dir.path()).args(logout).assert().success().stdout(contains("Logged me out"));
    assert!(!std::fs::read_to_string(&target).unwrap().contains("s3cret-token"));
    assert!(dir.path().join("hosts.toml").is_symlink());
}

/// `hosts.toml` as a link to a file a secrets manager renders, in a directory that is not the
/// user's to write. Bugs this prevents: a command that only reads failing, or complaining, because
/// it cannot write there; a login or logout that says it is done; a renewed session thrown away,
/// and the command with it, because it cannot be kept.
#[cfg(unix)]
#[test]
fn a_hosts_file_kept_elsewhere_is_read_and_never_said_to_be_saved() {
    let server = Server::start(|asked| match asked.path.as_str() {
        "/login/oauth/access_token" => Answer::ok(
            r#"{"access_token":"fresh","refresh_token":"r2","token_type":"bearer","expires_in":3600}"#,
        ),
        _ => Answer::user("me"),
    });
    let host = server.base.strip_prefix("http://").unwrap();
    let session = format!(
        r#"{{"v":1,"kind":"oauth2","access_token":"stale","refresh_token":"r1","expires_at":"2020-01-01T00:00:00Z","client_id":"c","token_endpoint":"{}/login/oauth/access_token"}}"#,
        server.base
    );
    for (token, sent) in [("s3cret-token", "token s3cret-token"), (&session, "Bearer fresh")] {
        let (dir, secrets) = (tmp(), tmp());
        let text = format!(
            "active = \"{host}\"\n[[hosts]]\nname = \"{host}\"\nurl = \"{}\"\nactive_login = \"me\"\n\
             [[hosts.logins]]\nuser = \"me\"\ntoken = '{token}'\n",
            server.base
        );
        let target = hosts_elsewhere(dir.path(), secrets.path(), &text);
        chmod(&target, 0o400);
        chmod(secrets.path(), 0o500);
        let link = dir.path().join("hosts.toml");
        let names_both = |said: &str| {
            said.contains(link.to_str().unwrap()) && said.contains(target.to_str().unwrap())
        };

        let renewed = token == session;
        // Not by the variable: the store that answered is then something to write down.
        let store = ["config", "set", "credential_store", "file"];
        cmd(dir.path()).args(store).assert().success();
        let read = cmd(dir.path())
            .env_remove("FJO_CREDENTIAL_STORE")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .args(["api", "user"])
            .assert()
            .success()
            .stdout(contains("me"));
        let said = String::from_utf8_lossy(&read.get_output().stderr).into_owned();
        let asked = server.take();
        assert_eq!(asked.last().unwrap().header("authorization"), Some(sent), "{said}");
        if renewed {
            assert!(names_both(&said) && said.contains("this command alone"), "{said}");
            assert_eq!(said.matches("could not save").count(), 1, "{said}");
            assert!(!said.contains("r2") && !said.contains("fresh"), "{said}");
        } else {
            assert_eq!(said, "");
        }
        for args in [
            &["auth", "logout", "--yes"][..],
            &["auth", "login", "--host", host, "--with-token"],
            &["config", "set", "ssh_host", "ssh.example", "--host", host],
        ] {
            let out = cmd(dir.path()).args(args).write_stdin("other\n").assert();
            let out = out.code(1).stdout("");
            let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
            assert!(names_both(&said) && said.contains("make the change there"), "{said}");
            assert!(!said.contains(" set for "), "{said}");
            assert!(server.take().is_empty(), "{args:?} asked before it knew");
        }
        chmod(secrets.path(), 0o700);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
        assert_eq!(std::fs::read_dir(secrets.path()).unwrap().count(), 1);
        assert!(link.is_symlink());
    }
}

/// A header given by its value works, and is said to be stored now.
#[test]
fn a_login_header_given_by_value_is_said_to_be_stored() {
    let server = Server::of("me");
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--with-token", "--header", "X-A: hush"])
        .write_stdin("tok\n")
        .assert()
        .success()
        .stderr(contains("stored in hosts.toml"))
        .stderr(contains("hush").not());
}

/// Bug this prevents: `auth login --client-cert` clearing the old certificate's `client_key`
/// without a word, where `config set client_cert` says so; or clearing it when the certificate
/// named is the one already stored, which the key still belongs to.
#[test]
fn a_login_with_a_new_client_cert_says_the_old_key_was_cleared() {
    let dir = tmp();
    let server = Server::of("me");
    let pem = |f: &str| tls_fixture(f).to_str().unwrap().to_owned();
    let login = |cert: &str, key: Option<&str>| {
        let mut c = cmd(dir.path());
        c.args(["auth", "login", "--host", &server.base, "--with-token", "--client-cert", cert]);
        if let Some(k) = key {
            c.args(["--client-key", k]);
        }
        c.write_stdin("tok\n").assert().success()
    };
    login(&pem("client.pem"), Some(&pem("client.key")))
        .stderr(contains("client_key cleared").not());
    // The same certificate again: its key still belongs to it, and stays.
    login(&pem("client.pem"), None).stderr(contains("client_key cleared").not());
    let text = hosts_toml(dir.path());
    assert!(text.contains("client.key"), "{text}");
    // Another certificate, holding its own key: the old key goes, said as `config set` says it.
    let both = dir.path().join("both.pem");
    let read = |f: &str| std::fs::read_to_string(tls_fixture(f)).unwrap();
    std::fs::write(&both, read("server.pem") + &read("server.key")).unwrap();
    login(both.to_str().unwrap(), None).stderr(contains("client_key cleared"));
    let text = hosts_toml(dir.path());
    assert!(!text.contains("client.key"), "{text}");
}

/// Bug this prevents: a client certificate renewed in place (the same path, a new key) refused
/// by `config set client_cert` because the old key no longer fits it, and refused by
/// `auth login --client-cert --client-key` because the certificate was checked against the old
/// key before the new one was set.
#[test]
fn a_certificate_renewed_in_place_is_taken_by_config_set_and_by_login() {
    let dir = tmp();
    let server = Server::of("me");
    let copy = |from: &str, to: &str| {
        std::fs::copy(tls_fixture(from), dir.path().join(to)).unwrap();
    };
    let at = |f: &str| dir.path().join(f).to_str().unwrap().to_owned();
    let login = |cert: &str, key: &str| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &server.base, "--with-token"])
            .args(["--client-cert", cert, "--client-key", key])
            .write_stdin("tok\n")
            .assert()
            .success()
    };
    copy("client.pem", "me.pem");
    copy("client.key", "old.key");
    login(&at("me.pem"), &at("old.key"));
    // Renewed in place, its new key beside it: one login sets the pair, said as no clearing.
    copy("server.pem", "me.pem");
    copy("server.key", "new.key");
    login(&at("me.pem"), &at("new.key")).stderr(contains("client_key cleared").not());
    let text = hosts_toml(dir.path());
    assert!(text.contains("new.key") && !text.contains("old.key"), "{text}");
    // Renewed again, through config set: the key it no longer fits is cleared, and said.
    copy("client.pem", "me.pem");
    cmd(dir.path())
        .args(["config", "set", "client_cert", &at("me.pem"), "--host", &server.base])
        .assert()
        .success()
        .stderr(contains("client_key cleared"));
}

/// Bug this prevents: a login that failed leaving its connection flags behind in `hosts.toml`, or
/// a bad file accepted and only failing the next command.
#[test]
fn login_flags_are_saved_only_on_success() {
    let dir = tmp();
    let refusing = Server::start(|_| Answer(401, Vec::new(), r#"{"message":"no"}"#.into()));
    let login = |flag: &str, value: &str| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &refusing.base, "--with-token", flag, value])
            .write_stdin("tok\n")
            .assert()
    };
    login("--header", "X-A: 1").code(4);
    let ca = tls_fixture("ca.pem");
    login("--ca-file", ca.to_str().unwrap()).code(4);
    assert!(!dir.path().join("hosts.toml").exists());
    refusing.take();

    let junk = dir.path().join("junk.pem");
    std::fs::write(&junk, "not a certificate").unwrap();
    login("--ca-file", junk.to_str().unwrap()).code(2).stderr(contains("ca_file"));
    login("--header", "Cookie: x").code(2).stderr(contains("cannot be configured"));
    assert!(refusing.take().is_empty(), "refused before anything was sent");
}

/// `--ca-file` is kept for later commands, and says what git makes of it.
#[test]
fn a_login_keeps_its_ca_file_and_says_what_git_makes_of_it() {
    let dir = tmp();
    let server = Server::of("me");
    let ca = tls_fixture("ca.pem");
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--with-token", "--ca-file"])
        .arg(&ca)
        .write_stdin("tok\n")
        .assert()
        .success()
        .stderr(contains("git").and(contains("alone")));
    assert!(hosts_toml(dir.path()).contains("ca_file = "));
}

/// Bug this prevents: `--insecure-skip-tls-verify` on a login turned into a setting that skips
/// certificate checks for good.
#[test]
fn a_login_without_certificate_checks_does_not_store_that() {
    let dir = tmp();
    let server = Server::of("me");
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--with-token"])
        .arg("--insecure-skip-tls-verify")
        .write_stdin("tok\n")
        .assert()
        .success()
        .stderr(contains("fjo config set ca_file /path/to/ca.pem --host"));
    assert!(!hosts_toml(dir.path()).contains("insecure"));
}

// -------------------------------------------------------------------------------- SSH signatures

/// The SSH fixtures forgejo-core's tests use: keys made with `ssh-keygen` that protect nothing.
fn ssh_fixture(name: &str) -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../forgejo-core/tests/fixtures/ssh");
    dir.canonicalize().unwrap().join(name).to_str().unwrap().to_owned()
}

/// Bug this prevents: a login's signature sent to another instance: one on the same address under
/// another path (by its own command, by a redirect, or by a URL given to it), or to the
/// instance's web routes. A signature is good for a few seconds to anyone who has it.
#[test]
fn a_signature_goes_to_its_own_instance_alone() {
    let server = Server::start(|asked| match asked.path.as_str() {
        "/one/api/v1/away" => Answer::to("/two/api/v1/user"),
        "/one/api/v1/web" => Answer::to("/one/attachments/1"),
        _ => Answer::user("me"),
    });
    let dir = tmp();
    let (one, two) = (format!("{}/one", server.base), format!("{}/two", server.base));
    let fjo = |args: &[&str]| {
        let out = cmd(dir.path()).args(args).write_stdin("tok\n").output().unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "fjo {args:?}: {said}");
        (server.take(), said)
    };

    let key = ssh_fixture("ed25519");
    let (asked, said) = fjo(&["auth", "login", "--host", &one, "--ssh-key", &key]);
    assert!(asked.iter().all(|a| a.header("signature").is_some()), "{asked:?}");
    assert!(asked.iter().all(|a| a.header("authorization").is_none()), "{asked:?}");
    assert!(said.contains("Signing with SHA256:"), "{said}");
    fjo(&["auth", "login", "--host", &two, "--with-token"]);
    let saved = hosts_toml(dir.path());
    assert!(saved.contains(&key) && !saved.contains("PRIVATE KEY"), "{saved}");

    let (asked, said) = fjo(&["api", "user", "--host", &one, "--debug"]);
    let signature = asked[0].header("signature").expect("a later command signs").to_owned();
    let raw = signature.split_once(",signature=\"").expect("a signature").1.trim_end_matches('"');
    assert!(!said.contains(raw), "--debug printed the signature: {said}");
    let (asked, _) = fjo(&["api", "user", "--host", &two]);
    assert_eq!(asked[0].header("signature"), None);
    assert_eq!(asked[0].header("authorization"), Some("token tok"));
    let (asked, _) = fjo(&["api", "away", "--host", &one]);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].header("signature").is_some());
    assert_eq!(asked[1].header("signature"), None, "{asked:?}");
    assert_eq!(asked[1].header("authorization"), None, "{asked:?}");

    // A write that is only shown is not signed, and what is shown says nothing of a signature.
    let (asked, said) = fjo(&["api", "-X", "DELETE", "repos/o/r", "--host", &one, "--dry-run"]);
    assert!(asked.iter().all(|a| a.method == "GET"), "{asked:?}");
    assert!(!said.to_ascii_lowercase().contains("signature"), "{said}");
}

/// Bug this prevents: a login over plain http, where the token, the password or a signature can be
/// read on the way, saying so for one way of logging in and not for the others; or saying so of
/// this machine, which nobody is on the way to.
#[test]
fn every_way_to_log_in_warns_of_plain_http() {
    // `git.test` is reached through the proxy, this server, which then answers for it.
    let server = Server::start(|asked| match asked.path.strip_prefix("http://git.test") {
        Some("/user/login") => Answer(200, Vec::new(), "wrong".into()),
        _ => Answer::user("ada"),
    });
    let key = ssh_fixture("ed25519");
    for args in [
        &["--with-token"][..],
        &["--with-password", "--login", "ada"],
        &["--with-password", "--create-token", "--login", "ada"],
        &["--ssh-key", &key],
    ] {
        for (host, warned) in [("http://git.test", 1), (server.base.as_str(), 0)] {
            let dir = tmp();
            let out = cmd(dir.path())
                .env("HTTP_PROXY", &server.base)
                .env("NO_PROXY", "127.0.0.1")
                .args(["auth", "login", "--host", host])
                .args(args)
                .write_stdin("hunter2\n")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert_eq!(said.matches("is plain http").count(), warned, "{host} {args:?}: {said}");
            assert!(!server.take().is_empty(), "{host} {args:?}: {said}");
        }
    }
}

/// Bug this prevents: a login at `http://` of an instance that redirects to `https://` sending the
/// token or password unencrypted, and every later command doing it again. The login goes on at
/// `https://`; here nobody answers there, and nothing was sent before.
#[test]
fn a_login_follows_the_instance_to_https_before_it_sends_anything() {
    let server = Server::start(|asked| Answer::to(asked.path.replacen("http://", "https://", 1)));
    let key = ssh_fixture("ed25519");
    for args in [
        &["--with-token"][..],
        &["--with-password", "--login", "ada"],
        &["--with-password", "--create-token", "--login", "ada"],
        &["--ssh-key", &key],
    ] {
        let dir = tmp();
        let moved = "note: http://git.test redirects to https://git.test; fjo logs in there";
        cmd(dir.path())
            .env("HTTP_PROXY", &server.base)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .args(["auth", "login", "--host", "http://git.test"])
            .args(args)
            .write_stdin("hunter2\n")
            .assert()
            .failure()
            .stderr(contains(moved).and(contains("plain http").not()));
        assert!(server.take().is_empty(), "{args:?}");
    }
}

/// Bug this prevents: the same with an address written `HTTP://` by hand, which was not asked
/// whether it moved; and a login kept at the `http://` address after it was checked at another
/// saved host's, so that every later command sent the credential unencrypted first.
#[test]
fn a_saved_host_that_moved_to_https_is_never_logged_in_to_over_http() {
    let server = Server::start(|asked| Answer::to(asked.path.replacen("http://", "https://", 1)));
    let helper = "[credential \"http://git.test\"]\n\thelper = !fjo auth git-credential\n";
    let login = |host: &str, hosts: &str| {
        let dir = tmp();
        std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
        std::fs::write(dir.path().join("gitconfig"), helper).unwrap();
        let out = cmd(dir.path())
            .env("HTTP_PROXY", &server.base)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("gitconfig"))
            .args(["auth", "login", "--host", host, "--with-token"])
            .write_stdin("tok\n")
            .output()
            .unwrap();
        assert!(server.take().is_empty(), "something was sent over http");
        assert_eq!(hosts_toml(dir.path()), hosts);
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let one = "[[hosts]]\nname = \"git.test\"\nurl = \"HTTP://git.test\"\n";
    let (_, said) = login("git.test", one);
    assert!(said.contains("redirects to https://git.test; fjo logs in there"), "{said}");
    assert!(said.contains("fjo auth setup-git --host git.test`"), "{said}");
    let (_, said) = login("https://git.test", one);
    assert!(said.contains("fjo auth setup-git --host git.test`"), "{said}");

    let two = "[[hosts]]\nname = \"git.test\"\nurl = \"http://git.test\"\n\n\
               [[hosts]]\nname = \"git.test:443\"\nurl = \"https://me:s3cret@git.test:443\"\n";
    let (code, said) = login("git.test", two);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("fjo auth login --host git.test:443"), "{said}");
    assert!(!said.contains("s3cret") && !said.contains("fjo logs in there"), "{said}");
}

/// A signed write to an address that moved to `https://` would have to be signed again, for what
/// the server chose; it is not, and the error has the login that ends it.
#[test]
fn a_signed_write_to_an_address_that_moved_says_how_to_log_in_again() {
    let server = Server::start(|asked| match asked.path.as_str() {
        "/api/v1/user" => Answer::user("ada"),
        _ => Answer::to("https://git.test/api/v1/moved"),
    });
    let dir = tmp();
    let key = ssh_fixture("ed25519");
    let login = ["auth", "login", "--host", &server.base, "--ssh-key", &key];
    cmd(dir.path()).args(login).assert().success();
    let host = server.base.trim_start_matches("http://");
    let moved = hosts_toml(dir.path()).replace(host, "git.test");
    std::fs::write(dir.path().join("hosts.toml"), moved).unwrap();
    server.take();
    cmd(dir.path())
        .env("HTTP_PROXY", &server.base)
        .args(["api", "-X", "DELETE", "moved"])
        .assert()
        .code(1)
        .stderr(contains("fjo auth login --host https://git.test"));
    assert_eq!(server.take().len(), 1);
}

/// Bug this prevents: a server a signed request goes to choosing with a redirect what else the key
/// signs. It could use that signature on another instance.
#[test]
fn a_server_never_chooses_what_is_signed() {
    let server = Server::start(|asked| match asked.path.split('?').next().unwrap_or_default() {
        "/api/v1/repos/me/old" => Answer::to("/api/v1/repos/me/new"),
        "/api/v1/repos/me/bait" => Answer::to("/api/v1/user/emails"),
        _ => Answer::user("me"),
    });
    let dir = tmp();
    let key = ssh_fixture("ed25519");
    let login = ["auth", "login", "--host", &server.base, "--ssh-key", &key];
    cmd(dir.path()).args(login).assert().success();
    server.take();
    let refused = |path: &str, says: &str| {
        cmd(dir.path()).args(["api", path]).assert().code(1).stderr(contains(says));
        assert_eq!(server.take().len(), 1, "{path}");
    };
    refused("repos/me/old", "the repository is now called me/new");
    refused("repos/me/bait", "refused to sign a request to an address the server chose");
}

/// Bug this prevents: a signature sent to another server because the login's own named it, as the
/// next page of a list or as where a release's file is. Only addresses fjo builds are signed.
#[test]
fn no_other_server_named_in_an_answer_sees_a_signature() {
    let other = Server::start(|_| Answer::ok("[]"));
    let named = other.base.clone();
    let server = Server::start(move |asked| {
        let (path, query) = asked.path.split_once('?').unwrap_or((&asked.path, ""));
        let file = |id: u32, kind: &str| {
            format!(
                r#"{{"id":{id},"name":"{kind}","size":2,"uuid":"u{id}","type":"{kind}",
                   "browser_download_url":"{named}/{kind}"}}"#
            )
        };
        match path {
            "/api/v1/user/repos" if query.contains("page=2") => Answer::ok("[]"),
            "/api/v1/user/repos" => {
                let next = format!("<{named}/api/v1/user/repos?page=2>; rel=\"next\"");
                Answer(200, vec![("Link", next)], r#"[{"id":1}]"#.to_owned())
            }
            "/api/v1/repos/o/r/releases/tags/v1" => {
                let files = [file(1, "external"), file(2, "attachment")].join(",");
                Answer::ok(format!(r#"{{"id":1,"tag_name":"v1","assets":[{files}]}}"#))
            }
            "/api/v1/repos/o/r/issues/4/assets" => {
                let own = r#"{"id":3,"name":"stored","size":2,"uuid":"u3","type":"attachment",
                    "browser_download_url":"https://git.test/attachments/u3"}"#;
                Answer::ok(format!("[{},{},{own}]", file(1, "external"), file(2, "attachment")))
            }
            // An instance may keep its files in object storage.
            "/attachments/u3" => Answer::to(format!("{named}/bucket/u3")),
            _ => Answer::user("me"),
        }
    });
    let dir = tmp();
    let key = ssh_fixture("ed25519");
    let login = ["auth", "login", "--host", &server.base, "--ssh-key", &key];
    cmd(dir.path()).args(login).assert().success();
    server.take();

    cmd(dir.path()).args(["api", "user/repos", "--paginate"]).assert().success();
    let mut pages = server.take();
    pages.retain(|a| a.path.contains("user/repos"));
    assert_eq!(pages.len(), 2, "the second page is asked for by its number: {pages:?}");
    assert!(pages.iter().all(|a| a.header("signature").is_some()), "{pages:?}");
    assert!(other.take().is_empty(), "the next page was asked of the other server");

    let get = |what: &[&str], pattern: &str| {
        let into = ["-R", "o/r", "-p", pattern, "--dir", ".", "--clobber"];
        cmd(dir.path()).args(what).args(into).output().unwrap()
    };
    let (release, issue) =
        (&["release", "download", "v1"][..], &["issue", "attachment", "download", "4"][..]);
    for (what, pattern) in [(release, "external"), (issue, "external"), (issue, "stored")] {
        let out = get(what, pattern);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let asked = other.take();
        assert_eq!(asked.len(), 1, "{asked:?}");
        for name in ["signature", "authorization", "cookie"] {
            assert_eq!(asked[0].header(name), None, "{asked:?}");
        }
    }
    for what in [release, issue] {
        assert!(!get(what, "attachment").status.success(), "the instance's own files are on it");
        assert!(other.take().is_empty(), "{what:?}");
    }
}

/// Bug this prevents: a private file said to be gone, when a login that signs its requests asked
/// for it as nobody, which only another kind of login changes.
#[test]
fn a_file_a_signing_login_cannot_fetch_is_not_said_to_be_gone() {
    const FILES: &str = r#"[{"id":3,"name":"a.txt","size":2,"uuid":"u3","type":"attachment",
        "browser_download_url":"https://git.test/attachments/u3"}]"#;
    let key = ssh_fixture("ed25519");
    for refused in [404, 403] {
        let server =
            Server::start(move |asked| match asked.path.split('?').next().unwrap_or_default() {
                "/api/v1/repos/o/r/issues/4/assets" => Answer::ok(FILES),
                "/api/v1/repos/o/r/releases/tags/v1" => {
                    Answer::ok(format!(r#"{{"id":1,"tag_name":"v1","assets":{FILES}}}"#))
                }
                "/api/v1/repos/o/r/pulls/4" => Answer::ok(r#"{"id":4,"number":4,"title":"t"}"#),
                "/attachments/u3" => Answer(refused, Vec::new(), String::new()),
                _ => Answer::user("me"),
            });
        for signs in [true, false] {
            let dir = tmp();
            let how = if signs { &["--ssh-key", &key][..] } else { &["--with-token"] };
            let login = ["auth", "login", "--host", &server.base];
            cmd(dir.path()).args(login).args(how).write_stdin("tok\n").assert().success();
            for what in [
                &["release", "download", "v1"][..],
                &["issue", "attachment", "download", "4"],
                &["pr", "attachment", "download", "4"],
            ] {
                let out = cmd(dir.path()).args(what).args(["-R", "o/r"]).assert().failure();
                let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
                let said = err.split_whitespace().collect::<Vec<_>>().join(" ");
                let token = format!("fjo auth login --host {} --with-token", server.base);
                let as_nobody = said.contains("without a login") && said.contains(&token);
                assert_eq!(as_nobody, signs, "{what:?} {refused}: {err}");
                assert_eq!(said.contains("the file is gone"), !signs && refused == 404, "{err}");
                // Advice on numbers, and on an account that did not ask.
                for stray in ["auth status", "number shown in the web", "confirm who you are"] {
                    let fits = !signs && refused == 403;
                    assert!(fits || !said.contains(stray), "{stray}: {err}");
                }
            }
        }
    }
}

/// Bug this prevents: nobody told that a server can use a signature on another instance with the
/// same key, least of all when fjo itself has such a login.
#[test]
fn a_login_with_a_key_another_host_has_names_that_host() {
    let server = Server::of("me");
    let dir = tmp();
    let key = ssh_fixture("ed25519");
    let login = |path: &str| {
        let host = format!("{}/{path}", server.base);
        let args = ["auth", "login", "--host", &host, "--ssh-key", &key];
        let out = cmd(dir.path()).args(args).output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let first = login("one");
    assert!(first.contains("note: use a key that is only on"), "{first}");
    let again = login("one");
    assert!(!again.contains("also signs for"), "its own login is no other: {again}");
    let second = login("two");
    let one = format!("{}/one", server.base.trim_start_matches("http://"));
    assert!(second.contains(&format!("this key also signs for {one}")), "{second}");
    assert!(!second.contains("plain http"), "loopback is on no network: {second}");

    // What is not known is not taken for a no.
    let file = dir.path().join("hosts.toml");
    let hosts = std::fs::read_to_string(&file).unwrap();
    let hosts = hosts.lines().filter(|l| !l.starts_with("token = ")).collect::<Vec<_>>();
    std::fs::write(&file, hosts.join("\n")).unwrap();
    let third = login("three");
    let both = format!("the login on {one}, {}", one.replace("/one", "/two"));
    assert!(third.contains(&both) && third.contains("could not be read"), "{third}");
}

/// Bug this prevents: `fjo api -H 'Host: …'` signed for the address and sent with another `Host`,
/// which Forgejo answers as if there were no login at all.
#[test]
fn a_signed_request_is_for_no_other_host_than_it_is_sent_to() {
    let server = Server::of("me");
    let dir = tmp();
    let login = ["auth", "login", "--host", &server.base, "--ssh-key", &ssh_fixture("ed25519")];
    cmd(dir.path()).args(login).assert().success();
    server.take();
    let own = server.base.trim_start_matches("http://");
    let ask =
        |host: &str| cmd(dir.path()).args(["api", "user", "-H", &format!("Host: {host}")]).assert();
    ask("git.internal").code(2).stderr(contains("leave out the Host header"));
    assert!(server.take().is_empty(), "nothing is sent");
    ask(own).success();
    assert!(server.take()[0].header("signature").is_some());
}

/// Bug this prevents: a login saved for a key Forgejo does not know. It answers a signature it
/// does not accept as if there were none, so only the 401 says so.
#[test]
fn a_signature_that_is_not_accepted_saves_nothing() {
    let refusing =
        Server::start(|_| Answer(401, Vec::new(), r#"{"message":"token is required"}"#.into()));
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", &refusing.base, "--ssh-key", &ssh_fixture("ed25519")])
        .assert()
        .code(4)
        .stderr(contains("did not accept the signature of your SSH key"))
        .stderr(contains(format!("{}/user/settings/keys", refusing.base)))
        // The API takes no token for adding a key.
        .stderr(contains("user key add").not());
    assert!(!dir.path().join("hosts.toml").exists());
}

/// Bug this prevents: a request sent, or a login saved, with a key that cannot sign.
#[test]
fn a_key_that_cannot_sign_is_refused_before_anything_is_sent() {
    let server = Server::of("me");
    let dir = tmp();
    let refused = |args: &[&str], code: i32, says: &str| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &server.base])
            .args(args)
            .assert()
            .code(code)
            .stderr(contains(says));
        assert!(server.take().is_empty(), "{args:?}");
        assert!(!dir.path().join("hosts.toml").exists(), "{args:?}");
    };
    refused(&["--ssh-agent-key"], 4, "ssh-agent");
    refused(&["--ssh-key", "/nonexistent/id"], 4, "/nonexistent/id");
    let locked = ssh_fixture("encrypted_ed25519");
    refused(&["--ssh-key", &locked], 4, "--ssh-agent-key");
    refused(&["--ssh-agent-key", "id_rsa"], 2, "SHA256:");
    refused(&["--ssh-key", &locked, "--with-token"], 2, "cannot be used with");
}

/// Bug this prevents: something that is not a token handed out as one to git, a script or a
/// git configuration; and a listing answered as nobody, with less in it and exit 0, because the
/// key had gone.
#[test]
fn a_signing_login_has_no_token_to_hand_out() {
    let server = Server::of("me");
    let dir = tmp();
    let key = dir.path().join("id");
    std::fs::copy(ssh_fixture("ed25519"), &key).unwrap();
    // Relative to the shell's directory, and saved so that another directory finds it.
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--ssh-key", "id"])
        .assert()
        .success();

    cmd(dir.path())
        .args(["auth", "token"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(contains("no token to print").and(contains("--with-token")));
    let host = server.base.trim_start_matches("http://");
    cmd(dir.path())
        .args(["auth", "git-credential", "get"])
        .write_stdin(format!("protocol=http\nhost={host}\n\n"))
        .assert()
        .success()
        .stdout("")
        .stderr(contains("fjo config set git_protocol ssh"));
    cmd(dir.path())
        .args(["auth", "setup-git"])
        .assert()
        .code(2)
        .stderr(contains("fjo config set git_protocol ssh"));
    assert!(!dir.path().join(".gitconfig").exists());

    let status = cmd(dir.path()).args(["auth", "status", "--json", "login,ssh_key"]).output();
    let status = String::from_utf8(status.unwrap().stdout).unwrap();
    assert!(status.contains("SHA256:") && status.contains("/id)"), "{status}");
    cmd(dir.path()).args(["auth", "status"]).assert().success().stdout(contains("Token").not());

    std::fs::remove_file(&key).unwrap();
    server.take();
    cmd(dir.path()).args(["api", "user"]).assert().code(4).stderr(contains("SSH key"));
    cmd(dir.path()).args(["auth", "status"]).assert().code(4);
    assert!(server.take().is_empty(), "nothing goes out as nobody's");
    cmd(dir.path()).args(["config", "list"]).assert().success();
}

/// Bug this prevents: an upload that looks at the version first and is then refused, or is sent
/// as nobody to a registry that reads no signature.
#[test]
fn a_signing_login_uploads_no_package() {
    let server = Server::of("me");
    let dir = tmp();
    let key = ssh_fixture("ed25519");
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--ssh-key", &key])
        .assert()
        .success();
    server.take();
    let file = dir.path().join("f.bin");
    std::fs::write(&file, "x").unwrap();
    cmd(dir.path())
        .args(["package", "upload", "tool", "1.0"])
        .arg(&file)
        .assert()
        .code(2)
        .stderr(contains("package registry does not accept").and(contains("--with-token")));
    assert!(server.take().is_empty());
}

// ------------------------------------------------------------------------ a token by a password

/// An instance, at the root and under `/forge`, that makes tokens as Forgejo does: for `ada`'s
/// password alone, with her two-factor `code` when she has one, and never for a token.
fn token_maker(code: Option<&'static str>) -> Server {
    Server::start(move |asked| {
        let no = |message: &str| Answer(401, Vec::new(), format!(r#"{{"message":"{message}"}}"#));
        let auth = asked.header("authorization").unwrap_or_default();
        // `ada:hunter2` and `ada@example.org:hunter2`.
        let known = ["Basic YWRhOmh1bnRlcjI=", "Basic YWRhQGV4YW1wbGUub3JnOmh1bnRlcjI="];
        if auth.starts_with("Basic ") {
            if !known.contains(&auth) {
                return no("user's password is invalid [uid: 1, name: ada]");
            }
            if code.is_some() && asked.header("x-forgejo-otp") != code {
                return no("invalid provided OTP");
            }
        }
        match (asked.method.as_str(), asked.path.trim_start_matches("/forge")) {
            ("GET", "/api/v1/user") if !auth.is_empty() => Answer::user("ada"),
            ("POST", "/api/v1/users/ada/tokens") if !auth.starts_with("Basic ") => {
                no("auth method not allowed")
            }
            ("POST", "/api/v1/users/ada/tokens") if asked.body.contains("taken") => Answer(
                400,
                Vec::new(),
                r#"{"message":"access token name has been used already"}"#.into(),
            ),
            ("POST", "/api/v1/users/ada/tokens") => {
                Answer(201, Vec::new(), r#"{"id":7,"name":"n","sha1":"made-token"}"#.into())
            }
            _ => Answer(404, Vec::new(), r#"{"message":"no"}"#.into()),
        }
    })
}

/// Bug this prevents: the password sent anywhere but to the instance being logged in to, or with
/// anything after the token is made; the password or the token printed (`--debug` included), or
/// the password saved.
#[test]
fn a_password_makes_a_token_and_goes_nowhere_else() {
    let server = token_maker(Some("123456"));
    let other = Server::of("ada");
    let dir = tmp();
    // Another instance is saved, active, and on the same host name.
    cmd(dir.path())
        .args(["auth", "login", "--host", &other.base, "--with-token"])
        .write_stdin("tok\n")
        .assert()
        .success();
    other.take();

    let host = format!("{}/forge", server.base);
    let out = cmd(dir.path())
        .args(["auth", "login", "--host", &host, "--with-password", "--create-token"])
        // The account's address signs in as well; the token is made and saved for its login.
        .args(["--login", "ada@example.org", "--otp", "123456", "--debug"])
        .args(["--scope", "write:repository", "--token-name", "ci"])
        .write_stdin("hunter2\n")
        .output()
        .unwrap();
    let said =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{said}");
    let basic = "YWRhQGV4YW1wbGUub3JnOmh1bnRlcjI=";
    for secret in ["hunter2", "made-token", "123456", basic] {
        assert!(!said.contains(secret), "{secret} was printed: {said}");
    }
    assert!(said.contains("as ada") && said.contains("saved as ada"), "{said}");
    assert!(said.contains("read:user is added") && said.contains("named ci"), "{said}");

    let asked = server.take();
    assert!(asked.iter().all(|a| a.path.starts_with("/forge/api/v1/")), "{asked:?}");
    let body = &asked.iter().find(|a| a.method == "POST").expect("a token made").body;
    assert_eq!(body, r#"{"name":"ci","scopes":["write:repository","read:user"]}"#);
    let last = asked.last().unwrap();
    assert_eq!(last.header("authorization"), Some("token made-token"), "checked with the token");
    assert!(!last.whole().contains(basic) && !last.whole().contains("123456"), "{last:?}");
    assert!(other.take().is_empty());

    let saved = hosts_toml(dir.path());
    assert!(saved.contains("made-token") && !saved.contains("hunter2"), "{saved}");
    assert!(saved.contains("read:user") && !saved.contains("ada@example.org"), "{saved}");
}

/// Bug this prevents: a refused password sent on (or again), a token already made made again,
/// and a refusal reported as a token's, with advice to make the one the account cannot.
#[test]
fn a_password_that_makes_no_token_says_why_and_saves_nothing() {
    let dir = tmp();
    let login = |server: &Server, extra: &[&str], password: &str| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &server.base, "--with-password", "--create-token"])
            .args(["--login", "ada"])
            .args(extra)
            .write_stdin(format!("{password}\n"))
            .assert()
    };
    let server = token_maker(None);
    login(&server, &[], "wrong")
        .code(4)
        .stderr(contains("did not accept the login and password"))
        .stderr(contains("wrong").not());
    assert_eq!(server.take().len(), 1, "a refused password is not sent again");
    login(&server, &["--token-name", "taken"], "hunter2").code(2).stderr(contains("--token-name"));

    let two_factors = token_maker(Some("123456"));
    login(&two_factors, &[], "hunter2").code(2).stderr(contains("--otp"));
    login(&two_factors, &["--otp", "000000"], "hunter2")
        .code(4)
        .stderr(contains("did not accept the two-factor code"));
    assert!(two_factors.take().iter().all(|a| a.method == "GET"), "no token was made");
    assert!(!dir.path().join("hosts.toml").exists());

    // A server that is down for a moment, where a token's request is tried again.
    let busy = Server::start(|_| Answer(503, vec![("Retry-After", "0".into())], "{}".into()));
    login(&busy, &[], "hunter2").failure();
    assert_eq!(busy.take().len(), 1, "a password is not sent again unasked");

    // Made, and then not checkable: it is on the account, so it is said where to delete it.
    let broken = Server::start(|asked| match asked.header("authorization") {
        Some(auth) if auth.starts_with("token ") => Answer(403, Vec::new(), "{}".into()),
        _ if asked.method == "POST" => Answer(201, Vec::new(), r#"{"sha1":"made-token"}"#.into()),
        _ => Answer::user("ada"),
    });
    login(&broken, &["--token-name", "ci"], "hunter2")
        .failure()
        .stderr(contains("the token ci was made"))
        .stderr(contains("/user/settings/applications"))
        .stderr(contains("made-token").not());
    assert!(!dir.path().join("hosts.toml").exists());
}

/// Bug this prevents: the token printed by the error about an answer that could not be read, by
/// each command that asks for one.
#[test]
fn a_token_in_an_unreadable_answer_is_not_printed() {
    let dir = tmp();
    let server = Server::start(|asked| match asked.method.as_str() {
        "POST" => Answer(201, Vec::new(), r#"{"id":"seven","sha1":"made-token","name":"ci"#.into()),
        _ => Answer::user("ada"),
    });
    let host = ["--host", &server.base];
    let makes: [&[&str]; 3] = [
        &["auth", "login", "--with-password", "--create-token", "--login", "ada"],
        &["user", "token", "create", "ci", "--username", "ada", "--scope", "read:user"],
        &["raw", "user", "create-token", "ada", "--name", "ci"],
    ];
    for args in makes {
        let mut run = cmd(dir.path());
        if args[0] != "auth" {
            run.env("FORGEJO_TOKEN", "tok");
        }
        run.args(args)
            .args(host)
            .arg("--debug")
            .write_stdin("hunter2\n")
            .assert()
            .failure()
            .stdout("")
            .stderr(contains("can hold a credential"))
            .stderr(contains("made-token").not())
            .stderr(contains("hunter2").not());
    }
}

/// Bug this prevents: an empty token saved as the login, or printed as the result; a redirect
/// followed as a `GET`, whose answer is no new token; and a token left on the account by an
/// answer that was lost, which the error did not name.
#[test]
fn a_token_that_may_have_been_made_is_named_and_never_saved_empty() {
    let answers: [(Answer, bool); 5] = [
        (Answer(201, Vec::new(), r#"{"id":7,"name":"ci","sha1":""}"#.into()), true),
        (Answer(200, Vec::new(), "{}".into()), true),
        (Answer(201, Vec::new(), "<html>".into()), true),
        (Answer(502, Vec::new(), "{}".into()), true),
        (Answer(303, vec![("Location", "/api/v1/user".into())], String::new()), false),
    ];
    for (answer, may_be_there) in answers {
        let dir = tmp();
        let said = answer.0;
        let server = Server::start(move |asked| match asked.method.as_str() {
            "POST" => Answer(answer.0, answer.1.clone(), answer.2.clone()),
            _ => Answer::user("ada"),
        });
        let login = ["auth", "login", "--with-password", "--create-token", "--login", "ada"];
        let makes: [&[&str]; 2] = [
            &[&login[..], &["--token-name", "ci"]].concat(),
            &["user", "token", "create", "ci", "--username", "ada", "--scope", "read:user"],
        ];
        for args in makes {
            let mut run = cmd(dir.path());
            if args[0] == "user" {
                run.env("FORGEJO_TOKEN", "tok");
            }
            let out = run
                .args(args)
                .args(["--host", &server.base])
                .write_stdin("hunter2\n")
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            // A note is wrapped to the width.
            let err = err.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(!out.status.success() && out.stdout.is_empty(), "{said} {args:?}: {err}");
            let page = format!("{}/user/settings/applications", server.base);
            assert_eq!(err.contains("a token named ci may have been made"), may_be_there, "{err}");
            assert!(!err.contains("may have arrived"), "said twice: {err}");
            // Nothing is saved that a command could run with.
            assert!(args[0] == "user" || !err.contains("fjo api"), "{err}");
            assert_eq!(err.contains(&page), may_be_there, "{err}");
            assert_eq!(err.contains("does not follow a redirect"), said == 303, "{err}");
            assert!(!dir.path().join("hosts.toml").exists(), "{said}");
            let asked = server.take();
            assert_eq!(asked.iter().filter(|a| a.method == "POST").count(), 1, "{asked:?}");
            assert_eq!(asked.last().unwrap().method, "POST", "{said}: nothing after it: {asked:?}");
        }
    }
}

/// Bug this prevents: an instance's `insecure`, CA or client certificate applied to the proxy in
/// front of it, which was then not verified, vouched for by the instance's CA, or handed the
/// client certificate: one TLS configuration serves both.
#[test]
fn a_hosts_tls_settings_are_not_taken_to_an_https_proxy() {
    let dir = tmp();
    let server = Server::of("ada");
    let plain = Server::of("ada");
    // Hangs up on whoever connects, and counts them.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let met = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = met.clone();
    std::thread::spawn(move || {
        for _ in listener.incoming() {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let met = || met.swap(0, std::sync::atomic::Ordering::SeqCst);
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--with-token"])
        .write_stdin("tok\n")
        .assert()
        .success();
    let (_, host) = server.base.split_once("://").unwrap();
    let run = |proxy: &str, args: &[&str]| {
        let mut c = cmd(dir.path());
        c.args(args).env("HTTP_PROXY", proxy).env_remove("NO_PROXY").env_remove("no_proxy");
        c.write_stdin("hunter2\n").assert()
    };
    let user = ["api", "user"];
    let https = format!("https://me:s3cret@{at}");
    let refused = format!("{host} has insecure set");
    // Nothing of the instance's is set: the proxy is reached.
    run(&https, &user).code(6);
    assert!(met() > 0);
    cmd(dir.path()).args(["config", "set", "insecure", "true", "--host", host]).assert().success();
    server.take();
    // The web session is a client of its own.
    let web = ["auth", "login", "--with-password", "--login", "ada", "--host", host];
    for args in [&user[..], &web] {
        run(&https, args)
            .code(2)
            .stderr(contains(&refused))
            .stderr(contains(format!("https://{at}")))
            .stderr(contains("s3cret").not());
    }
    // However the address is spelled: these are escaped before they are sent, not refused.
    for path in ["repos/a b/c", "repos/a`b/c", "repos/a\tb/c", "repos/a b/c?q=x y"] {
        run(&https, &["api", path]).code(2).stderr(contains(&refused));
    }
    // A host written by hand in the alphabet it is read in, with a client certificate.
    let pem = |name: &str| tls_fixture(name).display().to_string();
    let theirs = tmp();
    let file = format!(
        "[[hosts]]\nname = \"b\u{fc}cher.example\"\nurl = \"http://b\u{fc}cher.example\"\n\
         client_cert = {:?}\nclient_key = {:?}\n\
         [[hosts.logins]]\nuser = \"ada\"\ntoken = \"tok\"\n",
        pem("client.pem"),
        pem("client.key"),
    );
    std::fs::write(theirs.path().join("hosts.toml"), file).unwrap();
    let mut idn = cmd(theirs.path());
    idn.args(user).env("HTTP_PROXY", &https).env_remove("NO_PROXY").env_remove("no_proxy");
    idn.assert().code(2).stderr(contains("client_cert set, which would also apply"));
    let ca = concat!(env!("CARGO_MANIFEST_DIR"), "/../forgejo-core/tests/fixtures/tls/ca.pem");
    cmd(dir.path()).args(["config", "set", "ca_file", ca, "--host", host]).assert().success();
    run(&https, &user).code(2).stderr(contains("has ca_file and insecure set"));
    assert!(met() == 0 && server.take().is_empty());

    // An http:// proxy has no TLS to share, and a host kept from the proxy does not meet it.
    run(&plain.base, &user).success();
    assert_eq!(plain.take().len(), 1);
    let mut direct = cmd(dir.path());
    direct.args(user).env("HTTP_PROXY", &https).env("NO_PROXY", "127.0.0.1").assert().success();
    assert_eq!(server.take().len(), 1);

    // The flag is for the command, the proxy included, and says so.
    cmd(dir.path()).args(["config", "unset", "ca_file", "--host", host]).assert().success();
    run(&https, &["--insecure-skip-tls-verify", "api", "user"])
        .code(6)
        .stderr(contains("a proxy with an https:// address"));
    assert!(met() > 0);
}

/// Bug this prevents: a setting a hand edit got wrong, which every command warned about, reported
/// as "not set" by the `config unset` that was to remove it, and left in the file.
#[test]
fn a_setting_too_broken_to_use_can_be_unset() {
    let dir = tmp();
    let file = "[[hosts]]\nname = \"h.example\"\nurl = \"https://h.example\"\n\
                client_key = \"/k.pem\"\nca_file = \"rel.pem\"\nssh_host = \"a b\"\n";
    let unset = |key: &str| {
        let out =
            cmd(dir.path()).args(["config", "unset", key, "--host", "h.example"]).output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    for key in ["ca_file", "ssh_host", "client_key", "client_cert"] {
        std::fs::write(dir.path().join("hosts.toml"), file).unwrap();
        let said = unset(key);
        // `client_cert` takes its key with it, unusable or not.
        let gone = if key == "client_cert" { "client_key" } else { key };
        assert!(said.contains("fjo config unset ca_file --host h.example"), "the way out: {said}");
        assert!(!hosts_toml(dir.path()).contains(gone), "{key}");
        let left = unset(key);
        assert!(
            !left.contains(&format!("the {gone} setting")),
            "nothing left to warn about: {left}"
        );
        // Fixing one is no reason to delete the others.
        let others = ["ca_file", "ssh_host", "client_key"].into_iter().filter(|k| *k != gone);
        others.for_each(|k| assert!(hosts_toml(dir.path()).contains(k), "{key}: {k}"));
    }
}

/// Bug this prevents: a hand-edited `http_timeout = 30` or `git_protocol = "gopher"` listed as in
/// effect while every command silently used the default.
#[test]
fn a_preference_fjo_cannot_use_is_said_once_and_not_listed_as_in_effect() {
    let dir = tmp();
    let write = || {
        std::fs::write(
            dir.path().join("config.toml"),
            "http_timeout = 30\ngit_protocol = \"https\"\n[hosts.\"h.example\"]\n\
             git_protocol = \"gopher\"\n[hosts.\"not a host\"]\ncolor = \"blue\"\n",
        )
        .unwrap();
    };
    write();
    let run = |args: &[&str]| {
        let out = cmd(dir.path()).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        (String::from_utf8_lossy(&out.stdout).into_owned(), said)
    };
    let (shown, said) = run(&["config", "get", "http_timeout", "--show-source"]);
    assert_eq!(shown, "0\tdefault\n");
    assert_eq!(said.matches("http_timeout setting in").count(), 1, "once: {said}");
    assert!(said.contains("fjo config unset http_timeout"), "{said}");
    assert!(said.contains("delete it from,"), "no command reaches `not a host`: {said}");
    // The stored value is still what bare `get` prints.
    assert_eq!(run(&["config", "get", "http_timeout"]).0, "30\n");

    let (shown, said) =
        run(&["config", "get", "git_protocol", "--show-source", "--host", "h.example"]);
    assert_eq!(shown, "https\tdefault\n", "the top level does not stand in for it either");
    assert!(said.contains("fjo config unset git_protocol --host h.example"), "{said}");

    run(&["config", "unset", "http_timeout"]);
    run(&["config", "unset", "git_protocol", "--host", "h.example"]);
    let (_, said) = run(&["config", "list"]);
    assert_eq!(said.matches("is not applied").count(), 1, "only `not a host`'s is left: {said}");

    // A command that talks to an instance says it too, once.
    write();
    let server = Server::start(|_| Answer::user("ada"));
    let out = cmd(dir.path())
        .env("FORGEJO_TOKEN", "t")
        .args(["api", "user", "--host", &server.base])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_eq!(said.matches("the http_timeout setting").count(), 1, "{said}");
}

/// Bug this prevents: settings lost, with success said of each, when a script runs several `fjo
/// config set` or `alias set` at once: each wrote back the file as it had read it.
#[test]
fn settings_saved_at_once_are_all_there() {
    let dir = tmp();
    let start = |args: &[&str]| cmd_std(dir.path()).args(args).spawn().expect("fjo starts");
    let hosts: String = (0..12)
        .map(|n| format!("[[hosts]]\nname = \"h{n}.test\"\nurl = \"https://h{n}.test\"\n"))
        .collect();
    std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
    let mut running = Vec::new();
    for n in 0..12 {
        let (host, name) = (format!("h{n}.test"), format!("a{n}"));
        let alias = format!("ssh{n}");
        running.push(start(&["config", "set", "ssh_host", &alias, "--host", &host]));
        running.push(start(&["config", "set", "pager", "cat", "--host", &host]));
        running.push(start(&["alias", "set", &name, "pr list"]));
    }
    for mut fjo in running {
        assert!(fjo.wait().unwrap().success());
    }
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    let (config, hosts) = (read("config.toml"), read("hosts.toml"));
    for n in 0..12 {
        assert!(hosts.contains(&format!("ssh_host = \"ssh{n}\"")), "{hosts}");
        assert!(config.contains(&format!("[hosts.\"h{n}.test\"]")), "{config}");
        assert!(config.contains(&format!("a{n} = \"pr list\"")), "{config}");
    }
}

/// Bug this prevents: a flag that means nothing alone ignored, or `--scope`, the spelling `user
/// token create` has, refused or dropping what `--scopes` named.
#[test]
fn create_token_wants_a_password_and_takes_either_spelling_of_scopes() {
    let server = token_maker(None);
    let dir = tmp();
    let login = |args: &[&str]| {
        cmd(dir.path())
            .args(["auth", "login", "--host", &server.base])
            .args(args)
            .write_stdin("hunter2\n")
            .assert()
    };
    login(&["--create-token"]).code(2).stderr(contains("--with-password"));
    login(&["--with-password", "--create-token"]).code(2).stderr(contains("--login"));
    let by_password = ["--with-password", "--create-token", "--login", "ada"];
    login(&[&by_password[..], &["--token-name", " "]].concat()).code(2);
    assert!(server.take().is_empty());

    login(&[&by_password[..], &["--scope", "read:user", "--scopes", "read:issue,all"]].concat())
        .success();
    let asked = server.take();
    let body = &asked.iter().find(|a| a.method == "POST").unwrap().body;
    assert!(body.contains(r#"["read:user","read:issue","all"]"#), "{body}");
    login(&by_password).success().stderr(contains("no --scopes given; the token gets write:"));
}

/// Bug this prevents: a good token called rejected because Forgejo takes only a password for
/// the route, which sends its owner to make another.
#[test]
fn a_route_that_takes_a_password_leaves_the_token_its_good_name() {
    let server = token_maker(None);
    let dir = tmp();
    cmd(dir.path())
        .args(["auth", "login", "--host", &server.base, "--with-token"])
        .write_stdin("tok\n")
        .assert()
        .success();
    cmd(dir.path())
        .args(["api", "-X", "POST", "users/ada/tokens", "-f", "name=x"])
        .assert()
        .code(4)
        .stderr(contains("takes a password for this"))
        .stderr(contains("rejected").not());
}

// ------------------------------------------------------------------------ one hostname, two hosts

/// Git in `dir`, on a configuration of its own.
fn git(dir: &Path, args: &[&str]) {
    let mut c = fjo_testenv::git();
    c.current_dir(dir).env("HOME", dir).env("GIT_CONFIG_NOSYSTEM", "1").args(args);
    let out = c.env_remove("XDG_CONFIG_HOME").output().expect("git runs");
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Bug this prevents: in a checkout whose SSH remote is on a hostname that two saved instances
/// have, a repository named without its host looked up on the active one: `repo delete o/r` deleted
/// another project's, and `admin adopt delete o/r` its files. A search that names none is asked of
/// the active one, as anything else that is about no repository.
#[test]
fn a_checkout_on_one_of_two_hosts_never_falls_back_to_the_active_one() {
    let repo = |asked: &Asked| match asked.path.as_str() {
        "/api/v1/user" => Answer::user("ada"),
        _ => Answer::ok(r#"{"id":7,"name":"r","full_name":"o/r","owner":{"login":"o"}}"#),
    };
    let (active, other) = (Server::start(repo), Server::start(repo));
    let dir = tmp();
    let host = |server: &Server| server.base.split_once("://").unwrap().1.to_owned();
    let login = |name: &str| format!("[[hosts.logins]]\nuser = \"ada\"\ntoken = \"{name}\"\n");
    let hosts = format!(
        "[[hosts]]\nname = \"{}\"\nurl = \"{}\"\n{}[[hosts]]\nname = \"{}\"\nurl = \"{}\"\n{}",
        host(&active),
        active.base,
        login("tok-a"),
        host(&other),
        other.base,
        login("tok-b"),
    );
    let file = dir.path().join("hosts.toml");
    let picked = format!("active = \"{}\"\n{hosts}", host(&active));
    std::fs::write(&file, &picked).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "--quiet"]);
    git(&work, &["remote", "add", "origin", "git@127.0.0.1:o/r.git"]);
    let run = |args: &[&str]| cmd(dir.path()).current_dir(&work).args(args).assert();
    let settle = format!("fjo config set ssh_host 127.0.0.1 --host {}", host(&other));
    let about_a_repository: [&[&str]; 34] = [
        &["notification", "read", "-R", "o/r"],
        &["notification", "list", "-R", "o/r"],
        &["admin", "adopt", "adopt", "o/r", "--yes"],
        &["admin", "adopt", "delete", "o/r", "--yes"],
        &["search", "issues", "bug", "-R", "o/r"],
        &["search", "prs", "bug", "-R", "o/r"],
        &["package", "link", "tool", "r", "--owner", "o"],
        &["repo", "create", "new", "--from-template", "o/r", "--private"],
        &["web", "POST", "o/r/issues/1/watch"],
        &["api", "-X", "PUT", "user/starred/o/r"],
        &["api", "-X", "DELETE", "admin/unadopted/o/r"],
        &["api", "-X", "PUT", "teams/3/repos/o/r"],
        &["raw", "user", "current-put-star", "o", "r"],
        &["raw", "user", "current-put-star", "o", "r", "--dry-run"],
        &["raw", "admin", "delete-unadopted-repository", "o", "r"],
        &["raw", "org", "add-team-repository", "3", "o", "r"],
        &["raw", "package", "link-package", "o", "generic", "tool", "r"],
        &["repo", "delete", "o/r", "--yes"],
        &["repo", "view", "o/r"],
        &["repo", "view"],
        &["repo", "create", "new", "--public"],
        &["repo", "create", "--source", ".", "--public"],
        &["repo", "clone", "o/r"],
        &["repo", "set-default", "o/r"],
        &["issue", "list"],
        &["issue", "list", "-R", "o/r"],
        &["issue", "attachment", "download", "4"],
        &["issue", "edit", "4", "-p", "Roadmap"],
        &["milestone", "view", "m", "-R", "o/r"],
        &["api", "-X", "DELETE", "repos/o/r"],
        &["api", "repos/{owner}/{repo}"],
        &["raw", "repo", "delete", "o", "r"],
        &["raw", "repo", "delete", "o", "r", "--dry-run"],
        &["raw", "repo", "get"],
    ];
    let refused = |args: &[&str]| {
        let said = format!("127.0.0.1, which is {} and {}", host(&active), host(&other));
        run(args).code(1).stderr(contains(said)).stderr(contains(&settle));
        assert!(active.take().is_empty() && other.take().is_empty(), "{args:?}");
    };
    about_a_repository.iter().for_each(|args| refused(args));
    // What is about no repository goes where it always did.
    for args in [
        &["api", "user"][..],
        &["api", "repos/search"],
        &["api", "repos/issues/search?q=bug"],
        &["raw", "repo", "search"],
        &["notification", "list"],
        &["admin", "adopt", "list"],
    ] {
        run(args);
        let asked = (active.take().len(), other.take().len());
        assert!(asked.0 > 0 && asked.1 == 0, "{args:?}: {asked:?}");
    }
    // The host named, on its own or with the repository.
    run(&["repo", "view", "o/r", "--host", &host(&other)]).success();
    run(&["issue", "view", "7", "-R", &format!("{}/o/r", host(&other))]);
    let mut env = cmd(dir.path());
    env.current_dir(&work).env("FJO_HOST", host(&other)).args(["repo", "view"]).assert().success();
    assert!(active.take().is_empty() && other.take().len() >= 3);

    // With no active host, the tie is the answer and not "no host configured".
    std::fs::write(&file, &hosts).unwrap();
    refused(&["repo", "view", "o/r"]);
    refused(&["issue", "list"]);

    // The command it names settles it.
    std::fs::write(&file, &picked).unwrap();
    run(&["config", "set", "ssh_host", "127.0.0.1", "--host", &host(&other)]).success();
    run(&["repo", "view", "o/r"]).success();
    run(&["repo", "view"]).success();
    assert!(active.take().is_empty() && !other.take().is_empty());
}

/// Bug this prevents: a clone fjo itself made over SSH, of which it then could not say whose it is.
#[test]
fn an_ssh_clone_fjo_will_not_recognise_comes_with_the_command_that_names_its_host() {
    let server = Server::start(|asked| match asked.path.as_str() {
        "/api/v1/user" => Answer::user("ada"),
        _ => Answer::ok(
            r#"{"id":7,"name":"r","full_name":"o/r","owner":{"login":"o"},
                "clone_url":"http://127.0.0.1:1/o/r.git",
                "ssh_url":"ssh://git@127.0.0.1:2222/o/r.git"}"#,
        ),
    });
    let dir = tmp();
    let (_, host) = server.base.split_once("://").unwrap();
    git(dir.path(), &["init", "--quiet", "--bare", "there.git"]);
    let there = format!("url.{}.insteadOf", dir.path().join("there.git").display());
    let reachable = |yes: bool| match yes {
        true => {
            git(dir.path(), &["config", "--global", &there, "ssh://git@127.0.0.1:2222/o/r.git"])
        }
        false => git(dir.path(), &["config", "--global", "--unset", &there]),
    };
    reachable(true);
    let save = |also: &str| {
        let file = format!(
            "active = \"{host}\"\n[[hosts]]\nname = \"{host}\"\nurl = \"{}\"\n\
             [[hosts.logins]]\nuser = \"ada\"\ntoken = \"tok\"\n{also}",
            server.base
        );
        std::fs::write(dir.path().join("hosts.toml"), file).unwrap();
    };
    let clone = |to: &str| {
        let mut c = cmd(dir.path());
        c.args(["repo", "clone", "o/r", to, "--ssh"]).assert().success()
    };
    let name_it = format!("fjo config set ssh_host 127.0.0.1:2222 --host {host}");
    save("");
    clone("one").stderr(contains("ssh_host").not());
    save("[[hosts]]\nname = \"127.0.0.1:1\"\nurl = \"http://127.0.0.1:1\"\n");
    clone("two").stderr(contains(&name_it));
    let two = dir.path().join("two");
    let view = || {
        let mut c = cmd(dir.path());
        c.current_dir(&two).args(["repo", "view"]).assert()
    };
    // The rule stands for an SSH server, and git would answer with where it leads.
    reachable(false);
    view().code(1).stderr(contains(&name_it));
    let words: Vec<&str> = name_it.split(' ').skip(1).collect();
    cmd(dir.path()).args(words).assert().success();
    view().success();
    reachable(true);
    clone("three").stderr(contains("ssh_host").not());
}
