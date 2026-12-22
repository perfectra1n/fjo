//! The setup surface, driven against a real server: `auth`, `config`, `alias`, `browse`,
//! `completion`, `upgrade`, `status`, `search` and `run runners`.
//!
//! # Why these need a live instance at all
//!
//! Most of this group is the part of `fjo` that touches the *local machine* — a `hosts.toml`, a
//! `config.toml`, a `~/.gitconfig` — and `crates/fjo/tests/setup.rs` already drives all of it
//! hermetically against hosts nothing listens on. What that plane structurally cannot reach is
//! the moment the two halves meet:
//!
//! * `auth login` is the only command whose whole contract is *"ask the server who this token
//!   belongs to, and file it under that name"*. Against a fake there is nobody to ask, so the
//!   discovery is stubbed and the one bug it exists to prevent — a token recorded against the
//!   account the user typed — is unreachable.
//! * `auth setup-git` writes a credential helper, and the only proof it works is `git` itself
//!   cloning a private repository with no token in the URL. That is three processes (fjo, git,
//!   Forgejo) agreeing about one file.
//! * An alias is only interesting if invoking it runs a real command; `config`'s `browser` key is
//!   only interesting if a real command reads it.
//! * `status`, `search prs` and `run runners` are plain API commands with no hermetic coverage of
//!   the shapes the server actually returns.
//!
//! # Every test owns its configuration directory
//!
//! The harness points every child at one shared scratch `XDG_CONFIG_HOME`, which is right for
//! the rest of the suite — nothing there writes configuration. Everything here does, and these
//! tests run on parallel threads, so each one sets `FJO_CONFIG_DIR` to a directory of its own
//! (see [`Config`]). `FJO_CREDENTIAL_STORE=file` goes with it, for the reason
//! `crates/fjo/tests/setup.rs` gives: without it a test would probe the developer's login
//! keyring, which is both slow and rude.
//!
//! # Tokens
//!
//! No assertion in this file may put a token in a failure message. `auth status` not printing
//! one is pinned hermetically; what is pinned here is that the *live* round trip does not leak
//! one either, and a test that dumps the token while proving the command did not would be
//! absurd. Hence [`no_token_anywhere`] and the length-only comparisons below.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fjo_itest::{Run, TestRepo, cover, instance_or_skip};

// ---------------------------------------------------------------------------------- fixtures

/// A configuration directory of this test's own, removed when the test ends.
///
/// `FJO_CONFIG_DIR` rather than `XDG_CONFIG_HOME`: it is first in
/// `forgejo_core::config`'s resolution order, so it survives a test that also has to set
/// `XDG_CONFIG_HOME` for `git`'s benefit.
struct Config {
    dir: PathBuf,
    /// The same path as a `String`, because `fjo_env` takes `&[(&str, &str)]` and a
    /// `to_string_lossy()` temporary would not outlive the call.
    path: String,
}

impl Config {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("fjo-itest-local-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch configuration directory");
        let path = dir.to_string_lossy().into_owned();
        Self { dir, path }
    }

    /// The environment every `fjo` invocation in this test gets, on top of the harness's.
    fn env(&self) -> Vec<(&str, &str)> {
        vec![
            ("FJO_CONFIG_DIR", &self.path),
            ("FJO_CREDENTIAL_STORE", "file"),
            ("FJO_PROMPT_DISABLED", "1"),
        ]
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A scratch directory, for the tests that need a `HOME` or a working directory outside a git
/// repository.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("fjo-itest-localdir-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("a scratch directory");
        Self(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Neither stream carried the secret — asserted without ever putting the secret in the message.
#[track_caller]
fn no_token_anywhere(run: &Run, token: &str, what: &str) {
    assert!(
        !run.stdout.contains(token),
        "{what} wrote the token to stdout ({} byte(s) of output)",
        run.stdout.len()
    );
    assert!(
        !run.stderr.contains(token),
        "{what} wrote the token to stderr ({} byte(s) of output)",
        run.stderr.len()
    );
}

/// `host:port`, which is how `fjo` keys a host once the scheme has done its job.
fn authority(base_url: &str) -> &str {
    base_url.trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/')
}

/// Log in to this instance with the admin token, into `cfg`.
///
/// Every `auth` test needs a stored credential before it can test anything else, and doing it
/// through the real command rather than by writing `hosts.toml` is the point: the file's shape
/// is `fjo`'s business, and a fixture that hand-rolled it would stop noticing when that changed.
fn login(inst: &fjo_itest::Instance, cfg: &Config, token: &str) -> Run {
    let run = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["auth", "login", "--host", &inst.base_url, "--token", token],
    );
    run.assert_ok("fjo auth login");
    run
}

/// Run `git` with an environment this test chose, reporting both streams on failure.
///
/// The harness's own `fjo_itest::git` pins `HOME` at the system temporary directory. That is
/// exactly the variable under test here — `auth setup-git` writes into `$HOME/.gitconfig` — so
/// these tests have to choose it themselves. `GIT_TERMINAL_PROMPT=0` is what turns a missing
/// credential into a prompt failure rather than a hang.
fn git_try(cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> (bool, String) {
    let mut cmd = fjo_testenv::git();
    cmd.current_dir(cwd).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_CONFIG_NOSYSTEM", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap_or_else(|e| panic!("could not run git {args:?}: {e}"));
    let text =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

/// A branch with one file on it, made entirely over the API.
///
/// No git involved: these tests want a pull request as a *fixture*, and a clone plus a push is
/// three seconds and a temporary directory for something two API calls can do.
fn seed_branch(repo: &TestRepo<'_>, branch: &str, file: &str) {
    let (code, body) =
        repo.api("POST", "branches", Some(&format!(r#"{{"new_branch_name":"{branch}"}}"#)));
    assert!((200..300).contains(&code), "could not create {branch}: HTTP {code}: {body}");
    let content = forgejo_core::http::base64::encode(format!("contents of {file}\n"));
    let (code, body) = repo.api(
        "POST",
        &format!("contents/{file}"),
        Some(&format!(r#"{{"content":"{content}","message":"add {file}","branch":"{branch}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not add {file}: HTTP {code}: {body}");
}

/// Poll `check` until it holds, or give up after roughly thirty seconds.
///
/// Forgejo writes issue index entries from a queue, so `/repos/issues/search` does not answer
/// with a brand-new issue the instant it is created. A fixed sleep here is either flaky or slow;
/// polling is neither, and it fails with the caller's own message rather than with a timeout.
fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let held = fjo_itest::eventually(std::time::Duration::from_secs(30), || check().then_some(()));
    assert!(
        held.is_some(),
        "{what} never became true within 30s, so the assertions after it would prove nothing"
    );
}

// -------------------------------------------------------------------------------------- auth

/// The property `auth login` exists for, and the one no mock can check: the token is filed under
/// the account the **server** names, not the one the user typed.
///
/// `--login not-the-token-owner` is deliberately wrong. Against a fake there is nobody to
/// contradict it, so a build that stored the requested name would pass every hermetic test and
/// then record a real token against an account that does not own it — after which every later
/// error message names the wrong identity and `auth token --login` hands out the wrong secret.
///
/// The round trip is the whole test: `login` writes a file, and `auth status` reads that file
/// back and proves the credential in it still authenticates against the same server.
#[test]
fn a_login_files_the_token_under_the_account_the_server_names() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login", "auth status"], hits: ["userGetCurrent"]);

    let cfg = Config::new("login");
    let run = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        [
            "auth",
            "login",
            "--host",
            &inst.base_url,
            "--login",
            "not-the-token-owner",
            "--token",
            &inst.token,
            "--scopes",
            "read:user,write:repository",
        ],
    );
    run.assert_ok("fjo auth login");
    no_token_anywhere(&run, &inst.token, "fjo auth login");
    run.assert_says(&format!("as {}", inst.user));
    // Not fatal, but it must not be silent either: a user who asked for one account and got
    // another needs to be told which one they have.
    run.assert_says("was ignored");

    // The file, checked without quoting it — it holds the token.
    let hosts = cfg.read("hosts.toml");
    assert!(
        hosts.contains(&format!("user = \"{}\"", inst.user)),
        "hosts.toml does not record the login the server named ({} byte(s) written)",
        hosts.len()
    );
    assert!(
        !hosts.contains("not-the-token-owner"),
        "the name typed on the command line was filed instead of the one GET /user returned"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(cfg.dir.join("hosts.toml"))
            .expect("hosts.toml exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "a file holding a token must not be readable by other accounts");
    }

    // The other half of the round trip: read that file back, and ask the server.
    let status = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["auth", "status", "--json", "host,url,login,authenticated,is_admin,scopes"],
    );
    status.assert_ok("fjo auth status after a login");
    no_token_anywhere(&status, &inst.token, "fjo auth status");
    let rows = status.json();
    let rows = rows.as_array().expect("an array of hosts");
    assert_eq!(rows.len(), 1, "exactly the host just logged in to: {}", status.stdout);
    let row = &rows[0];
    assert_eq!(row["login"].as_str(), Some(inst.user.as_str()), "{row}");
    assert_eq!(
        row["authenticated"],
        serde_json::json!(true),
        "the stored credential did not authenticate against the server it was verified with: \
         {row}"
    );
    assert_eq!(
        row["is_admin"],
        serde_json::json!(true),
        "the bootstrap account is a site administrator, and status reports what GET /user says: \
         {row}"
    );
    assert_eq!(row["host"].as_str(), Some(authority(&inst.base_url)), "{row}");
    assert_eq!(
        row["scopes"],
        serde_json::json!(["read:user", "write:repository"]),
        "--scopes is recorded so a later 403 can say what the token has: {row}"
    );

    // The human rendering says where the token is, and never what it is.
    let human = inst.fjo_env(Path::new("."), &cfg.env(), ["auth", "status"]);
    human.assert_ok("fjo auth status (human)");
    no_token_anywhere(&human, &inst.token, "fjo auth status (human)");
    human.assert_says("Token: hidden");
    human.assert_says("hosts.toml");
}

/// `auth token` is the single deliberate exit for a secret, so what it prints has to be usable as
/// one: exactly the bytes, no banner, no trailing newline — and it has to be a credential the
/// server still accepts.
///
/// The last part is what a hermetic test cannot do. `crates/fjo/tests/setup.rs` proves the bytes
/// match a token it planted; only a live instance can prove the bytes that came back out of
/// `hosts.toml` authenticate as the account `auth status` claims they belong to.
#[test]
fn the_token_auth_token_prints_is_the_one_the_server_still_accepts() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login", "auth token"], hits: ["userGetCurrent"]);

    let cfg = Config::new("token");
    login(inst, &cfg, &inst.token);

    let run = inst.fjo_env(Path::new("."), &cfg.env(), ["auth", "token"]);
    run.assert_ok("fjo auth token");
    assert!(
        run.stdout == inst.token,
        "auth token printed {} byte(s); the token stored for this host is {} byte(s)",
        run.stdout.len(),
        inst.token.len()
    );
    // A stray newline in an `Authorization` header is a 401 nobody can explain, so the piped
    // form must be the token and nothing else.
    assert!(!run.stdout.ends_with('\n'), "piped output must not carry a trailing newline");
    assert!(
        !run.stderr.contains("scrollback"),
        "the scrollback warning is for terminals; in a pipe it is noise in every script"
    );

    // Out of band, through curl rather than through our own HTTP stack: the printed value is a
    // working credential for the account `auth status` files it under.
    let (code, body) = inst.api_as(run.stdout.trim(), "GET", "user", None);
    assert_eq!(code, 200, "what auth token printed was not accepted by the server: {body}");
    let me: serde_json::Value = serde_json::from_str(&body).expect("a user");
    assert_eq!(me["login"].as_str(), Some(inst.user.as_str()), "{body}");
}

/// `auth switch` has to change which credential every later command picks up, not merely which
/// name a report prints.
///
/// Two real accounts on one host is the only arrangement where that is observable, and minting
/// the second one needs a server. The proof is `auth token`: before the switch it hands back one
/// account's secret and after it the other's, which is the same lookup `fjo pr list` would do.
#[test]
fn auth_switch_changes_which_credential_every_later_command_picks_up() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["auth login", "auth switch", "auth token", "auth status"],
        hits: ["userGetCurrent"],
    );

    let Ok(second) = inst.scoped_user("switcher", &["read:user"]) else {
        panic!("could not mint a second account to switch between");
    };
    let cfg = Config::new("switch");

    login(inst, &cfg, &inst.token);
    // The second login wins the active slot, because `auth login` sets it.
    let run = login(inst, &cfg, &second.token);
    run.assert_says(&format!("as {}", second.name));

    let token_now = |what: &str| -> String {
        let run = inst.fjo_env(Path::new("."), &cfg.env(), ["auth", "token"]);
        run.assert_ok(what);
        run.stdout.trim().to_owned()
    };
    assert!(
        token_now("fjo auth token before the switch") == second.token,
        "the most recent login should be the active one, but auth token handed back a \
         different {} byte(s)-long value",
        token_now("fjo auth token before the switch").len()
    );

    let switch = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["auth", "switch", "--host", authority(&inst.base_url), "--login", &inst.user],
    );
    switch.assert_ok("fjo auth switch");
    no_token_anywhere(&switch, &inst.token, "fjo auth switch");
    switch.assert_says(&format!("Active account is now {}", inst.user));

    assert!(
        token_now("fjo auth token after the switch") == inst.token,
        "auth switch reported success but the credential every later command would use did not \
         change, so the switch was cosmetic"
    );

    // Both logins are still recorded, and exactly one of them is active.
    let status = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["auth", "status", "--json", "login,active,active_host,authenticated"],
    );
    status.assert_ok("fjo auth status with two logins");
    no_token_anywhere(&status, &inst.token, "fjo auth status with two logins");
    let rows = status.json();
    let rows = rows.as_array().expect("an array of logins").clone();
    let names: BTreeSet<String> =
        rows.iter().filter_map(|r| r["login"].as_str().map(str::to_owned)).collect();
    assert!(names.contains(&inst.user), "{}", status.stdout);
    assert!(names.contains(&second.name), "{}", status.stdout);
    let active: Vec<&str> = rows
        .iter()
        .filter(|r| r["active"] == serde_json::json!(true))
        .filter_map(|r| r["login"].as_str())
        .collect();
    assert_eq!(active, [inst.user.as_str()], "exactly one login is active: {}", status.stdout);
    assert!(
        rows.iter().all(|r| r["authenticated"] == serde_json::json!(true)),
        "both tokens were verified at login and must still work: {}",
        status.stdout
    );
}

/// Logout has to remove the secret from disk, and it has to say when something else will keep
/// authenticating anyway.
///
/// The environment warning is the live half: the harness exports `FJO_TOKEN` into every child,
/// which is exactly the situation the message exists for — a user who "logged out" and then
/// finds every command still works. No process can unset a variable in its parent's shell, so
/// saying so is the only correct behaviour, and silence here is the bug.
#[test]
fn logout_removes_the_token_from_disk_and_says_the_environment_still_has_one() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login", "auth logout", "auth status"], hits: ["userGetCurrent"]);

    let cfg = Config::new("logout");
    login(inst, &cfg, &inst.token);
    assert!(
        cfg.read("hosts.toml").contains(&inst.token),
        "the file store is supposed to hold the token, so this test would prove nothing"
    );

    let out = inst.fjo_env(Path::new("."), &cfg.env(), ["auth", "logout", "--yes"]);
    out.assert_ok("fjo auth logout --yes");
    no_token_anywhere(&out, &inst.token, "fjo auth logout");
    out.assert_says(&format!("Logged {} out of", inst.user));
    out.assert_says("had no other logins and was removed");
    out.assert_says("still exported in your environment");

    let after = cfg.read("hosts.toml");
    assert!(
        !after.contains(&inst.token),
        "the token survived logout in a {} byte(s) file",
        after.len()
    );

    // And the host is gone, so without the environment nothing can still report an account there.
    let mut env = cfg.env();
    env.push(("FJO_TOKEN", ""));
    let status = inst.fjo_env(Path::new("."), &env, ["auth", "status"]);
    assert!(
        !status.ok(),
        "auth status should not report a logged-in account after logout:\n{}",
        status.stdout
    );
    no_token_anywhere(&status, &inst.token, "fjo auth status after logout");

    // With the token still exported every command goes on working, and status says why.
    let status = inst.fjo_env(Path::new("."), &cfg.env(), ["auth", "status"]);
    status.assert_ok("fjo auth status with a token in the environment");
    assert!(status.stdout.contains("Token kept in: $FJO_TOKEN"), "{}", status.stdout);
    no_token_anywhere(&status, &inst.token, "fjo auth status with a token in the environment");
}

/// Run `fjo` with `stdin` piped in and this test's configuration, the way [`Instance::fjo_env`]
/// runs it otherwise. For the commands that read a password from a pipe.
fn fjo_stdin(inst: &fjo_itest::Instance, env: &[(&str, &str)], stdin: &str, args: &[&str]) -> Run {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut cmd = fjo_testenv::command(fjo_itest::fjo_bin());
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in inst.child_env() {
        cmd.env(k, v);
    }
    for k in fjo_itest::Instance::HOSTILE_ENV {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("the fjo binary should be executable");
    child
        .stdin
        .as_mut()
        .expect("stdin was piped")
        .write_all(stdin.as_bytes())
        .expect("writing to fjo's stdin");
    let out = child.wait_with_output().expect("fjo should finish");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// `--with-password --create-token` against the server that decides: a password becomes a stored
/// token with the scopes asked for plus `read:user`, made for the account's login when an email
/// address signed in, and a wrong password is said to be one.
#[test]
fn a_password_mints_a_working_scoped_token() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login", "auth status"], hits: ["userCreateToken", "userGetCurrent"]);

    let name = format!("minter{}", std::process::id());
    let password = "fjo-itest-minter-3";
    let (code, body) = inst.api(
        "POST",
        "admin/users",
        Some(&format!(
            r#"{{"username":"{name}","email":"{name}@example.invalid","password":"{password}","must_change_password":false}}"#
        )),
    );
    assert!((200..300).contains(&code) || code == 422, "could not create {name}: {code}: {body}");

    let cfg = Config::new("mint");
    let mut env = cfg.env();
    // Nothing but the minted token may authenticate what follows.
    env.push(("FJO_TOKEN", ""));
    let login = |user: &str, password: &str, extra: &[&str]| {
        let mut args = vec!["auth", "login", "--host", inst.base_url.as_str()];
        args.extend(["--with-password", "--create-token", "--login", user]);
        args.extend_from_slice(extra);
        fjo_stdin(inst, &env, &format!("{password}\n"), &args)
    };

    let wrong = login(&name, "not-the-password", &[]);
    wrong.assert_code(4, "fjo auth login --create-token with a wrong password");
    wrong.assert_says("did not accept the login and password");

    let first = login(&name, password, &["--scope", "read:repository", "--token-name", "ci"]);
    first.assert_ok("fjo auth login --with-password --create-token");
    first.assert_says("read:user is added");
    first.assert_says(&format!("as {name}"));
    // The token is stored, never printed.
    let made = inst.fjo_env(Path::new("."), &env, ["auth", "token"]);
    made.assert_ok("fjo auth token");
    no_token_anywhere(&first, made.stdout.trim(), "fjo auth login --create-token");

    let status = inst.fjo_env(Path::new("."), &env, ["auth", "status", "--json", "login,scopes"]);
    status.assert_ok("fjo auth status --json");
    let row = &status.json()[0];
    assert_eq!(row["login"].as_str(), Some(name.as_str()), "{row}");
    assert_eq!(row["scopes"], serde_json::json!(["read:repository", "read:user"]), "{row}");
    let write =
        inst.fjo_env(Path::new("."), &env, ["api", "-X", "POST", "/user/repos", "-f", "name=x"]);
    write.assert_code(4, "a write outside the token's scopes");
    // The route takes no token, whatever its scopes, and that is not the token's fault.
    login(&name, password, &[]).assert_ok("a token with the default scopes and name");
    let another = format!("/users/{name}/tokens");
    let refused =
        inst.fjo_env(Path::new("."), &env, ["api", "-X", "POST", &another, "-f", "name=y"]);
    refused.assert_code(4, "fjo api POST /users/{name}/tokens with a token");
    refused.assert_says("takes a password for this");

    let again = login(&name, password, &["--token-name", "ci"]);
    again.assert_code(2, "a name the account has used");
    again.assert_says("--token-name");

    let by_email = login(&format!("{name}@example.invalid"), password, &[]);
    by_email.assert_ok("fjo auth login --create-token --login <email>");
    by_email.assert_says(&format!("saved as {name}"));
    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}

/// The claim `--header` and `config set headers` make: the header reaches the server, on every
/// request, from the setting alone.
///
/// The oracle is the harness's reverse-proxy authentication (see
/// `fjo_itest::PROXY_AUTH_HEADER`): a request with no token that carries the header comes back
/// as the named user, and one without it is a 401. So the stored token is removed first —
/// by editing the token line out of `hosts.toml`, because `auth logout` would remove the host and
/// its settings with it — and `FJO_TOKEN` is emptied; whatever authenticates after that is the
/// header.
#[test]
fn a_configured_header_reaches_the_api_and_persists() {
    let inst = instance_or_skip!();
    let Some(header) = inst.proxy_auth_header() else {
        eprintln!("skipping: the instance was not started by this harness");
        return;
    };
    cover!(
        porcelain: ["auth login", "config get", "config set", "config unset"],
        hits: ["userGetCurrent"]
    );

    let cfg = Config::new("header");
    let spec = format!("{header}: {}", inst.user);
    let run = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["auth", "login", "--host", &inst.base_url, "--token", &inst.token, "--header", &spec],
    );
    run.assert_ok("fjo auth login --header");
    no_token_anywhere(&run, &inst.token, "fjo auth login --header");

    let shown = inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["config", "get", "headers", "--host", &inst.base_url],
    );
    shown.assert_ok("fjo config get headers");
    assert_eq!(shown.stdout.trim(), "x-fjo-itest-user: <set>", "the value must not print");

    // No credential left but the header.
    let hosts = cfg.read("hosts.toml");
    let stripped: String = hosts
        .lines()
        .filter(|l| !l.trim_start().starts_with("token"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(stripped.len(), hosts.len(), "the file store held no token line to remove");
    std::fs::write(cfg.dir.join("hosts.toml"), stripped).expect("rewrite hosts.toml");
    let mut env = cfg.env();
    env.push(("FJO_TOKEN", ""));

    let me = inst.fjo_env(Path::new("."), &env, ["api", "/user"]);
    me.assert_ok("fjo api /user with only the configured header");
    assert_eq!(me.json()["login"].as_str(), Some(inst.user.as_str()), "{}", me.stdout);

    // Removing it is `"Name:"`, and then nothing authenticates the request.
    let removed = format!("{header}:");
    inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["config", "set", "headers", &removed, "--host", &inst.base_url],
    )
    .assert_ok("fjo config set headers 'Name:'");
    let anon = inst.fjo_env(Path::new("."), &env, ["api", "/user"]);
    assert_eq!(anon.code, Some(4), "without the header the request is anonymous: {}", anon.stderr);

    // And `config set` adds it back, which is the same as the login flag.
    inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["config", "set", "headers", &spec, "--host", &inst.base_url],
    )
    .assert_ok("fjo config set headers");
    inst.fjo_env(Path::new("."), &env, ["api", "/user"])
        .assert_ok("fjo api /user, header re-added");
    inst.fjo_env(
        Path::new("."),
        &cfg.env(),
        ["config", "unset", "headers", "--host", &inst.base_url],
    )
    .assert_ok("fjo config unset headers");
    assert!(!cfg.read("hosts.toml").contains("x-fjo-itest-user"));
}

/// The end-to-end claim `auth setup-git` makes: after it, `git` clones a **private** repository
/// over HTTP with no token anywhere in the URL.
///
/// Nothing hermetic can reach this. It is three processes agreeing about one file — `fjo` writes
/// a credential helper into `$HOME/.gitconfig`, `git` runs `fjo auth git-credential` when
/// Forgejo answers 401, and the helper reads the token `auth login` verified. A unit test can
/// only check the string `fjo` would write.
///
/// The failing clone before `setup-git` is the control. Without it a clone that succeeded for
/// any other reason — a cached credential, an unexpectedly public repository — would look like
/// proof, and `--dry-run` writing nothing is checked in the same breath.
#[test]
fn git_clones_a_private_repository_with_the_credential_helper_setup_git_wrote() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["auth login", "auth setup-git", "auth git-credential"],
        hits: ["userGetCurrent"],
    );

    let repo = TestRepo::create_initialized(inst, "setupgit");
    let cfg = Config::new("setupgit");
    let home = Scratch::new("setupgit-home");
    let home_path = home.path().to_string_lossy().into_owned();

    // `XDG_CONFIG_HOME` as well as `HOME`: git reads `$XDG_CONFIG_HOME/git/config` in preference
    // to `$HOME/.gitconfig`, and pointing both at an empty directory is what makes
    // `git config --global` land somewhere this test can see. fjo is unaffected — `FJO_CONFIG_DIR`
    // is first in its own resolution order.
    let mut env = cfg.env();
    env.push(("HOME", &home_path));
    env.push(("XDG_CONFIG_HOME", &home_path));
    let git_env: Vec<(&str, &str)> = vec![
        ("HOME", &home_path),
        ("XDG_CONFIG_HOME", &home_path),
        ("FJO_CONFIG_DIR", &cfg.path),
        ("FJO_CREDENTIAL_STORE", "file"),
    ];

    let run = inst.fjo_env(
        Path::new("."),
        &env,
        ["auth", "login", "--host", &inst.base_url, "--token", &inst.token],
    );
    run.assert_ok("fjo auth login");

    let dry = inst.fjo_env(Path::new("."), &env, ["auth", "setup-git", "--dry-run"]);
    dry.assert_ok("fjo auth setup-git --dry-run");
    no_token_anywhere(&dry, &inst.token, "fjo auth setup-git --dry-run");
    dry.assert_says(&format!("credential.{}.helper", inst.base_url.trim_end_matches('/')));
    dry.assert_says("auth git-credential");
    assert!(
        !home.path().join(".gitconfig").exists(),
        "--dry-run wrote a git configuration; dry means dry"
    );

    // The control: with no helper configured, a private repository is unreachable.
    let url = format!("{}/{}.git", inst.base_url, repo.slug());
    let before = home.path().join("before");
    let (ok, text) =
        git_try(home.path(), &git_env, &["clone", "--quiet", &url, &before.to_string_lossy()]);
    assert!(
        !ok,
        "cloning a private repository succeeded before setup-git ran, so the clone below would \
         prove nothing about the credential helper:\n{text}"
    );

    let real = inst.fjo_env(Path::new("."), &env, ["auth", "setup-git"]);
    real.assert_ok("fjo auth setup-git");
    no_token_anywhere(&real, &inst.token, "fjo auth setup-git");
    real.assert_says("git will now authenticate");

    let gitconfig = std::fs::read_to_string(home.path().join(".gitconfig"))
        .expect("setup-git should have written a global git configuration");
    assert!(gitconfig.contains("auth git-credential"), "{gitconfig}");
    // The whole reason the helper exists rather than a token in a remote: git's configuration is
    // a file people paste and screenshot.
    assert!(
        !gitconfig.contains(&inst.token),
        "the token was written into git's configuration, which is what setup-git exists to avoid"
    );

    let dest = home.path().join("after");
    let (ok, text) =
        git_try(home.path(), &git_env, &["clone", "--quiet", &url, &dest.to_string_lossy()]);
    assert!(
        ok,
        "git could not clone {} with the helper setup-git configured. The helper is the only \
         credential in play — the URL carries none — so this is `fjo auth git-credential` \
         failing to answer:\n{text}",
        repo.slug()
    );
    assert!(
        dest.join("README.md").exists(),
        "the clone reported success but the repository's content is missing"
    );
    // The remote it recorded is the one we handed it: no token was smuggled into .git/config.
    let (_, remote) = git_try(&dest, &git_env, &["remote", "get-url", "origin"]);
    assert!(!remote.contains(&inst.token), "the clone put the token into .git/config");
    assert!(remote.trim() == url, "the remote should be exactly what was cloned: {remote}");
}

/// `setup-git --local --keep-helpers` writes only the checkout's `.git/config`, keeps a helper
/// that was there first (fjo's goes after it), and is then enough for git to fetch a private
/// repository. `--all` configures every host with a login, without touching the network.
#[test]
fn setup_git_local_keeps_other_helpers_and_still_clones() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth setup-git", "auth git-credential"]);

    let repo = TestRepo::create_initialized(inst, "setupgitlocal");
    let cfg = Config::new("setupgitlocal");
    let home = Scratch::new("setupgitlocal-home");
    let home_path = home.path().to_string_lossy().into_owned();
    let mut env = cfg.env();
    env.push(("HOME", &home_path));
    env.push(("XDG_CONFIG_HOME", &home_path));
    let git_env: Vec<(&str, &str)> = vec![
        ("HOME", &home_path),
        ("XDG_CONFIG_HOME", &home_path),
        ("FJO_CONFIG_DIR", &cfg.path),
        ("FJO_CREDENTIAL_STORE", "file"),
    ];
    inst.fjo_env(
        Path::new("."),
        &env,
        ["auth", "login", "--host", &inst.base_url, "--token", &inst.token],
    )
    .assert_ok("fjo auth login");

    // A checkout with a token-less remote and a helper of its own that answers nothing.
    let checkout = home.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let url = format!("{}/{}.git", inst.base_url, repo.slug());
    let section = format!("credential.{}.helper", inst.base_url.trim_end_matches('/'));
    for args in [
        vec!["init", "--quiet"],
        vec!["remote", "add", "origin", &url],
        vec!["config", "--local", &section, "!true"],
    ] {
        let (ok, text) = git_try(&checkout, &git_env, &args);
        assert!(ok, "git {args:?}: {text}");
    }
    let (ok, text) = git_try(&checkout, &git_env, &["fetch", "--quiet", "origin"]);
    assert!(!ok, "the fetch succeeded before setup-git, so the one below proves nothing:\n{text}");

    let checkout_arg = checkout.to_string_lossy().into_owned();
    inst.fjo_env(
        Path::new("."),
        &env,
        ["auth", "setup-git", "--local", "--keep-helpers", "--cwd", &checkout_arg],
    )
    .assert_ok("fjo auth setup-git --local --keep-helpers");

    let (_, helpers) = git_try(&checkout, &git_env, &["config", "--local", "--get-all", &section]);
    let helpers: Vec<&str> = helpers.lines().collect();
    assert_eq!(helpers.len(), 2, "{helpers:?}");
    assert_eq!(helpers[0], "!true", "the helper that was there stays first: {helpers:?}");
    assert!(helpers[1].ends_with("auth git-credential"), "fjo's comes last: {helpers:?}");
    assert!(!home.path().join(".gitconfig").exists(), "--local wrote the global configuration");

    let (ok, text) = git_try(&checkout, &git_env, &["fetch", "--quiet", "origin"]);
    assert!(ok, "git could not fetch with fjo's helper after the kept one:\n{text}");

    // `--all`: the live host and one that cannot be reached; both are configured, offline.
    let hosts = cfg.read("hosts.toml");
    let unreachable = "\n[[hosts]]\nname = \"localhost:1\"\nurl = \"http://localhost:1\"\n\
                       active_login = \"nobody\"\n\n[[hosts.logins]]\nuser = \"nobody\"\n";
    std::fs::write(cfg.dir.join("hosts.toml"), format!("{hosts}{unreachable}")).unwrap();
    let all = inst.fjo_env(Path::new("."), &env, ["auth", "setup-git", "--all"]);
    all.assert_ok("fjo auth setup-git --all");
    let gitconfig = std::fs::read_to_string(home.path().join(".gitconfig")).unwrap_or_default();
    assert!(gitconfig.contains("http://localhost:1"), "{gitconfig}");
    assert!(gitconfig.contains(inst.base_url.trim_end_matches('/')), "{gitconfig}");
}

// ------------------------------------------------------------------------------------ config

/// `config` is a file round trip, and its one observable consequence against a live instance is
/// that a stored value changes what a real command does.
///
/// `browser` is the key chosen for that, because it is the only one whose effect is reachable
/// without a terminal: `fjo browse` without `-n` consults it, and pointing it at a program that
/// does not exist proves *both* that the value was read from `config.toml` and that no browser
/// was opened — while still printing the URL, which is what makes the failure recoverable.
#[test]
fn a_stored_configuration_value_survives_the_file_and_reaches_a_live_command() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["config set", "config get", "config list", "config unset", "browse"],
    );

    let cfg = Config::new("config");
    let env = cfg.env();
    let host = authority(&inst.base_url);
    let value = |args: &[&str]| -> String {
        let run = inst.fjo_env(Path::new("."), &env, args);
        run.assert_ok(&format!("fjo {}", args.join(" ")));
        run.stdout.trim().to_owned()
    };

    inst.fjo_env(Path::new("."), &env, ["config", "set", "editor", "hx"])
        .assert_ok("fjo config set editor");
    inst.fjo_env(Path::new("."), &env, ["config", "set", "pager", "cat", "--host", host])
        .assert_ok("fjo config set pager --host");

    assert_eq!(value(&["config", "get", "editor"]), "hx");
    // `get` prints the *stored* value, so an unset key is empty rather than its default — which
    // is what lets a script tell "unset" from "set to the default".
    assert_eq!(value(&["config", "get", "pager"]), "", "a per-host key must not leak to the top");
    assert_eq!(value(&["config", "get", "pager", "--host", host]), "cat");

    let listed = value(&["config", "list"]);
    assert!(
        listed.lines().any(|l| l.starts_with("editor\thx")),
        "config list must show the value it stored:\n{listed}"
    );
    let listed_host = value(&["config", "list", "--host", host]);
    assert!(
        listed_host.lines().any(|l| l.starts_with("pager\tcat")),
        "config list --host must show the override:\n{listed_host}"
    );

    // config.toml is safe to paste into a bug report; tokens live in hosts.toml.
    assert!(!cfg.read("config.toml").contains("token"), "config.toml must never hold a secret");

    inst.fjo_env(Path::new("."), &env, ["config", "unset", "editor"])
        .assert_ok("fjo config unset editor");
    assert_eq!(value(&["config", "get", "editor"]), "", "unset should remove the stored value");
    assert!(
        value(&["config", "list"]).lines().any(|l| l.starts_with("editor\t")),
        "an unset key still has a row in `config list`, carrying its default"
    );

    // A mistyped key must say what the real ones are rather than just refusing.
    let bad = inst.fjo_env(Path::new("."), &env, ["config", "get", "credentials_store"]);
    bad.assert_code(2, "fjo config get with an unknown key");
    bad.assert_says("credential_store");

    // The live consequence: `browse` reads `browser` out of the file just written. With no
    // terminal there is no browser to start, so the address is the answer, on stdout.
    let repo = TestRepo::create(inst, "config-browser");
    let elsewhere = Scratch::new("config-browse");
    inst.fjo_env(Path::new("."), &env, ["config", "set", "browser", "fjo-itest-no-such-browser"])
        .assert_ok("fjo config set browser");

    let opened = inst.fjo_env(elsewhere.path(), &env, ["browse", "-R", &repo.slug()]);
    opened.assert_ok("fjo browse in a pipe prints the address instead of starting a browser");
    assert!(
        opened.stdout.contains(&format!("{}/{}", inst.base_url, repo.slug())),
        "the address is printed:\n{}",
        opened.stdout
    );
}

/// `config path` names the files the other `config` leaves really read and write, and
/// `config get --show-source` says which one a value came from.
#[test]
fn config_path_names_the_files_in_use() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["config path", "config get"]);

    let cfg = Config::new("config-path");
    let env = cfg.env();
    let run = inst.fjo_env(Path::new("."), &env, ["config", "path", "--json", "config,hosts"]);
    run.assert_ok("fjo config path --json");
    let doc = run.json();
    let config_file = cfg.dir.join("config.toml");
    assert_eq!(doc["config"].as_str(), config_file.to_str(), "{}", run.stdout);
    assert_eq!(doc["hosts"].as_str(), cfg.dir.join("hosts.toml").to_str(), "{}", run.stdout);
    assert!(!config_file.exists(), "config path must not create the file it names");

    inst.fjo_env(Path::new("."), &env, ["config", "set", "editor", "hx"])
        .assert_ok("fjo config set editor");
    assert!(config_file.exists(), "config set wrote somewhere other than config path said");
    let shown = inst.fjo_env(Path::new("."), &env, ["config", "get", "editor", "--show-source"]);
    shown.assert_ok("fjo config get editor --show-source");
    assert_eq!(shown.stdout, "hx\tconfig\n");
}

/// `git_protocol = "ssh"` gives every remote fjo writes the `ssh_url` the server advertises:
/// `repo clone`, `repo create --source` and `repo fork --remote`; `--https` takes it back. No
/// SSH connection is made: the clone is a dry run, and the other two only add a remote.
#[test]
fn git_protocol_ssh_makes_every_new_remote_an_ssh_one() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["config set", "repo clone", "repo create", "repo fork"],
        hits: ["repoGet"],
    );

    let repo = TestRepo::create_initialized(inst, "git-protocol");
    let (code, body) = repo.api("GET", "", None);
    assert_eq!(code, 200, "{body}");
    let found: serde_json::Value = serde_json::from_str(&body).expect("a repository");
    let ssh_url = found["ssh_url"].as_str().expect("an ssh_url").to_owned();
    let clone_url = found["clone_url"].as_str().expect("a clone_url").to_owned();
    assert!(!ssh_url.is_empty() && ssh_url != clone_url, "the instance advertises SSH: {body}");

    let cfg = Config::new("git-protocol");
    // The harness's FJO_HOST/FJO_TOKEN authenticate; only the configuration directory is ours.
    let env = [("FJO_CONFIG_DIR", cfg.path.as_str())];
    let here = Scratch::new("git-protocol");
    inst.fjo_env(here.path(), &env, ["config", "set", "git_protocol", "ssh"])
        .assert_ok("fjo config set git_protocol ssh");

    let ssh = inst.fjo_env(here.path(), &env, ["repo", "clone", &repo.slug(), "--dry-run"]);
    ssh.assert_ok("fjo repo clone --dry-run under git_protocol = ssh");
    ssh.assert_says(&ssh_url);
    let https =
        inst.fjo_env(here.path(), &env, ["repo", "clone", &repo.slug(), "--https", "--dry-run"]);
    https.assert_ok("fjo repo clone --https --dry-run");
    https.assert_says(&clone_url);
    assert!(!https.stdout.contains(&ssh_url), "--https still used SSH:\n{}", https.stdout);

    let url_of = |dir: &Path, remote: &str| {
        let (ok, text) = git_try(dir, &[], &["config", "--local", &format!("remote.{remote}.url")]);
        assert!(ok, "no remote {remote}: {text}");
        text.trim().to_owned()
    };
    let source = here.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    fjo_itest::git(&source, &["init", "--quiet"]);
    let name = inst.unique_repo_name("git-protocol-new");
    let new = format!("{}/{name}", inst.user);
    let source_arg = source.to_string_lossy().into_owned();
    inst.fjo_env(here.path(), &env, ["repo", "create", &new, "--private", "--source", &source_arg])
        .assert_ok("fjo repo create --source");
    assert_eq!(url_of(&source, "origin"), ssh_url.replace(&repo.slug(), &new));
    inst.api("DELETE", &format!("repos/{new}"), None);

    let checkout = here.path().join("checkout");
    repo.clone_to(&checkout);
    let fork = inst.unique_repo_name("git-protocol-fork");
    let org = inst.unique_repo_name("gpo");
    let (code, body) = inst.api("POST", "orgs", Some(&format!(r#"{{"username":"{org}"}}"#)));
    assert!((200..300).contains(&code), "{code}: {body}");
    let args = ["repo", "fork", "--remote", "--org", &org, "--fork-name", &fork];
    inst.fjo_env(&checkout, &env, args).assert_ok("fjo repo fork --remote");
    assert_eq!(
        url_of(&checkout, "origin"),
        ssh_url.replace(&repo.slug(), &format!("{org}/{fork}"))
    );
    // In a checkout of something else the source has no remote yet, and gets the server's address.
    let other = here.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    fjo_itest::git(&other, &["init", "--quiet"]);
    let args = ["repo", "fork", &repo.slug(), "--remote", "--org", &org, "--fork-name", &fork];
    inst.fjo_env(&other, &env, args).assert_ok("fjo repo fork --remote elsewhere");
    assert_eq!(url_of(&other, "upstream"), ssh_url);
    inst.api("DELETE", &format!("repos/{org}/{fork}"), None);
    inst.api("DELETE", &format!("orgs/{org}"), None);
}

/// A checkout whose remote goes through an `~/.ssh/config` alias resolves once the instance's
/// `ssh_host` names the alias. Only remote parsing is involved: no SSH connection is made.
#[test]
fn an_ssh_alias_remote_resolves_once_ssh_host_names_it() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["config set", "pr list"], hits: ["repoListPullRequests"]);

    let repo = TestRepo::create_initialized(inst, "ssh-alias");
    let work = Scratch::new("ssh-alias");
    let dir = work.path().join("checkout");
    repo.clone_to(&dir);
    let alias_url = format!("git@work-forge:{}.git", repo.slug());
    fjo_itest::git(&dir, &["remote", "set-url", "origin", &alias_url]);

    let cfg = Config::new("ssh-alias");
    login(inst, &cfg, &inst.token);
    // The host comes from hosts.toml and the checkout, not from the harness's FJO_HOST, which
    // would skip remote resolution altogether. Empty counts as unset.
    let mut env = cfg.env();
    env.extend([("FJO_HOST", ""), ("FJO_TOKEN", "")]);
    let cwd = dir.to_string_lossy().into_owned();

    let unknown = inst.fjo_env(Path::new("."), &env, ["pr", "list", "--cwd", &cwd]);
    unknown.assert_code(1, "fjo pr list in a checkout on an unnamed SSH alias");
    unknown.assert_says("fjo config set ssh_host work-forge --host");

    inst.fjo_env(
        Path::new("."),
        &env,
        ["config", "set", "ssh_host", "work-forge", "--host", &inst.base_url],
    )
    .assert_ok("fjo config set ssh_host");
    let listed =
        inst.fjo_env(Path::new("."), &env, ["pr", "list", "--cwd", &cwd, "--json", "number"]);
    listed.assert_ok("fjo pr list once ssh_host names the alias");
    assert_eq!(listed.json(), serde_json::json!([]), "{}", listed.stdout);
}

// ------------------------------------------------------------------------------------- alias

/// `alias set` refuses to replace an alias silently, `--clobber` replaces it (and the new
/// expansion really runs), and `alias delete` takes several names, all or nothing, or `--all`.
#[test]
fn aliases_refuse_silent_replacement_and_delete_in_bulk() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["alias set", "alias delete", "alias list", "issue list"],
        hits: ["issueListIssues"],
    );

    let repo = TestRepo::create(inst, "alias-bulk");
    let (code, body) = repo.api("POST", "issues", Some(r#"{"title":"only issue"}"#));
    assert!((200..300).contains(&code), "seeding failed: HTTP {code}: {body}");
    let cfg = Config::new("alias-bulk");
    let env = cfg.env();
    let fjo = |args: &[&str]| inst.fjo_env(Path::new("."), &env, args);
    let prs = format!("pr list -R {}", repo.slug());
    let issues = format!("issue list -R {}", repo.slug());

    fjo(&["alias", "set", "prs", &prs]).assert_ok("fjo alias set prs");
    fjo(&["alias", "set", "prs", &prs]).assert_ok("the same expansion again");
    let refused = fjo(&["alias", "set", "prs", &issues]);
    refused.assert_code(2, "fjo alias set over a different expansion");
    refused.assert_says("--clobber");
    fjo(&["alias", "set", "prs", &issues, "--clobber"]).assert_ok("fjo alias set --clobber");
    let ran = fjo(&["prs", "--json", "number,title"]);
    ran.assert_ok("fjo prs, now an alias for issue list");
    assert_eq!(ran.json()[0]["title"].as_str(), Some("only issue"), "{}", ran.stdout);

    let names = || {
        let listed = fjo(&["alias", "list", "--json", "name"]);
        listed.assert_ok("fjo alias list");
        listed.json()
    };
    fjo(&["alias", "set", "a", &prs]).assert_ok("fjo alias set a");
    fjo(&["alias", "delete", "prs", "a", "nope"]).assert_code(2, "a missing name deletes nothing");
    assert_eq!(names(), serde_json::json!([{ "name": "a" }, { "name": "prs" }]));
    fjo(&["alias", "delete", "prs", "a"]).assert_ok("fjo alias delete prs a");
    assert_eq!(names(), serde_json::json!([]));

    fjo(&["alias", "set", "b", &prs]).assert_ok("fjo alias set b");
    fjo(&["alias", "delete", "--all"]).assert_code(2, "--all without --yes and no terminal");
    fjo(&["alias", "delete", "--all", "--yes"]).assert_ok("fjo alias delete --all --yes");
    assert_eq!(names(), serde_json::json!([]));
}

/// The claim the whole alias feature makes: `fjo alias set X '<command>'` then `fjo X` runs that
/// command — including its positional placeholders — against the server.
///
/// `crates/fjo/tests/setup.rs` proves expansion happens, using `completion fish` because it is
/// the one command needing neither a host nor a network. That leaves the interesting half
/// untested: an alias whose expansion carries `-R`, `--json` and a `$1` has to survive
/// re-parsing as a real command line and produce the same answer the command would have.
#[test]
fn an_alias_expands_into_a_command_that_really_runs_against_the_instance() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["alias set", "alias list", "alias import", "alias delete", "issue list", "issue view"],
        hits: ["issueListIssues", "issueGetIssue"],
    );

    let repo = TestRepo::create(inst, "alias");
    for title in ["first issue", "second issue"] {
        let (code, body) = repo.api("POST", "issues", Some(&format!(r#"{{"title":"{title}"}}"#)));
        assert!((200..300).contains(&code), "seeding {title} failed: HTTP {code}: {body}");
    }

    let cfg = Config::new("alias");
    let env = cfg.env();
    let list_expansion = format!("issue list -R {} --json number,title", repo.slug());
    let view_expansion = format!("issue view $1 -R {} --json number,title", repo.slug());

    inst.fjo_env(Path::new("."), &env, ["alias", "set", "mine", &list_expansion])
        .assert_ok("fjo alias set mine");
    inst.fjo_env(Path::new("."), &env, ["alias", "set", "one", &view_expansion])
        .assert_ok("fjo alias set one");

    let listed = inst.fjo_env(Path::new("."), &env, ["alias", "list", "--json", "name,expansion"]);
    listed.assert_ok("fjo alias list");
    let names: BTreeSet<String> = listed
        .json()
        .as_array()
        .expect("an array of aliases")
        .iter()
        .filter_map(|a| a["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        names,
        BTreeSet::from(["mine".to_owned(), "one".to_owned()]),
        "alias list must show exactly the user's aliases (built-ins are hidden): {}",
        listed.stdout
    );

    // The point: the alias runs, and what comes back is the server's answer.
    let run = inst.fjo_env(Path::new("."), &env, ["mine"]);
    run.assert_ok("fjo mine (an alias for issue list)");
    let rows = run.json();
    let titles: BTreeSet<String> = rows
        .as_array()
        .expect("an array of issues")
        .iter()
        .filter_map(|i| i["title"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        titles,
        BTreeSet::from(["first issue".to_owned(), "second issue".to_owned()]),
        "the alias did not reach the repository its expansion names: {}",
        run.stdout
    );

    // `$1` is positional, and what it substitutes has to survive into the request.
    let run = inst.fjo_env(Path::new("."), &env, ["one", "2"]);
    run.assert_ok("fjo one 2 (an alias with a placeholder)");
    assert_eq!(run.json()["number"].as_u64(), Some(2), "{}", run.stdout);
    assert_eq!(run.json()["title"].as_str(), Some("second issue"), "{}", run.stdout);

    // Import installs what it can and reports what it cannot, rather than refusing the file.
    let file = cfg.dir.join("aliases.toml");
    std::fs::write(
        &file,
        format!(
            "[aliases]\nmine = \"issue list -R {} --json number\"\nextra = \"issue list -R {} --json number\"\npr = \"pr list\"\n",
            repo.slug(),
            repo.slug()
        ),
    )
    .expect("write the alias file");

    let imported = inst.fjo_env(Path::new("."), &env, ["alias", "import", &file.to_string_lossy()]);
    imported.assert_ok("fjo alias import");
    imported.assert_says("skipped pr");
    // Without --clobber an existing alias is left alone, which is the difference the flag buys.
    let expansion_of = |name: &str| -> String {
        let run = inst.fjo_env(Path::new("."), &env, ["alias", "list", "--json", "name,expansion"]);
        run.assert_ok("fjo alias list");
        run.json()
            .as_array()
            .expect("an array")
            .iter()
            .find(|a| a["name"].as_str() == Some(name))
            .and_then(|a| a["expansion"].as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    assert_eq!(expansion_of("mine"), list_expansion, "import must not clobber without --clobber");
    assert!(!expansion_of("extra").is_empty(), "the importable alias should have been installed");
    assert!(
        expansion_of("pr").is_empty(),
        "an alias shadowing a real command must never be installed"
    );

    let clobbered = inst.fjo_env(
        Path::new("."),
        &env,
        ["alias", "import", &file.to_string_lossy(), "--clobber"],
    );
    clobbered.assert_ok("fjo alias import --clobber");
    assert_ne!(expansion_of("mine"), list_expansion, "--clobber must replace what is there");

    inst.fjo_env(Path::new("."), &env, ["alias", "delete", "one"]).assert_ok("fjo alias delete");
    let gone = inst.fjo_env(Path::new("."), &env, ["one", "2"]);
    assert!(!gone.ok(), "a deleted alias must not still expand:\n{}", gone.stdout);
}

// ------------------------------------------------------------------------------------ status

/// `fjo status` answers "what is waiting for me, anywhere" out of four concurrent reads, and the
/// sections have to hold what the server actually assigned rather than whatever came back first.
///
/// Instance-wide by nature: it searches every repository the token can see, and other test
/// binaries share this Forgejo. So nothing here counts rows — it looks for the two items this
/// test created, and then proves `--exclude` removes exactly them.
#[test]
fn status_reports_what_was_assigned_and_exclusion_removes_exactly_it() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["status"], hits: ["issueSearchIssues", "notifyGetList"]);

    let repo = TestRepo::create_initialized(inst, "status");
    let tag = format!("status-marker-{}", std::process::id());
    let issue_title = format!("{tag}-issue");
    let pr_title = format!("{tag}-pull");

    let (code, body) = repo.api(
        "POST",
        "issues",
        Some(&format!(r#"{{"title":"{issue_title}","assignees":["{}"]}}"#, inst.user)),
    );
    assert!((200..300).contains(&code), "seeding the issue failed: HTTP {code}: {body}");

    seed_branch(&repo, "feature", "f.txt");
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(
            r#"{{"title":"{pr_title}","head":"feature","base":"main","assignees":["{}"]}}"#,
            inst.user
        )),
    );
    assert!((200..300).contains(&code), "seeding the pull request failed: HTTP {code}: {body}");

    // The index is written from a queue, so the search does not see either item immediately.
    let titles = |args: &[&str]| -> BTreeSet<String> {
        let run = inst.fjo(args);
        run.assert_ok(&format!("fjo {}", args.join(" ")));
        let board = run.json();
        ["assigned_issues", "assigned_pull_requests"]
            .iter()
            .filter_map(|k| board[*k].as_array())
            .flatten()
            .filter_map(|i| i["title"].as_str().map(str::to_owned))
            .collect()
    };
    let selected = ["status", "--json", "assigned_issues,assigned_pull_requests", "--limit", "100"];
    eventually("the assigned issue and pull request reached the issue index", || {
        let got = titles(&selected);
        got.contains(&issue_title) && got.contains(&pr_title)
    });

    // `--org` narrows to one owner and must keep them; the sections come from one endpoint with
    // an `owner` parameter, so a filter applied to the wrong call would drop everything.
    let mut scoped = selected.to_vec();
    scoped.extend(["--org", &inst.user]);
    let got = titles(&scoped);
    assert!(got.contains(&issue_title), "--org {} dropped the assigned issue", inst.user);
    assert!(got.contains(&pr_title), "--org {} dropped the assigned pull request", inst.user);

    // `--exclude` is applied here rather than by the server, against `repository.full_name`, and
    // it must be exact: a prefix match would also hide a differently-named repository.
    let slug = repo.slug();
    let mut excluded = selected.to_vec();
    excluded.extend(["-e", &slug]);
    let got = titles(&excluded);
    assert!(
        !got.contains(&issue_title) && !got.contains(&pr_title),
        "-e {slug} left its own repository's items in the report: {got:?}"
    );

    // A malformed `--exclude` is a usage error, decided before anything is fetched.
    let bad = inst.fjo(["status", "-e", "not-a-slug"]);
    bad.assert_code(2, "fjo status -e with no owner");
    bad.assert_says("owner/name");

    // Mentions: somebody else opens an issue that mentions you. The search index is written from
    // a queue, so it is polled for; then `-e` removes it like every other section.
    // Forgejo never notifies or indexes a mention of yourself by yourself, hence the second
    // account; the repository is made public so it may open an issue there.
    let other = inst.scoped_user("statusmention", &["all"]).expect("a second account");
    repo.api("PATCH", "", Some(r#"{"private":false}"#));
    let mention_title = format!("{tag}-mention");
    let (code, body) = inst.api_as(
        &other.token,
        "POST",
        &format!("repos/{slug}/issues"),
        Some(&format!(r#"{{"title":"{mention_title}","body":"ping @{}"}}"#, inst.user)),
    );
    assert!((200..300).contains(&code), "seeding the mention failed: HTTP {code}: {body}");
    let mentions = |extra: &[&str]| -> BTreeSet<String> {
        let mut args = vec!["status", "--json", "mentions", "--limit", "100"];
        args.extend(extra);
        let run = inst.fjo(&args);
        run.assert_ok(&format!("fjo {}", args.join(" ")));
        run.json()["mentions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i["title"].as_str().map(str::to_owned))
            .collect()
    };
    eventually("the mention reached the issue index", || mentions(&[]).contains(&mention_title));
    assert!(
        !mentions(&["-e", &slug]).contains(&mention_title),
        "-e {slug} left its own repository's mention in the report"
    );

    // A token that may read issues and not the inbox loses that section and no other.
    let narrow = inst.scoped_user("statusnarrow", &["read:issue"]).expect("a third account");
    let board = inst.fjo_as(&narrow.token, ["status", "--json", "assigned_issues,activity"]);
    board.assert_code(4, "fjo status without the notification scope");
    let got = board.json();
    assert!(got["assigned_issues"].is_array() && got["activity"].is_null(), "{got}");
    board.assert_says("could not read notifications");
    board.assert_says("read:notification");

    // The fourth section is notifications, and the whole board renders on the human path too.
    let human = inst.fjo(["status", "--limit", "100"]);
    human.assert_ok("fjo status (human)");
    assert!(
        human.stdout.contains(&issue_title),
        "the human report omits the issue it was given:\n{}",
        human.stdout
    );
}

// ------------------------------------------------------------------------------------ browse

/// Every route `browse` composes, checked against the instance the URLs are supposed to name.
///
/// `-n` throughout, so nothing is ever opened. The interesting one is the last: a file path with
/// no `--branch` and no checkout is the single case that costs a request, because the default
/// branch has to come from the server. Run from a scratch directory rather than the crate's own,
/// or `fjo` would find *this* repository's checked-out branch and the request would never happen.
#[test]
fn browse_composes_every_route_and_asks_the_server_only_when_it_must() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["browse"], hits: ["repoGet", "repoGetSingleCommit"]);

    let repo = TestRepo::create_initialized(inst, "browse");
    let outside = Scratch::new("browse");
    let root = format!("{}/{}", inst.base_url, repo.slug());

    let slug = repo.slug();
    let url = |args: &[&str]| -> String {
        let mut full: Vec<&str> = vec!["browse", "-n", "-R", &slug];
        full.extend_from_slice(args);
        let run = inst.fjo_in(outside.path(), &full);
        run.assert_ok(&format!("fjo {}", full.join(" ")));
        run.stdout.trim().to_owned()
    };

    assert_eq!(url(&[]), root, "the bare form opens the repository");
    // Issues and pull requests share one numbering sequence, and Forgejo redirects the one route
    // to the other, so a number must not have to say which it is.
    assert_eq!(url(&["42"]), format!("{root}/issues/42"));
    assert_eq!(url(&["--issues"]), format!("{root}/issues"));
    assert_eq!(url(&["--pulls"]), format!("{root}/pulls"));
    assert_eq!(url(&["--wiki"]), format!("{root}/wiki"));
    assert_eq!(url(&["--releases"]), format!("{root}/releases"));
    assert_eq!(url(&["--settings"]), format!("{root}/settings"));
    assert_eq!(url(&["--actions"]), format!("{root}/actions"));
    assert_eq!(url(&["-b", "dev"]), format!("{root}/src/branch/dev"));
    // A name or a short id is looked up, because `feed` may be either; a whole id is not.
    let main = format!("repos/{slug}/git/commits/main");
    let tip = inst.fjo_in(outside.path(), ["api", main.as_str(), "--jq", ".sha"]);
    tip.assert_ok("fjo api …/git/commits/main");
    let tip = tip.stdout.trim().trim_matches('"').to_owned();
    for named in ["main", &tip[..8], &tip] {
        assert_eq!(url(&["-c", named]), format!("{root}/commit/{tip}"), "{named}");
    }
    assert_eq!(url(&["-b", "dev", "docs/a b.md"]), format!("{root}/src/branch/dev/docs/a%20b.md"));
    assert_eq!(
        url(&["-b", "dev", "src/main.rs:120"]),
        format!("{root}/src/branch/dev/src/main.rs#L120")
    );

    // The one request: no branch, no checkout, so the default branch comes from the repository.
    assert_eq!(
        url(&["src/main.rs:120"]),
        format!("{root}/src/branch/main/src/main.rs#L120"),
        "a file path outside a checkout has to be anchored to the server's default branch"
    );

    // The pages added later, and a bare commit id. Each address must answer an anonymous GET on
    // a public repository, so a route Forgejo does not have fails here rather than in a browser.
    let (code, body) = repo.api("PATCH", "", Some(r#"{"private":false}"#));
    assert_eq!(code, 200, "making {slug} public: {body}");
    let (code, branch) = repo.api("GET", "branches/main", None);
    assert_eq!(code, 200, "reading main: {branch}");
    let branch: serde_json::Value = serde_json::from_str(&branch).expect("a branch document");
    let head = branch["commit"]["id"].as_str().expect("main has a head commit").to_owned();
    // An all-digit prefix would be read as an issue number, so take one with a letter in it
    // (the whole id has one, short of odds no test run will meet).
    let short = (10..=head.len())
        .map(|n| &head[..n])
        .find(|prefix| prefix.bytes().any(|b| b.is_ascii_alphabetic()))
        .unwrap_or(&head);
    for (args, want) in [
        (&[][..], root.clone()),
        (&["--issues"], format!("{root}/issues")),
        (&["--pulls"], format!("{root}/pulls")),
        (&["--wiki"], format!("{root}/wiki")),
        (&["--releases"], format!("{root}/releases")),
        (&["--actions"], format!("{root}/actions")),
        (&["--labels"], format!("{root}/labels")),
        (&["--milestones"], format!("{root}/milestones")),
        (&["--branches"], format!("{root}/branches")),
        (&["--activity"], format!("{root}/activity")),
        (&["--projects"], format!("{root}/projects")),
        (&["--commits", "-b", "main"], format!("{root}/commits/branch/main")),
        (&["--commits"], format!("{root}/commits/branch/main")),
        // A short id is looked up, and the page is the whole one's.
        (&[short], format!("{root}/commit/{head}")),
    ] {
        let got = url(args);
        assert_eq!(got, want, "fjo browse {args:?}");
        assert_eq!(anonymous_status(&got), 200, "{got} is not a page Forgejo serves");
    }

    // Two destinations at once is a usage error rather than a silent preference for one.
    let clash = inst.fjo_in(outside.path(), ["browse", "-n", "-R", &repo.slug(), "42", "--issues"]);
    clash.assert_code(2, "fjo browse with a target and a target flag");
    // A branch on a page that is not about one would be dropped unseen, so it is refused.
    let ignored =
        inst.fjo_in(outside.path(), ["browse", "-n", "-R", &repo.slug(), "--labels", "-b", "main"]);
    ignored.assert_code(2, "fjo browse --labels -b main");
}

/// A private repository read without a token answers 404 for the branch and for the repository
/// alike. Inside its checkout that is no "missing branch": `browse` keeps the checked-out branch
/// and prints the address offline, as it does when the server cannot be asked at all.
#[test]
fn browse_in_a_private_checkout_without_a_token_keeps_the_checked_out_branch() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["browse"]);
    let repo = TestRepo::create_initialized(inst, "browse-private");
    let outside = Scratch::new("browse-private");
    let checkout = outside.path().join("clone");
    repo.clone_to(&checkout);
    let root = format!("{}/{}", inst.base_url, repo.slug());

    // The checkout names the repository without the token the harness clones with, and the one
    // configured host has no login: every request goes out anonymous.
    fjo_itest::git(&checkout, &["remote", "set-url", "origin", &format!("{root}.git")]);
    let config = Config::new("browse-private");
    let host = inst.base_url.split_once("://").map_or(inst.base_url.as_str(), |(_, h)| h);
    std::fs::write(
        config.dir.join("hosts.toml"),
        format!(
            "active = \"{host}\"\n\n[[hosts]]\nname = \"{host}\"\nurl = \"{}\"\n",
            inst.base_url
        ),
    )
    .expect("write hosts.toml");
    let mut env = config.env();
    env.extend([("FJO_TOKEN", ""), ("FORGEJO_TOKEN", ""), ("FJO_HOST", "")]);
    let run = inst.fjo_env(&checkout, &env, ["browse", "-n", "--commits"]);
    run.assert_ok("fjo browse -n --commits in a private checkout without a token");
    assert_eq!(run.stdout.trim(), format!("{root}/commits/branch/main"));
}

/// The HTTP status an anonymous `GET` of `url` answers with, through curl rather than fjo.
fn anonymous_status(url: &str) -> u16 {
    let out = std::process::Command::new("curl")
        .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", "--max-time", "30", url])
        .output()
        .expect("curl runs");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0)
}

// -------------------------------------------------------------------------------- completion

/// Completions are the first thing a new user generates, often before `auth login`, and each
/// shell has to get its own script rather than whichever one was generated first.
///
/// The distinctness check is the part `crates/fjo/tests/setup.rs` does not make: a `<SHELL>`
/// argument that was parsed and then ignored would still produce five successful runs naming
/// `fjo`, and every assertion about content would pass.
#[test]
fn every_supported_shell_gets_its_own_non_empty_completion_script() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["completion"]);

    let cfg = Config::new("completion");
    let env = cfg.env();
    let mut scripts: BTreeSet<String> = BTreeSet::new();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let run = inst.fjo_env(Path::new("."), &env, ["completion", shell]);
        run.assert_ok(&format!("fjo completion {shell}"));
        assert!(!run.stdout.trim().is_empty(), "the {shell} script is empty");
        assert!(run.stdout.contains("FJO_COMPLETE"), "the {shell} script does not call back");
        let marker = run.stdout.trim_end().lines().last().unwrap_or_default();
        assert!(
            marker.starts_with("# fjo ") && marker.contains(" dynamic completion "),
            "the {shell} script has no marker: {marker}"
        );
        assert!(
            scripts.insert(run.stdout.clone()),
            "the {shell} script is byte-identical to another shell's, so <SHELL> was ignored"
        );
        let fixed = inst.fjo_env(Path::new("."), &env, ["completion", shell, "--static"]);
        fixed.assert_ok(&format!("fjo completion {shell} --static"));
        assert!(fixed.stdout.contains("auth"), "the static {shell} script has no auth");
    }
    // Generating them must need no configuration at all — no host, no token, no files written.
    assert!(!cfg.exists("hosts.toml"), "completion wrote a credential file");
    assert!(!cfg.exists("config.toml"), "completion wrote a configuration file");
}

/// What the scripts call back into, against a real server: issue numbers and labels from the
/// instance, field names offline, nothing on stderr, and nothing asked once `api_completion` is
/// off.
#[test]
fn dynamic_completion_offers_values_from_the_instance() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["completion"], hits: ["issueListIssues", "issueListLabels"]);

    let repo = TestRepo::create_initialized(inst, "complete");
    let (code, body) = repo.api("POST", "issues", Some(r#"{"title":"Fix the widget"}"#));
    assert!((200..300).contains(&code), "seeding the issue failed: HTTP {code}: {body}");
    let number = serde_json::from_str::<serde_json::Value>(&body).expect("an issue")["number"]
        .as_u64()
        .expect("a number")
        .to_string();
    let (code, body) =
        repo.api("POST", "labels", Some(r##"{"name":"kind/bug","color":"#ff0000"}"##));
    assert!((200..300).contains(&code), "seeding the label failed: HTTP {code}: {body}");
    let work = Scratch::new("complete");
    let dir = work.path().join("checkout");
    repo.clone_to(&dir);
    let cfg = Config::new("complete");
    login(inst, &cfg, &inst.token);
    let mut env = cfg.env();
    env.extend([("FJO_HOST", ""), ("FJO_TOKEN", "")]);

    let tab = |words: &[&str]| {
        let index = (words.len() - 1).to_string();
        let mut e = env.clone();
        e.extend([
            ("FJO_COMPLETE", "bash"),
            ("_CLAP_COMPLETE_INDEX", index.as_str()),
            ("_CLAP_IFS", "\n"),
        ]);
        let mut args = vec!["--"];
        args.extend_from_slice(words);
        let run = inst.fjo_env(&dir, &e, &args);
        run.assert_ok(&format!("completing {words:?}"));
        assert!(run.stderr.is_empty(), "completing {words:?} printed: {}", run.stderr);
        run.stdout.lines().map(str::to_owned).collect::<Vec<_>>()
    };

    let before = files_of(&cfg.dir);
    let issues = tab(&["fjo", "issue", "view", ""]);
    assert!(issues.contains(&number), "issue {number} not offered: {issues:?}");
    let labels = tab(&["fjo", "issue", "edit", &number, "--add-label", ""]);
    assert!(labels.contains(&"kind/bug".to_owned()), "{labels:?}");
    let fields = tab(&["fjo", "-R", &repo.slug(), "pr", "list", "--json", "num"]);
    assert_eq!(fields, ["number"]);
    assert_eq!(files_of(&cfg.dir), before, "completing changed the configuration");

    inst.fjo_env(Path::new("."), &env, ["config", "set", "api_completion", "disabled"])
        .assert_ok("fjo config set api_completion disabled");
    let issues = tab(&["fjo", "issue", "view", ""]);
    assert!(!issues.contains(&number), "asked the instance with api_completion off: {issues:?}");
}

// ------------------------------------------------------------------------------------ doctor

/// Every file of a directory and its bytes: what "nothing was written" is checked against.
fn files_of(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_file() {
            out.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
        }
    }
    out
}

/// The row of a `fjo doctor --json` report named `name`.
fn doctor_row(run: &Run, name: &str) -> serde_json::Value {
    run.json()
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name).cloned())
        .unwrap_or_else(|| panic!("no {name} row in {}", run.stdout))
}

/// `fjo doctor` in a checkout of a real repository: the instance, the account and the
/// repository pass; a rejected token fails the account with the way out, without printing it;
/// another saved host is never contacted; and a dry run writes nothing.
#[test]
fn doctor_reports_a_healthy_checkout_and_a_broken_token() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["doctor"], hits: ["getVersion", "userGetCurrent", "repoGet"]);

    let repo = TestRepo::create_initialized(inst, "doctor");
    let work = Scratch::new("doctor");
    let dir = work.path().join("checkout");
    repo.clone_to(&dir);
    let cfg = Config::new("doctor");
    login(inst, &cfg, &inst.token);
    // The host comes from hosts.toml and the checkout, as a user's would.
    let mut env = cfg.env();
    env.extend([("FJO_HOST", ""), ("FJO_TOKEN", "")]);

    let human = inst.fjo_env(&dir, &env, ["doctor"]);
    human.assert_ok("fjo doctor in a healthy checkout");
    for word in ["instance", "account", "repository", &repo.slug()] {
        human.assert_says(word);
    }
    let report = inst.fjo_env(&dir, &env, ["doctor", "--json", "name,status"]);
    report.assert_ok("fjo doctor --json");
    for name in ["instance", "account", "repository", "host"] {
        assert_eq!(doctor_row(&report, name)["status"], "ok", "{name}: {}", report.stdout);
    }
    assert!(!report.stdout.contains("\"failed\""), "{}", report.stdout);

    // A rejected token from the environment, the CI pattern (FJO_HOST and FJO_TOKEN, nothing
    // saved): the account fails, naming the variable, and the token itself appears nowhere.
    let bogus = "bogus-doctor-token-5f0e";
    let rejected =
        inst.fjo_env(&dir, &[("FJO_TOKEN", bogus)], ["doctor", "--json", "name,status,detail,fix"]);
    rejected.assert_code(1, "fjo doctor with a rejected token");
    let account = doctor_row(&rejected, "account");
    assert_eq!(account["status"], "failed", "{}", rejected.stdout);
    // No command finds a valid token, so the line says it and there is no fix to paste.
    let detail = account["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("export a valid token in $FJO_TOKEN"), "{account}");
    assert!(account["fix"].is_null(), "{account}");
    no_token_anywhere(&rejected, bogus, "fjo doctor with a rejected token");

    // Another saved host nothing listens on: never contacted, never named.
    let hosts = cfg.dir.join("hosts.toml");
    let mut text = cfg.read("hosts.toml");
    text.push_str("\n[[hosts]]\nname = \"127.0.0.1:9\"\nurl = \"http://127.0.0.1:9\"\n");
    std::fs::write(&hosts, text).expect("add a second host");
    let two = inst.fjo_env(&dir, &env, ["doctor"]);
    two.assert_ok("fjo doctor with a second, unreachable host saved");
    assert!(
        !two.stdout.contains("127.0.0.1:9") && !two.stderr.contains("127.0.0.1:9"),
        "{}",
        two.stdout
    );

    // A dry run writes nothing, and reports nothing withheld.
    let before = files_of(&cfg.dir);
    let dry = inst.fjo_env(&dir, &env, ["--dry-run", "doctor"]);
    dry.assert_ok("fjo --dry-run doctor");
    assert!(!dry.stderr.contains("Dry run"), "{}", dry.stderr);
    assert_eq!(files_of(&cfg.dir), before, "fjo --dry-run doctor changed the configuration");

    // Offline, against the unreachable host: nothing is asked of it.
    let offline = inst.fjo_env(
        &dir,
        &env,
        ["doctor", "--offline", "--host", "127.0.0.1:9", "--json", "name,status"],
    );
    offline.assert_ok("fjo doctor --offline on an unreachable host");
    assert_eq!(doctor_row(&offline, "instance")["status"], "skipped", "{}", offline.stdout);
}

// ----------------------------------------------------------------------------------- upgrade

/// A release server on loopback for `fjo upgrade`: fixed responses by path, and a record of
/// every request head it was sent.
///
/// `crates/fjo/tests/upgrade.rs` has the full version of this and the full set of cases. This
/// one exists because the coverage ratchet counts what the **live** suite drove, and because the
/// live suite is the only place a real credential for a real server is in the environment.
#[cfg(all(unix, debug_assertions))]
mod release_stub {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct State {
        routes: BTreeMap<String, Vec<u8>>,
        heads: Vec<String>,
    }

    pub struct Stub {
        pub base: String,
        state: Arc<Mutex<State>>,
    }

    impl Stub {
        pub fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let base = format!("http://{}", listener.local_addr().expect("a bound address"));
            let state = Arc::new(Mutex::new(State::default()));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let _ = answer(stream, &shared);
                }
            });
            Self { base, state }
        }

        pub fn serve(&self, path: &str, body: impl Into<Vec<u8>>) {
            self.state.lock().expect("stub state").routes.insert(path.to_owned(), body.into());
        }

        /// Every request head received so far, lowercased.
        pub fn heads(&self) -> Vec<String> {
            self.state.lock().expect("stub state").heads.clone()
        }
    }

    fn answer(mut stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let target = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
        let path = target.split('?').next().unwrap_or("/");
        let body = {
            let mut state = state.lock().expect("stub state");
            state.heads.push(head.to_ascii_lowercase());
            state.routes.get(path).cloned()
        };
        let (status, body) = match body {
            Some(b) => (200, b),
            None => (404, b"Not Found".to_vec()),
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(&body)?;
        stream.flush()
    }
}

/// The stand-in for a released binary, and its SHA-256.
///
/// A constant pair rather than a hash computed here, so this crate needs no digest dependency.
/// They must move together: after editing the script, recompute with `sha256sum`. A stale hash
/// cannot pass — `fjo upgrade` would refuse the download with a checksum mismatch.
#[cfg(all(unix, debug_assertions))]
const RELEASED_BINARY: &str = "#!/bin/sh\ncase \"$1\" in\n  --version) echo \"fjo 9.9.9 (Forgejo API 0.0.0)\" ;;\n  completion) echo \"# fjo 9.9.9 completions for $2\" ;;\nesac\n";
#[cfg(all(unix, debug_assertions))]
const RELEASED_SHA256: &str = "f44e09d3f876aa857285d001a9b801fda310723a92fe34dc3381f44c8ec58c6f";

/// `fjo upgrade` replacing the real binary, with a live instance's token in its environment.
///
/// Two things are checked here that the hermetic suite cannot check as well. The first is the
/// command end to end through the same executable every other live test drives. The second is
/// the one that matters: the harness's environment holds a **working** token for a real Forgejo,
/// and `fjo upgrade` talks to a different server entirely, so nothing it sends may carry it.
///
/// The binary reaches the stub through an override that exists only in debug builds — which is
/// what `cargo xtask itest` builds — hence the `cfg`. A release build has no such override, and
/// this test must not be allowed to run there against github.com.
#[test]
#[cfg(all(unix, debug_assertions))]
fn upgrade_replaces_the_binary_and_keeps_the_instance_token_to_itself() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let inst = instance_or_skip!();
    cover!(porcelain: ["upgrade"]);

    // A second name for the built binary, in a directory of its own beside the build: the
    // shared binary must survive this test, and it is too large to put in a temporary directory
    // that may be memory. `fjo upgrade` replaces the name by a rename, so the build's own file is
    // never written.
    //
    // A hard link and not a copy. Copying holds a write descriptor on the new file, and the other
    // tests in this process are starting children all the while: one forked in that window keeps
    // the descriptor until its own `exec`, and until then running the copy fails with "Text file
    // busy" (ETXTBSY). Renaming a finished copy into place would not help, since the descriptor
    // is on the file and not the name. A link opens nothing for writing, so there is no window.
    let built = fjo_itest::fjo_bin();
    let dir = built
        .parent()
        .expect("the binary has a directory")
        .join(format!("fjo-itest-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("a scratch install directory");
    std::fs::create_dir_all(dir.join("home")).expect("a scratch home directory");
    let exe = dir.join("bin").join("fjo");
    std::fs::hard_link(&built, &exe).expect("link the built fjo beside it");
    // The file as it is now: a link shares it with the build, so "unchanged" is "the same file,
    // not written since", rather than a comparison with the build's copy.
    let identity = |path: &std::path::Path| {
        let meta = std::fs::metadata(path).expect("stat");
        (meta.ino(), meta.len(), meta.modified().expect("an mtime"))
    };
    let original = identity(&exe);

    let stub = release_stub::Stub::start();
    stub.serve(
        "/api/releases",
        r#"[{"tag_name":"gea-v99.0.0","draft":false,"prerelease":false},
            {"tag_name":"v9.9.9","draft":false,"prerelease":false},
            {"tag_name":"v10.0.0","draft":true,"prerelease":false}]"#,
    );
    let api = format!("{}/api/releases?per_page=100", stub.base);
    let download = format!("{}/dl", stub.base);
    let home = dir.join("home");
    let run = |args: &[&str]| -> Run {
        let mut cmd = fjo_testenv::command(&exe);
        cmd.args(args)
            .current_dir(&dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        // Everything every other live test hands fjo, the instance's token included.
        for (key, value) in inst.child_env() {
            cmd.env(key, value);
        }
        cmd.env("HOME", &home)
            .env("FJO_UPGRADE_TEST_API_URL", &api)
            .env("FJO_UPGRADE_TEST_DOWNLOAD_URL", &download);
        let out = cmd.output().expect("the copied fjo runs");
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    };

    // `--check`: there is a newer release (not gea's, not the draft), nothing is changed, and
    // the exit code says so. The same run reports which build this is, which names the asset.
    let check = run(&["upgrade", "--check", "--json", "current_version,target_version,platform"]);
    check.assert_code(3, "fjo upgrade --check with a newer release");
    let report = check.json();
    assert_eq!(report["target_version"], "9.9.9", "the newest release of fjo: {report}");
    let platform = report["platform"].as_str().expect("a target triple").to_owned();
    let current = report["current_version"].as_str().expect("a version").to_owned();
    assert_eq!(identity(&exe), original, "--check changed the binary");

    let asset = format!("fjo-v9.9.9-{platform}");
    stub.serve(&format!("/dl/v9.9.9/{asset}"), RELEASED_BINARY);
    stub.serve(&format!("/dl/v9.9.9/{asset}.sha256"), format!("{RELEASED_SHA256}  {asset}\n"));

    let upgrade = run(&["upgrade"]);
    upgrade.assert_ok("fjo upgrade");
    assert_eq!(
        upgrade.stdout.trim_end(),
        format!("upgraded fjo {current} -> 9.9.9 at {}", exe.display())
    );
    assert_eq!(std::fs::read(&exe).expect("read the binary"), RELEASED_BINARY.as_bytes());
    assert_eq!(std::fs::metadata(&exe).expect("stat").permissions().mode() & 0o777, 0o755);
    let left: Vec<String> = std::fs::read_dir(dir.join("bin"))
        .expect("list")
        .map(|e| e.expect("an entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["fjo"], "a staging file was left beside the binary");
    assert_eq!(identity(&built), original, "the upgrade wrote into the build's own binary");

    // The token is a live credential for `inst`. It was in the environment of both runs, and
    // neither it nor the host it belongs to may appear in anything sent to the release server.
    let env = inst.child_env();
    let secret = |key: &str| {
        env.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_ascii_lowercase())
            .expect("set by the harness")
    };
    let (token, host) = (secret("FJO_TOKEN"), secret("FJO_HOST"));
    let heads = stub.heads();
    assert_eq!(heads.len(), 4, "list, list, checksum, binary");
    for head in &heads {
        // Never print `head` or the token: an assertion about a leak must not be one.
        assert!(!head.contains(&token), "the instance token was sent to the release server");
        assert!(!head.contains("authorization:"), "an Authorization header was sent");
        assert!(!head.contains(&host), "the instance's address was sent to the release server");
        assert!(
            head.contains(&format!("user-agent: fjo/{current}\r\n")),
            "an unexpected User-Agent"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------------------------ search

/// Forgejo 16.0.4 has **no code-search endpoint**: `/explore/code` is web UI only. So
/// `search code` cannot search, and what it owes the user is to say why and name what does work.
///
/// This is asserted against the live instance rather than only as a unit test because the claim
/// is about *this server*: the control below runs the alternative the message recommends and
/// shows it finds the repository, so the advice is checked rather than merely quoted. If a later
/// Forgejo grows the endpoint, the right response is to implement the command — and this test is
/// where that shows up.
#[test]
fn search_code_refuses_and_the_alternative_it_names_really_works() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["search code", "search repos"], hits: ["repoSearch"]);

    let repo = TestRepo::create(inst, "searchcode");

    let run = inst.fjo(["search", "code", &repo.name]);
    run.assert_code(2, "fjo search code");
    run.assert_says("code search is only available in the web interface");
    run.assert_says("--web");
    run.assert_says("fjo search repos");

    // The recommended alternative, against the same instance.
    let found = inst.fjo(["search", "repos", &repo.name, "--json", "full_name", "--limit", "50"]);
    found.assert_ok("fjo search repos");
    let names: BTreeSet<String> = found
        .json()
        .as_array()
        .expect("an array of repositories")
        .iter()
        .filter_map(|r| r["full_name"].as_str().map(str::to_owned))
        .collect();
    assert!(
        names.contains(&repo.slug()),
        "`fjo search repos` is what the refusal recommends, and it did not find {}: {names:?}",
        repo.slug()
    );
}

/// `search prs` is `/repos/issues/search` with `type=pulls`, and the filters have to reach the
/// server rather than being applied to whatever it sent back.
///
/// An organization of this test's own is the isolation: the instance is shared with eight other
/// test binaries, all acting as the same admin, so `--owner <that admin>` would be a moving
/// target. With one owner holding exactly one pull request, both the positive and the negative
/// assertion are exact.
#[test]
fn search_prs_is_scoped_by_the_owner_and_state_it_was_given() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["search prs"], hits: ["issueSearchIssues"]);

    let org = format!("prsearch{}", std::process::id());
    let (code, body) = inst.api("POST", "orgs", Some(&format!(r#"{{"username":"{org}"}}"#)));
    assert!((200..300).contains(&code) || code == 422, "could not create {org}: {code} {body}");

    let name = inst.unique_repo_name("prsearch-repo");
    let (code, body) = inst.api(
        "POST",
        &format!("orgs/{org}/repos"),
        Some(&format!(
            r#"{{"name":"{name}","private":true,"auto_init":true,"default_branch":"main"}}"#
        )),
    );
    assert!((200..300).contains(&code), "could not create {org}/{name}: HTTP {code}: {body}");

    let slug = format!("{org}/{name}");
    let api = |method: &str, path: &str, body: Option<&str>| {
        inst.api(method, &format!("repos/{slug}/{path}"), body)
    };
    let (code, body) = api("POST", "branches", Some(r#"{"new_branch_name":"feature"}"#));
    assert!((200..300).contains(&code), "could not branch: HTTP {code}: {body}");
    let content = forgejo_core::http::base64::encode("one\n");
    let (code, body) = api(
        "POST",
        "contents/f.txt",
        Some(&format!(r#"{{"content":"{content}","message":"add f.txt","branch":"feature"}}"#)),
    );
    assert!((200..300).contains(&code), "could not commit: HTTP {code}: {body}");
    let title = format!("prsearch-{}", std::process::id());
    let (code, body) = api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{title}","head":"feature","base":"main"}}"#)),
    );
    assert!((200..300).contains(&code), "could not open the pull request: HTTP {code}: {body}");

    let titles = |args: &[&str]| -> BTreeSet<String> {
        let run = inst.fjo(args);
        run.assert_ok(&format!("fjo {}", args.join(" ")));
        run.json()
            .as_array()
            .expect("an array of pull requests")
            .iter()
            .filter_map(|p| p["title"].as_str().map(str::to_owned))
            .collect()
    };

    eventually("the pull request reached the issue index", || {
        titles(&["search", "prs", "--owner", &org, "--json", "number,title", "--limit", "50"])
            .contains(&title)
    });

    // `--state closed` is a server-side filter, and the pull request is open, so an empty answer
    // here is the evidence that the parameter travelled rather than being dropped.
    assert!(
        titles(&[
            "search",
            "prs",
            "--owner",
            &org,
            "--state",
            "closed",
            "--json",
            "number,title",
            "--limit",
            "50"
        ])
        .is_empty(),
        "--state closed returned an open pull request, so the filter never reached the server"
    );
    // `search issues` over the same owner must not return it either: one endpoint, two `type`s.
    assert!(
        !titles(&["search", "issues", "--owner", &org, "--json", "number,title", "--limit", "50"])
            .contains(&title),
        "a pull request came back from `search issues`, so `type` did not reach the server"
    );

    let _ = inst.api("DELETE", &format!("repos/{slug}"), None);
    let _ = inst.api("DELETE", &format!("orgs/{org}"), None);
}

// ------------------------------------------------------------------------------- run runners

/// `run runners` answers "what could possibly pick up this repository's jobs", and the finding
/// that makes it testable without a runner process is that registration is an API call:
/// `POST /repos/{owner}/{repo}/actions/runners` returns an id and nothing has to connect.
///
/// The empty case matters as much as the populated one. With no runner visible, every job this
/// repository starts waits forever, and a listing that merely printed nothing would leave a user
/// staring at a `waiting` status with no explanation — so the note is asserted too.
#[test]
fn a_registered_runner_is_visible_to_the_repository_until_it_is_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["run runners"], hits: ["registerRepoRunner", "getRepoRunners"]);

    let repo = TestRepo::create(inst, "runners");

    // Empty first: this is the state a user hits before they have set anything up.
    let empty = inst.fjo_env(
        Path::new("."),
        &[("FJO_FORCE_TTY", "100")],
        ["run", "runners", "-R", &repo.slug()],
    );
    empty.assert_ok("fjo run runners with no runners");
    empty.assert_says("no runner is visible here");
    empty.assert_says("fjo runner create NAME");

    let name = inst.unique_repo_name("repo-runner");
    let (code, body) =
        repo.api("POST", "actions/runners", Some(&format!(r#"{{"name":"{name}"}}"#)));
    assert!((200..300).contains(&code), "could not register a runner: HTTP {code}: {body}");
    let registered: serde_json::Value = serde_json::from_str(&body).expect("a runner");
    let id = registered["id"].as_i64().expect("the new runner's id");

    let listed = inst.fjo(["run", "runners", "-R", &repo.slug(), "--json", "id,name,status"]);
    listed.assert_ok("fjo run runners");
    let rows = listed.json();
    let mine = rows
        .as_array()
        .expect("an array of runners")
        .iter()
        .find(|r| r["id"].as_i64() == Some(id))
        .unwrap_or_else(|| panic!("runner {id} is missing from the listing: {}", listed.stdout));
    assert_eq!(mine["name"].as_str(), Some(name.as_str()), "the id names a different runner");

    // `--owned-only` drops the inherited ones; this runner is registered directly against the
    // repository, so it must survive that narrowing — and the note must not fire.
    let owned = inst.fjo_env(
        Path::new("."),
        &[("FJO_FORCE_TTY", "100")],
        ["run", "runners", "-R", &repo.slug(), "--owned-only"],
    );
    owned.assert_ok("fjo run runners --owned-only");
    assert!(
        owned.stdout.contains(&name),
        "a runner registered against this repository is not inherited and must survive \
         --owned-only:\n{}",
        owned.stdout
    );
    assert!(
        !owned.stderr.contains("no runner is visible here"),
        "the empty-list note fired for a non-empty list:\n{}",
        owned.stderr
    );

    let (code, body) = repo.api("DELETE", &format!("actions/runners/{id}"), None);
    assert!((200..300).contains(&code), "could not delete runner {id}: HTTP {code}: {body}");
    let gone = inst.fjo(["run", "runners", "-R", &repo.slug(), "--json", "id"]);
    gone.assert_ok("fjo run runners after the runner was deleted");
    assert!(
        !gone.json().as_array().expect("an array").iter().any(|r| r["id"].as_i64() == Some(id)),
        "a deleted runner is still listed: {}",
        gone.stdout
    );
}

// ------------------------------------------------------------------ help, schema and man pages

/// The three commands about fjo itself, run where a user runs them: from the real binary, with a
/// real instance configured (which they must not need, or touch).
///
/// `fjo schema` is checked against the command it describes: the fields it claims for
/// `issue list` are the ones `fjo issue list --json` really returns from this server.
#[test]
fn help_schema_and_man_describe_the_commands_the_binary_really_has() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["schema", "man"]);
    let repo = TestRepo::create_initialized(inst, "schema");
    let (code, _) = repo.api("POST", "issues", Some(r#"{"title":"described"}"#));
    assert_eq!(code, 201);

    let topic = inst.fjo(["help", "exit-codes"]);
    topic.assert_ok("fjo help exit-codes");
    topic.assert_says("130");
    inst.fjo(["help", "issue", "list"]).assert_ok("fjo help issue list").assert_says("--state");
    inst.fjo(["help", "nosuchtopic"]).assert_code(2, "an unknown help topic");

    let schema = inst.fjo(["schema", "issue", "list"]);
    schema.assert_ok("fjo schema issue list");
    let doc = schema.json();
    let names: Vec<String> = doc["commands"][0]["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .filter_map(|f| f["name"].as_str().map(str::to_owned))
        .collect();
    let listed = inst.fjo(["issue", "list", "-R", &repo.slug(), "--json", &names.join(",")]);
    listed.assert_ok("fjo issue list --json <every field fjo schema names>");
    let issue = &listed.json()[0];
    for name in &names {
        assert!(
            issue.get(name).is_some(),
            "fjo schema names {name}, which the server did not return"
        );
    }

    let page = inst.fjo(["man", "issue", "list"]);
    page.assert_ok("fjo man issue list");
    page.assert_says(".TH fjo-issue-list 1");
    let dir = Scratch::new("man");
    inst.fjo(["man", "--dir", &dir.path().to_string_lossy()]).assert_ok("fjo man --dir");
    for page in ["fjo.1", "fjo-issue-list.1", "fjo-schema.1"] {
        assert!(dir.path().join(page).exists(), "fjo man --dir did not write {page}");
    }
}
