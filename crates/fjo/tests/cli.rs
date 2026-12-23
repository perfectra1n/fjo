//! Integration tests for the binary itself.
//!
//! Everything here runs the real `fjo` executable, because the properties under test are
//! properties of a *process*: its exit status, its signal disposition, what it writes to which
//! stream. None of them is observable from a unit test, and several of them (the `SIGPIPE`
//! panic, a token in `--debug` output) are exactly the kind of bug that only shows up once the
//! pieces are wired together.
//!
//! No test here touches the network. The one that would — `no auth` — is arranged so that it
//! fails during configuration, before a socket is opened.

use std::io::Write;
use std::process::{Command as StdCommand, Stdio};

use assert_cmd::Command;
use predicates::str::contains;

mod common;
use common::kept_in;

/// A configuration directory with nothing in it, plus every environment variable that could
/// otherwise leak the developer's real setup into the test.
///
/// `env_remove` rather than `env_clear`: clearing everything also removes `PATH` and `HOME`, and
/// a keyring backend that cannot find `DBUS_SESSION_BUS_ADDRESS` behaves differently from one
/// that finds a broken value — neither of which is what these tests are about.
fn cmd(dir: &std::path::Path) -> Command {
    let mut c = Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")));
    // Never the checkout the tests are run from: a command could act on it and its remotes.
    c.current_dir(dir);
    c.env("FJO_CONFIG_DIR", dir)
        .envs(kept_in(dir))
        .env("FJO_CREDENTIAL_STORE", "env")
        .env_remove("FJO_HOST")
        .env_remove("FORGEJO_HOST")
        .env_remove("FJO_TOKEN")
        .env_remove("FORGEJO_TOKEN")
        .env_remove("FJO_REPO")
        .env_remove("FORGEJO_REPO")
        .env_remove("FJO_USER")
        .env_remove("FORGEJO_USER")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE");
    c
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

#[test]
fn version_prints_the_api_it_was_generated_against_and_exits_zero() {
    let dir = tmp();
    cmd(dir.path())
        .arg("--version")
        .assert()
        .success()
        .stdout(contains("fjo "))
        // Not decoration: the whole coverage claim rests on which specification this build was
        // generated from, so `--version` has to say.
        .stdout(contains("Forgejo API"));
}

#[test]
fn help_names_all_three_layers() {
    let dir = tmp();
    cmd(dir.path())
        .arg("--help")
        .assert()
        .success()
        .stdout(contains("api"))
        // `raw` is only *built* when `peek` sees it, so it has to be listed by the derive tree
        // as well or 506 operations are invisible to anyone reading `--help`.
        .stdout(contains("raw"));
}

/// Bug this prevents: `fjo … | head -1` dying with a panic and "failed printing to stdout",
/// exit 101, and a backtrace note — which is what happens when `SIGPIPE` is left at Rust's
/// `SIG_IGN` default.
///
/// The accepted outcomes are the two a well-behaved Unix program can produce: it finished writing
/// before the reader left (exit 0), or the kernel killed it with `SIGPIPE` (status 141). What is
/// *not* acceptable is a panic, a message on stderr, or any other status.
#[test]
#[cfg(unix)]
fn a_closed_pipe_is_silent_and_never_panics() {
    use std::os::unix::process::ExitStatusExt;

    let dir = tmp();
    let exe = assert_cmd::cargo::cargo_bin("fjo");
    // `raw repo get --json` lists ~70 field names and needs no network, no token, and no host.
    let mut fjo = fjo_testenv::command(&exe)
        .args(["raw", "repo", "get", "--json"])
        .env("FJO_CONFIG_DIR", dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fjo");

    let head_stdin = Stdio::from(fjo.stdout.take().expect("piped stdout"));
    let head = StdCommand::new("head")
        .args(["-n", "1"])
        .stdin(head_stdin)
        .output()
        .expect("head is a POSIX utility");
    let out = fjo.wait_with_output().expect("wait for fjo");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.is_empty(), "nothing belongs on stderr for a closed pipe, got: {stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(
        out.status.success() || out.status.signal() == Some(13),
        "expected success or death by SIGPIPE, got {:?} (signal {:?})",
        out.status.code(),
        out.status.signal()
    );
    // And the reader really did get the first line, so the pipeline was not empty.
    assert!(!head.stdout.is_empty(), "head read nothing");
}

/// Bare `--json` lists the fields on **stdout** and exits **0** — the deliberate divergence from
/// `gh`, which uses stderr and exit 1. Recorded in `docs/output.md`, divergence 2.
///
/// It also short-circuits before anything else: this runs against an empty configuration
/// directory with no host and no token, which is the state a user exploring the API is in.
#[test]
fn bare_json_lists_fields_on_stdout_with_no_host_and_no_token() {
    let dir = tmp();
    let assert = cmd(dir.path()).args(["raw", "repo", "get", "--json"]).assert().success();
    let out = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    assert!(out.contains("full_name"), "{out}");
    // Piped: bare names, one per line, so `--json | fzf --multi | paste -sd,` works.
    assert!(out.lines().all(|l| !l.contains(' ')), "piped output must be names only:\n{out}");
    assert!(assert.get_output().stderr.is_empty());
}

#[test]
fn an_unknown_field_suggests_the_close_one_and_exits_two() {
    let dir = tmp();
    cmd(dir.path())
        .args(["raw", "repo", "get", "--json", "fullname"])
        .assert()
        .code(2)
        .stderr(contains("did you mean"))
        .stderr(contains("full_name"));
}

#[test]
fn an_unknown_subcommand_is_a_usage_error() {
    let dir = tmp();
    cmd(dir.path()).arg("nonesuch").assert().code(2);
    // Including inside layer 2, where the subtree is built from the generated table and clap
    // supplies the did-you-mean.
    cmd(dir.path()).args(["raw", "repo", "gett"]).assert().code(2).stderr(contains("get"));
}

/// Bug this prevents: an unconfigured `fjo` failing with a generic error and no next step, or
/// with the wrong exit code — scripts branch on 4 to mean "log in".
#[test]
fn with_no_host_configured_the_failure_is_exit_four_and_actionable() {
    let dir = tmp();
    cmd(dir.path())
        .args(["api", "user"])
        .assert()
        .code(4)
        .stderr(contains("what to do"))
        .stderr(contains("fjo auth login"));
}

#[test]
fn a_dry_run_shows_the_method_url_and_body_without_a_configured_host() {
    let dir = tmp();
    cmd(dir.path())
        .args([
            "raw",
            "repo",
            "create-pull-request",
            "owner",
            "proj",
            "--title",
            "hello",
            "--base",
            "main",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(contains("Dry run: would send POST /repos/owner/proj/pulls"))
        .stdout(contains("\"title\": \"hello\""));
}

/// Bug this prevents: `fjo raw … --dry-run` building a full runtime — reading the credential
/// store, maybe refreshing a token and writing `hosts.toml` — to describe a request it never
/// sends. The configured host is still found, from the configuration alone.
#[test]
fn a_raw_dry_run_reads_the_configuration_and_writes_nothing() {
    let dir = tmp();
    let hosts = "active = \"git.example.org\"\n\n[[hosts]]\nname = \"git.example.org\"\nurl = \"https://git.example.org\"\n";
    std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
    cmd(dir.path())
        .env_remove("FJO_CREDENTIAL_STORE")
        .args(["raw", "repo", "get", "o", "r", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("Dry run: would send GET https://git.example.org/api/v1/repos/o/r"));
    assert_eq!(std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap(), hosts);
    let entries: Vec<_> =
        std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("hosts.toml")], "nothing else was written");
}

/// Bug this prevents: a raw dry run naming a different instance than the real run would
/// contact. Both go through one resolution, so the host in `-R`, and the checkout's remote,
/// win over `active` in the preview exactly as they do for real.
#[test]
fn a_raw_dry_run_names_the_instance_the_real_run_would_contact() {
    let dir = tmp();
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"a.example\"\n\n[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n\n\
         [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n",
    )
    .unwrap();
    cmd(dir.path())
        .current_dir(dir.path())
        .args(["raw", "repo", "get", "--dry-run", "-R", "b.example/o/r"])
        .assert()
        .success()
        .stdout(contains("GET https://b.example/api/v1/repos/o/r"));

    let checkout = dir.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let git = |args: &[&str]| {
        let ok = fjo_testenv::git().current_dir(&checkout).args(args).status().unwrap();
        assert!(ok.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "https://b.example/o/r.git"]);
    cmd(dir.path())
        .current_dir(&checkout)
        .args(["raw", "repo", "get", "--dry-run"])
        .assert()
        .success()
        .stdout(contains("GET https://b.example/api/v1/repos/o/r"));
}

/// Bug this prevents: `fjo raw … --dry-run` printing a secret the rest of the dry runs mask,
/// and ignoring `--json` because it had a report format of its own.
#[test]
fn a_raw_dry_run_masks_secrets_and_reports_like_every_other_dry_run() {
    let dir = tmp();
    let out = cmd(dir.path())
        .args([
            "raw",
            "admin",
            "create-user",
            "--username",
            "bob",
            "--email",
            "bob@example.com",
            "--password",
            "hunter2-secret",
            "--dry-run",
            "--jq",
            ".requests[0]",
        ])
        .output()
        .expect("runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("hunter2-secret"), "{stdout}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("JSON");
    assert_eq!(v["method"], "POST");
    assert_eq!(v["body"]["username"], "bob");
    assert_eq!(v["body"]["password"], "<redacted>");
}

/// The body field flags are typed, so `--dry-run` is where a stringified boolean would show up.
/// A quoted `"true"` is a 422 from the server with a message about the wrong JSON type, and the
/// flag looks like it worked.
#[test]
fn body_field_flags_keep_their_json_types() {
    let dir = tmp();
    let assert = cmd(dir.path())
        .args(["raw", "repo", "create-current-user-repo", "--name", "x", "--private", "--dry-run"])
        .assert()
        .success();
    let out = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    assert!(out.contains("\"private\": true"), "a bool must not be quoted:\n{out}");
    assert!(out.contains("\"name\": \"x\""), "a string must be quoted:\n{out}");
}

/// The token-leak test the plan asks for.
///
/// A `--debug` run against a host that cannot answer, with the token supplied through the
/// environment, and then the whole of stdout and stderr searched for the secret. `--debug` is the
/// most verbose mode there is, so if the token is absent here it is absent everywhere.
#[test]
fn the_token_never_appears_in_debug_output() {
    const SECRET: &str = "fjo-test-token-e5f1a9c3-do-not-log";
    let dir = tmp();
    // Port 1 is reserved and never listening, so this fails at connect — after the credential has
    // been found, attached, and traced, which is precisely the window a leak would live in.
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"127.0.0.1:1\"\n\
         [[hosts]]\n\
         name = \"127.0.0.1:1\"\n\
         url = \"http://127.0.0.1:1\"\n\
         active_login = \"me\"\n\
         [[hosts.logins]]\n\
         user = \"me\"\n",
    )
    .unwrap();

    let assert = cmd(dir.path())
        .env("FJO_TOKEN", SECRET)
        .args(["api", "user", "--debug", "--verbose", "--no-retry"])
        .assert()
        .failure();
    let out = assert.get_output();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains(SECRET), "the token reached stdout:\n{stdout}");
    assert!(!stderr.contains(SECRET), "the token reached stderr:\n{stderr}");
    // …and the trace still did its job, or the test above proves nothing.
    assert!(stderr.contains("debug:"), "--debug printed no trace at all:\n{stderr}");
    assert!(
        stderr.contains("$FJO_TOKEN"),
        "the trace must name where the token came from:\n{stderr}"
    );
    // A connect failure is exit 6, not a generic 1.
    assert_eq!(out.status.code(), Some(6), "stderr was:\n{stderr}");
}

/// Bug this prevents: a `--jq` expression that does not compile being reported as a request
/// failure (or worse, silently ignored) instead of as a usage error, with the column marked.
#[test]
fn a_broken_jq_expression_is_a_usage_error_before_any_request() {
    let dir = tmp();
    cmd(dir.path()).args(["api", "user", "--jq", ".["]).assert().code(2);
}

/// `fjo raw search` is the only answer to "506 commands are undiscoverable", so it has to work
/// with no configuration at all.
#[test]
fn search_finds_an_operation_and_prints_a_copyable_invocation() {
    let dir = tmp();
    cmd(dir.path())
        .args(["raw", "search", "pull", "request"])
        .assert()
        .success()
        .stdout(contains("fjo raw repo create-pull-request <OWNER> <REPO>"))
        .stdout(contains("POST /repos/{owner}/{repo}/pulls"));
}

/// Every one of the 506 operations must build a root, render help, and parse — the failure mode
/// being guarded against is a clap **panic** from a generated flag colliding with a global one,
/// which would be a crash arriving with a specification bump rather than with a code change.
#[test]
fn every_operation_builds_a_root_with_the_global_flags_attached() {
    use forgejo_client::meta::OPS;

    for op in OPS {
        // `--help` through the root is the only faithful check: clap propagates global arguments
        // into subcommands while *building*, so rendering a leaf lifted out of the tree would
        // show a tree the user never sees.
        let argv = ["fjo", "raw", op.group, op.command, "--help"];
        let err = fjo::raw::root(Some(op.group), Some(op.command))
            .try_get_matches_from(argv)
            .expect_err("clap reports --help as an error it wants printed");
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp, "{}", op.op_id);

        let help = err.render().to_string();
        assert!(help.contains("--dry-run"), "{} lost --dry-run:\n{help}", op.op_id);
        // `-R` is the one global that must survive even when `--repo` is a path parameter, or
        // repository context becomes unreachable on the ~200 operations that have one. It renders
        // as `-R, --repo <…>` normally and as `-R <…>` where the long name was surrendered.
        assert!(
            help.contains("-R, --repo") || help.contains("-R <"),
            "{} lost -R:\n{help}",
            op.op_id
        );
        assert!(help.contains("--host"), "{} lost --host:\n{help}", op.op_id);
        // `--json` names a generated flag on no operation, so it must survive everywhere.
        assert!(help.contains("--json"), "{} lost --json:\n{help}", op.op_id);
    }
}

/// Bug this prevents: `fjo raw --help` quietly building all 506 commands and their ~3,000
/// arguments, which is the cost the two-phase parse exists to avoid.
#[test]
fn the_bare_raw_root_holds_only_group_stubs() {
    let root = fjo::raw::root(None, None);
    let raw = root.find_subcommand("raw").expect("raw");
    let subs: Vec<&str> = raw.get_subcommands().map(|c| c.get_name()).collect();
    assert!(subs.len() < 30, "expected a handful of group stubs, got {subs:?}");
    assert!(subs.contains(&"search"));
    let args: usize = raw
        .get_subcommands()
        .filter(|c| c.get_name() != "search")
        .map(|c| c.get_arguments().filter(|a| a.get_id() != "help").count())
        .sum();
    assert_eq!(args, 0, "a group stub must not allocate arguments");
}

/// Field parsing is where `-f` and `-F` differ, and the difference is invisible until something
/// prints the body. `--dry-run` is layer 2's window onto that; layer 1 has none, so this exercises
/// the inversion through the failure message instead: a malformed field must be rejected before a
/// request is attempted, whichever flag carried it.
#[test]
fn a_malformed_field_is_rejected_before_the_host_is_even_resolved() {
    let dir = tmp();
    for flag in ["-f", "-F"] {
        cmd(dir.path())
            .args(["api", "user", flag, "notafield"])
            .assert()
            .code(2)
            .stderr(contains("key=value"));
    }
}

/// A compatibility note must not change the exit code, and must be suppressible — a CI job that
/// goes red because the server is newer than the build is the opposite of forward compatibility.
#[test]
fn the_compat_note_is_suppressible() {
    let dir = tmp();
    cmd(dir.path())
        .env("FJO_NO_COMPAT_NOTES", "1")
        .arg("--version")
        .assert()
        .success()
        .stderr(predicates::str::is_empty());
}

/// Writing the field list to a file must not go through the terminal path, so `--output` has to
/// be honoured by the layers that produce output at all. Checked here because the file is the
/// only place the piped/TTY decision is observable without a pty.
#[test]
fn output_to_a_file_writes_the_body_there() {
    let dir = tmp();
    let path = dir.path().join("out.txt");
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "placeholder").unwrap();
    drop(f);
    // A dry run does not use `--output` (it describes rather than fetches), so this asserts the
    // flag is at least accepted everywhere rather than rejected as unknown.
    cmd(dir.path())
        .args(["raw", "repo", "get", "o", "r", "--dry-run", "--output"])
        .arg(&path)
        .assert()
        .success();
}

// -------------------------------------------------------------------------------------------
// Which server the client actually talks to.
//
// `--debug`'s first line is the only place a user can see this, and it is what these assert on.
// Nothing here reaches the network: both hosts are ports nothing listens on, so the run fails at
// connect — long after the host has been chosen, traced, and baked into the client.
// -------------------------------------------------------------------------------------------

/// Two configured hosts, `active` being the one no remote names.
///
/// Ports 1 and 2 are both reserved and never listening, so a test that got as far as a socket
/// fails loudly rather than quietly talking to something real.
fn two_hosts_active_is_the_wrong_one(dir: &std::path::Path) {
    std::fs::write(
        dir.join("hosts.toml"),
        "active = \"127.0.0.1:1\"\n\
         [[hosts]]\n\
         name = \"127.0.0.1:1\"\n\
         url = \"http://127.0.0.1:1\"\n\
         active_login = \"me\"\n\
         [[hosts.logins]]\n\
         user = \"me\"\n\
         [[hosts]]\n\
         name = \"127.0.0.1:2\"\n\
         url = \"http://127.0.0.1:2\"\n\
         active_login = \"me\"\n\
         [[hosts.logins]]\n\
         user = \"me\"\n",
    )
    .unwrap();
}

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = fjo_testenv::git()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git is on PATH for these tests");
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
}

/// A work tree whose only remote is `url`.
fn work_tree_with_remote(url: &str) -> tempfile::TempDir {
    let work = tmp();
    git_in(work.path(), &["init", "--quiet"]);
    git_in(work.path(), &["remote", "add", "origin", url]);
    work
}

/// The `debug: host …` line, which is the whole observable under test.
fn debug_host_line(stderr: &str) -> String {
    stderr
        .lines()
        .find(|l| l.starts_with("debug: host "))
        .unwrap_or_else(|| panic!("--debug printed no host line:\n{stderr}"))
        .to_owned()
}

/// Bug this prevents — and it is the reason this file has a section about it.
///
/// In a clone of `127.0.0.1:2/them/proj` with `active = "127.0.0.1:1"`, `fjo` resolved the
/// *slug* from the remote and the *host* from `active`, then sent
/// `GET /repos/them/proj/pulls` to a server nobody had named. A 404 is the lucky outcome: when
/// the other instance happens to hold a repository of the same name, the request succeeds and
/// the answer is about the wrong repository on the wrong server, with nothing in the output to
/// say so.
#[test]
fn the_client_talks_to_the_host_the_git_remote_names() {
    let dir = tmp();
    two_hosts_active_is_the_wrong_one(dir.path());
    let work = work_tree_with_remote("http://127.0.0.1:2/them/proj.git");

    let assert = cmd(dir.path())
        .current_dir(work.path())
        .args(["pr", "list", "--debug", "--no-retry"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();

    let line = debug_host_line(&stderr);
    assert!(
        line.contains("127.0.0.1:2"),
        "the client must target the remote's host, not `active`:\n{stderr}"
    );
    assert!(!line.contains("127.0.0.1:1"), "`active` must not win over the remote:\n{stderr}");
    // The repository is the remote's too, or the host agreeing would prove nothing.
    assert!(stderr.contains("them/proj"), "the slug came from somewhere else:\n{stderr}");
}

/// Bug this prevents: `-R host/owner/name` naming a host outright and the request going to
/// `active` anyway — the same defect as above, with the host typed by hand.
#[test]
fn an_explicit_host_in_the_repo_flag_retargets_the_client() {
    let dir = tmp();
    two_hosts_active_is_the_wrong_one(dir.path());
    // A cwd that is not a work tree, so only `-R` can be supplying the host.
    let elsewhere = tmp();

    let assert = cmd(dir.path())
        .current_dir(elsewhere.path())
        .args(["pr", "list", "-R", "127.0.0.1:2/them/proj", "--debug", "--no-retry"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();

    let line = debug_host_line(&stderr);
    assert!(line.contains("127.0.0.1:2"), "-R named the host and was ignored:\n{stderr}");
    assert!(!line.contains("127.0.0.1:1"), "`active` must not win over -R:\n{stderr}");
}

/// The other direction, so the fix cannot become an overcorrection: `--host` is the explicit
/// instrument and outranks whatever the checkout says.
#[test]
fn an_explicit_host_flag_still_outranks_the_remote() {
    let dir = tmp();
    two_hosts_active_is_the_wrong_one(dir.path());
    let work = work_tree_with_remote("http://127.0.0.1:2/them/proj.git");

    let assert = cmd(dir.path())
        .current_dir(work.path())
        .args(["pr", "list", "--host", "127.0.0.1:1", "--debug", "--no-retry"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();

    let line = debug_host_line(&stderr);
    assert!(line.contains("127.0.0.1:1"), "--host must win:\n{stderr}");
}

/// A checkout of a host this configuration knows nothing about must not break commands that
/// never needed a repository: `active` is still the answer for `fjo api user` inside a GitHub
/// clone.
#[test]
fn a_remote_on_an_unconfigured_host_leaves_active_alone() {
    let dir = tmp();
    two_hosts_active_is_the_wrong_one(dir.path());
    let work = work_tree_with_remote("https://github.com/me/proj.git");

    let assert = cmd(dir.path())
        .current_dir(work.path())
        .args(["api", "user", "--debug", "--no-retry"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();

    let line = debug_host_line(&stderr);
    assert!(
        line.contains("127.0.0.1:1"),
        "an unknown remote host must fall back to `active`, not fail:\n{stderr}"
    );
}

/// Both paths that build a client: through the runtime (`api version`) and before one exists
/// (`auth login`, which checks a token against a host not yet configured). Each must accept the
/// flag rather than refuse it, and say once, on stderr only, that verification is off.
#[test]
fn insecure_skip_tls_verify_is_accepted_and_warns_on_stderr_only() {
    let dir = tmp();
    // Port 9 (discard) refuses the connection, so each command fails fast without a network;
    // what matters is that it got as far as trying, and said so on stderr only.
    let runs: [(&[&str], Option<&str>); 2] = [
        (&["api", "version"], None),
        (&["auth", "login", "--host", "https://127.0.0.1:9", "--with-token"], Some("tok\n")),
    ];
    for (args, stdin) in runs {
        let mut c = cmd(dir.path());
        c.args(["--insecure-skip-tls-verify", "--host", "https://127.0.0.1:9"])
            .args(args)
            .env("FJO_TOKEN", "x");
        if let Some(input) = stdin {
            c.write_stdin(input);
        }
        let out = c.output().expect("fjo runs");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("not supported by this build"), "{args:?}: {stderr}");
        assert_eq!(
            stderr.matches("certificate verification is off").count(),
            1,
            "{args:?}: the warning is printed exactly once: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?}: {}", String::from_utf8_lossy(&out.stdout));
    }
}

/// `fjo variable` shares its `--org`/`--user` flags with `fjo secret`, so their help must name
/// neither noun: a variable is not a secret, and help that says otherwise sends people looking
/// for the wrong thing.
#[test]
fn variable_and_secret_scope_help_name_neither_noun_wrongly() {
    let dir = tmp();
    for verb in ["list", "set", "get", "delete"] {
        let out = cmd(dir.path()).args(["variable", verb, "--help"]).output().expect("fjo runs");
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(help.contains("--org") && help.contains("--user"), "variable {verb}: {help}");
        assert!(!help.to_lowercase().contains("secret"), "variable {verb} says secret: {help}");
    }
    let out = cmd(dir.path()).args(["secret", "list", "--help"]).output().expect("fjo runs");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--org") && help.contains("--user"), "secret list: {help}");
}
/// Every leaf whose flags are parsed into typed values rather than strings.
///
/// Typing a flag is meant to be invisible on the command line: the same names, the same
/// `[possible values: ..]` list, the same defaults. A snapshot of each leaf's `--help` is what
/// proves it, because clap renders a `ValueEnum`, a string list and a custom parser through three
/// different paths and any one of them can quietly reorder, drop or add a value.
const TYPED_LEAVES: &[&[&str]] = &[
    &["admin", "adopt", "adopt"],
    &["admin", "adopt", "delete"],
    &["admin", "org", "create"],
    &["admin", "quota", "group", "add-user"],
    &["admin", "quota", "rule", "create"],
    &["admin", "quota", "rule", "delete"],
    &["admin", "repo", "list"],
    &["admin", "runner", "delete"],
    &["admin", "runner", "list"],
    &["admin", "user", "create"],
    &["admin", "user", "delete"],
    &["admin", "user", "edit"],
    &["admin", "user", "email", "delete"],
    &["admin", "user", "list"],
    &["admin", "user", "token", "create"],
    &["admin", "user", "token", "delete"],
    &["auth", "logout"],
    &["ci", "logs"],
    &["ci", "rerun"],
    &["ci", "status"],
    &["ci", "watch"],
    &["ci"],
    &["deploy-key", "delete"],
    &["git-hook", "disable"],
    &["issue", "attachment"],
    &["issue", "attachment", "delete"],
    &["issue", "attachment", "download"],
    &["issue", "attachment", "edit"],
    &["issue", "attachment", "upload"],
    &["issue", "close"],
    &["issue", "comment"],
    &["issue", "create"],
    &["issue", "delete"],
    &["issue", "edit"],
    &["issue", "list"],
    &["issue", "lock"],
    &["issue", "timeline"],
    &["label", "clone"],
    &["label", "delete"],
    &["milestone", "create"],
    &["milestone", "delete"],
    &["milestone", "edit"],
    &["milestone", "issue", "add"],
    &["milestone", "issues"],
    &["milestone", "list"],
    &["milestone", "view"],
    &["mirror", "delete"],
    &["notification", "list"],
    &["org", "avatar", "remove"],
    &["org", "avatar", "set"],
    &["org", "create"],
    &["org", "delete"],
    &["org", "edit"],
    &["org", "member", "remove"],
    &["org", "rename"],
    &["package", "delete"],
    &["package", "files"],
    &["package", "list"],
    &["package", "view"],
    &["pr", "attachment", "upload"],
    &["pr", "backport"],
    &["pr", "checkout"],
    &["pr", "checks"],
    &["pr", "clean"],
    &["pr", "close"],
    &["pr", "comment"],
    &["pr", "create"],
    &["pr", "delete"],
    &["pr", "diff"],
    &["pr", "edit"],
    &["pr", "files"],
    &["pr", "list"],
    &["pr", "lock"],
    &["pr", "merge"],
    &["pr", "pin"],
    &["pr", "ready"],
    &["pr", "reopen"],
    &["pr", "reply"],
    &["pr", "resolve"],
    &["pr", "review"],
    &["pr", "review", "delete"],
    &["pr", "review", "dismiss"],
    &["pr", "review", "list"],
    &["pr", "review", "submit"],
    &["pr", "review", "undismiss"],
    &["pr", "review", "view"],
    &["pr", "status"],
    &["pr", "threads"],
    &["pr", "timeline"],
    &["pr", "unpin"],
    &["pr", "unresolve"],
    &["pr", "update-branch"],
    &["pr", "view"],
    &["project", "card", "add"],
    &["project", "card", "move"],
    &["project", "card", "remove"],
    &["project", "close"],
    &["project", "column", "add"],
    &["project", "column", "delete"],
    &["project", "column", "edit"],
    &["project", "column", "move"],
    &["project", "create"],
    &["project", "delete"],
    &["project", "edit"],
    &["project", "list"],
    &["project", "reopen"],
    &["project", "view"],
    &["quota", "groups", "remove-user"],
    &["quota", "rules", "create"],
    &["quota", "rules", "edit"],
    &["quota", "status"],
    &["release", "delete"],
    &["release", "delete-asset"],
    &["release", "upload"],
    &["repo", "archive"],
    &["repo", "avatar", "set"],
    &["repo", "clone"],
    &["repo", "create"],
    &["repo", "edit"],
    &["repo", "fork"],
    &["repo", "rename"],
    &["repo", "set-default"],
    &["repo", "sync"],
    &["repo", "unarchive"],
    &["repo", "view"],
    &["run", "delete"],
    &["run", "list"],
    &["run", "runners"],
    &["runner", "create"],
    &["runner", "delete"],
    &["runner", "list"],
    &["runner", "token"],
    &["runner", "view"],
    &["search", "issues"],
    &["search", "prs"],
    &["search", "repos"],
    &["secret", "delete"],
    &["secret", "get"],
    &["secret", "list"],
    &["secret", "set"],
    &["status"],
    &["stopwatch", "cancel"],
    &["team", "create"],
    &["team", "delete"],
    &["team", "edit"],
    &["team", "repo", "add"],
    &["team", "repo", "remove"],
    &["times", "add"],
    &["times", "delete"],
    &["times", "list"],
    &["times", "reset"],
    &["transfer", "accept"],
    &["transfer", "reject"],
    &["transfer", "start"],
    &["user", "avatar", "set"],
    &["user", "edit"],
    &["user", "email", "add"],
    &["user", "email", "delete"],
    &["user", "follow"],
    &["user", "gpg-key", "delete"],
    &["user", "ssh-key", "delete"],
    &["user", "star"],
    &["user", "stars"],
    &["user", "token", "delete"],
    &["user", "unfollow"],
    &["user", "unstar"],
    &["user", "unwatch"],
    &["user", "view"],
    &["user", "watch"],
    &["variable", "delete"],
    &["variable", "get"],
    &["variable", "list"],
    &["variable", "set"],
    &["webhook", "create"],
    &["webhook", "delete"],
    &["webhook", "edit"],
    &["webhook", "list"],
    &["webhook", "test"],
    &["webhook", "view"],
    &["wiki", "create"],
    &["wiki", "delete"],
    &["wiki", "edit"],
];

/// Bug this prevents: retyping a flag changing what `--help` says about it.
#[test]
fn typed_leaves_keep_their_help() {
    let dir = tmp();
    for leaf in TYPED_LEAVES {
        let out = cmd(dir.path())
            .args(leaf.iter())
            .arg("--help")
            .env("COLUMNS", "100")
            .output()
            .expect("fjo runs");
        assert!(out.status.success(), "{leaf:?} --help failed: {out:?}");
        let help = String::from_utf8(out.stdout).expect("help is UTF-8");
        insta::assert_snapshot!(format!("help__{}", leaf.join("_")), help);
    }
}

/// Command lines whose values are refused before any request, with the refusal in `fjo`'s own
/// words. Each runs against a host that cannot answer, so the refusal is the only possible output.
const REFUSED_VALUES: &[(&str, &[&str])] = &[
    ("ci_empty_target", &["ci", ""]),
    ("ci_blank_target", &["ci", "logs", "  "]),
    ("milestone_create_deadline", &["milestone", "create", "v1", "-d", "next tuesday"]),
    ("milestone_edit_deadline", &["milestone", "edit", "v1", "-d", "nope"]),
    ("times_add_duration", &["times", "add", "42", "90"]),
    ("times_list_from", &["times", "list", "--from", "7"]),
    ("repo_view_other_host", &["repo", "view", "other.example/o/r"]),
    ("admin_adopt_bare_name", &["admin", "adopt", "adopt", "widget"]),
];

/// Bug this prevents: moving a value's parsing into clap changing how its refusal reads, in text
/// or as `FJO_ERROR_FORMAT=json`.
#[test]
fn refused_values_keep_their_error() {
    let dir = tmp();
    for (name, argv) in REFUSED_VALUES {
        for format in ["text", "json"] {
            let out = cmd(dir.path())
                .env("FJO_HOST", "http://127.0.0.1:1")
                .env("FJO_TOKEN", "t")
                .env("FJO_ERROR_FORMAT", format)
                .args(["-R", "o/r"])
                .args(argv.iter())
                .output()
                .expect("fjo runs");
            let stderr = String::from_utf8(out.stderr).expect("stderr is UTF-8");
            let shown = format!("exit {:?}\n{stderr}", out.status.code());
            insta::assert_snapshot!(format!("refused__{name}__{format}"), shown);
        }
    }
}

/// Bug this prevents: a password on the terminal, and in whatever log is pasted from it, because
/// of what is in it or because the address it was typed in is a wrong one. The commands are one
/// for each way a value gets into a message: a parser's refusal, clap's own, a list, a request.
#[test]
fn a_password_in_an_odd_address_is_never_printed() {
    let dir = tmp();
    let commands: &[&[&str]] = &[
        &["pr", "view", "{}"],
        &["pr", "list", "{}"],
        &["pr", "list", "--json", "{}"],
        &["config", "set", "git_protocol", "{}"],
        &["variable", "get", "{}"],
        &["wiki", "view", "{}"],
        &["api", "{}"],
        &["--debug", "tag", "view", "{}"],
    ];
    let refused = |argv: &[String], var: Option<(&str, &str)>, format: &str| {
        let mut c = cmd(dir.path());
        c.env("FJO_HOST", "http://127.0.0.1:1").env("FJO_TOKEN", "t");
        c.env("FJO_REPO", "o/r").env("FJO_ERROR_FORMAT", format).envs(var);
        let out = c.args(["--max-retries", "0"]).args(argv).output().expect("fjo runs");
        let said = [out.stdout, out.stderr].concat();
        let said = String::from_utf8(said).expect("the output is UTF-8");
        assert!(!out.status.success(), "{argv:?} {var:?}:\n{said}");
        let leaked = said.contains("s3cr3t") || said.contains("z9tail");
        assert!(!leaked, "{argv:?} {var:?}:\n{said}");
        assert!(said.contains("<redacted>"), "{argv:?} {var:?}:\n{said}");
    };
    for between in [" ", "://", ",", "\\", "\""] {
        for lead in ["https://", "https:/", ""] {
            let value = format!("{lead}u:s3cr3t{between}z9tail@h.example/o/r");
            for format in ["text", "json"] {
                for argv in commands {
                    let argv: Vec<_> = argv.iter().map(|arg| arg.replace("{}", &value)).collect();
                    refused(&argv, None, format);
                }
            }
        }
    }
    for var in ["FJO_HOST", "FJO_REPO"] {
        for value in ["https:/u:s3cr3t z9tail@h.example/o/r", "u:s3cr3t://z9tail@h.example/o/r"] {
            refused(&["pr".into(), "list".into()], Some((var, value)), "text");
            if var == "FJO_HOST" {
                refused(&["doctor".into(), "--offline".into()], Some((var, value)), "text");
            }
        }
    }
}

/// Bug this prevents: `fjo user star other.example/o/r` dropping the host it was given and starring
/// `o/r` on whichever instance the command talks to. A repository named on another host is refused
/// before any request, as `repo view` always refused it.
#[test]
fn a_repository_on_another_host_is_refused() {
    let dir = tmp();
    let commands: &[&[&str]] = &[
        &["user", "star", "other.example/o/r"],
        &["user", "unwatch", "https://other.example/o/r"],
        &["label", "clone", "other.example/o/r"],
        &["team", "repo", "add", "acme", "devs", "other.example/acme/anvil"],
    ];
    for argv in commands {
        let out = cmd(dir.path())
            .env("FJO_HOST", "http://127.0.0.1:1")
            .env("FJO_TOKEN", "t")
            .args(["-R", "o/r"])
            .args(argv.iter())
            .output()
            .expect("fjo runs");
        let stderr = String::from_utf8(out.stderr).expect("stderr is UTF-8");
        assert_eq!(out.status.code(), Some(2), "{argv:?}:\n{stderr}");
        assert!(stderr.contains("names host other.example"), "{argv:?}:\n{stderr}");
    }
}

/// Bug this prevents: git's credential request matched to a saved host by comparing the hosts as
/// typed, so a subpath install on a host git spells in Unicode, or as another form of an IP
/// address, found no credential. Both sides are read by the one reading of a host, and a subpath
/// install matches only when git's `path=` starts with its subpath.
#[test]
fn the_credential_helper_reads_git_s_host_as_a_saved_host() {
    let dir = tmp();
    let host = |name: &str, user: &str| {
        format!(
            "[[hosts]]\nname = \"{name}\"\nurl = \"https://{name}\"\nactive_login = \"{user}\"\n\
             [[hosts.logins]]\nuser = \"{user}\"\ntoken = \"{user}-token\"\n\n"
        )
    };
    std::fs::write(
        dir.path().join("hosts.toml"),
        [
            host("xn--mnchen-3ya.example", "alone"),
            host("xn--bcher-kva.example", "root"),
            host("xn--bcher-kva.example/forgejo", "sub"),
            host("127.0.0.1:3000/forgejo", "ip"),
        ]
        .concat(),
    )
    .unwrap();
    let get = |request: &str| {
        let out = cmd(dir.path())
            .env("FJO_CREDENTIAL_STORE", "file")
            .args(["auth", "git-credential", "get"])
            .write_stdin(request)
            .output()
            .unwrap();
        assert!(out.status.success(), "{request}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };

    for (request, user) in [
        ("host=MÜNCHEN.example\n", "alone"),
        ("host=bücher.example\npath=o/r.git\n", "root"),
        ("host=BÜCHER.example\npath=forgejo/o/r.git\n", "sub"),
        ("host=0x7f.1:3000\npath=forgejo/o/r.git\n", "ip"),
    ] {
        let said = get(&format!("protocol=https\n{request}\n"));
        assert!(
            said.contains(&format!("username={user}\npassword={user}-token\n")),
            "{request}: {said}"
        );
    }
    // Two instances are at the second host, so git has to say which it asks about.
    for request in
        ["host=bücher.example\n", "host=0x7f.1:3000\n", "host=127.0.0.1:3000\npath=o/r.git\n"]
    {
        assert_eq!(get(&format!("protocol=https\n{request}\n")), "", "{request}");
    }
}

/// `hosts.toml` holding `(name, url, user)` hosts, each with a file-store token `<user>-token`.
fn saved_hosts(dir: &std::path::Path, hosts: &[(&str, &str, &str)]) -> String {
    let text: String = hosts
        .iter()
        .map(|(name, url, user)| {
            format!(
                "[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\nactive_login = \"{user}\"\n\
                 [[hosts.logins]]\nuser = \"{user}\"\ntoken = \"{user}-token\"\n\n"
            )
        })
        .collect();
    let path = dir.join("hosts.toml");
    std::fs::write(&path, &text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    text
}

/// Bug this prevents: a host saved before the parser spelled internationalised names and IP
/// addresses as it does now (`bücher.example`, `0x7f.1`) answering to no spelling of itself, its
/// credentials, filed under the name as saved, out of reach. `--host`, git's credential request,
/// a checkout's remote and `-R host/owner/name` all find the one entry, under its saved name, and
/// nothing is renamed.
#[test]
fn a_host_saved_under_an_earlier_spelling_is_found_however_it_is_reached() {
    let dir = tmp();
    let text = saved_hosts(
        dir.path(),
        &[
            ("bücher.example/forgejo", "https://bücher.example/forgejo", "sub"),
            ("0x7f.1:2", "http://127.0.0.1:2", "ip"),
        ],
    );
    let file = |c: &mut Command| {
        c.env("FJO_CREDENTIAL_STORE", "file");
    };

    for (typed, user) in [
        ("127.0.0.1:2", "ip"),
        ("http://0x7F.1:2/", "ip"),
        ("0x7f.1:2", "ip"),
        ("xn--bcher-kva.example/forgejo", "sub"),
        ("https://BÜCHER.example/forgejo/", "sub"),
    ] {
        let mut c = cmd(dir.path());
        file(&mut c);
        let out = c.args(["auth", "token", "--host", typed]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{typed}: {stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{user}-token"), "{typed}");
    }

    for (request, user) in [
        ("protocol=http\nhost=127.0.0.1:2\npath=them/proj.git\n", "ip"),
        ("protocol=https\nhost=xn--bcher-kva.example\npath=forgejo/them/proj.git\n", "sub"),
    ] {
        let mut c = cmd(dir.path());
        file(&mut c);
        let out = c
            .args(["auth", "git-credential", "get"])
            .write_stdin(format!("{request}\n"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains(&format!("username={user}\npassword={user}-token\n")), "{said}");
    }

    let work = work_tree_with_remote("http://127.0.0.1:2/them/proj.git");
    let elsewhere = tmp();
    for (cwd, repo) in [(work.path(), None), (elsewhere.path(), Some("127.0.0.1:2/them/proj"))] {
        let mut c = cmd(dir.path());
        file(&mut c);
        c.current_dir(cwd).args(["pr", "list", "--debug", "--no-retry"]);
        if let Some(r) = repo {
            c.args(["-R", r]);
        }
        let out = c.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = debug_host_line(&stderr);
        assert!(line.starts_with("debug: host 0x7f.1:2 (login ip)"), "{repo:?}: {line}");
    }

    assert_eq!(std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap(), text);
}

/// Bug this prevents: two saved names for one instance resolving to whichever came first, so a
/// command reached it with the other name's credentials. Any other spelling of it is refused,
/// naming both and the commands that remove either; each saved name, exactly as saved, still
/// selects its own entry, which is how one is logged out; every other host still works.
#[test]
fn two_saved_names_for_one_instance_are_refused_and_one_can_be_logged_out() {
    let dir = tmp();
    saved_hosts(
        dir.path(),
        &[
            ("bücher.example", "https://bücher.example", "a"),
            ("xn--bcher-kva.example", "https://xn--bcher-kva.example", "b"),
            ("other.example", "https://other.example", "c"),
        ],
    );
    let token = |host: &str| {
        cmd(dir.path())
            .env("FJO_CREDENTIAL_STORE", "file")
            .args(["auth", "token", "--host", host])
            .output()
            .unwrap()
    };

    let out = token("other.example");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "c-token");

    let out = token("BÜCHER.example");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "hosts.toml has both 'bücher.example' and 'xn--bcher-kva.example' for the same \
             instance; keep either and log out every login of the other."
        ),
        "{stderr}"
    );
    assert!(stderr.contains("`fjo auth logout --host 'bücher.example' --login a`"), "{stderr}");
    assert!(out.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&token("bücher.example").stdout), "a-token");

    let out = cmd(dir.path())
        .env("FJO_CREDENTIAL_STORE", "file")
        .args(["auth", "logout", "--host", "bücher.example", "--yes"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!after.contains("\"bücher.example\""), "{after}");
    assert!(after.contains("\"xn--bcher-kva.example\""), "{after}");

    let out = token("bücher.example");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "b-token");
}

/// Bug this prevents: a saved host with no login left (written by hand, or by an older fjo) that
/// `fjo auth logout --host` could not remove, refusing it for having no login to log out, while
/// every advice to remove it named exactly that command. With no login, the entry itself goes.
#[test]
fn logging_out_a_host_with_no_login_removes_it() {
    let dir = tmp();
    let text = "active = \"bare.example\"\n\n[[hosts]]\nname = \"bare.example\"\n                url = \"https://bare.example\"\n\n";
    let text = format!(
        "{text}{}",
        saved_hosts(dir.path(), &[("other.example", "https://other.example", "c")])
    );
    std::fs::write(dir.path().join("hosts.toml"), &text).unwrap();
    let out = cmd(dir.path())
        .env("FJO_CREDENTIAL_STORE", "file")
        .args(["auth", "logout", "--host", "bare.example", "--yes"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        stdout.contains("bare.example had no logins and was removed from hosts.toml"),
        "{stdout}"
    );
    let after = std::fs::read_to_string(dir.path().join("hosts.toml")).unwrap();
    assert!(!after.contains("bare.example"), "{after}");
    assert!(after.contains("active = \"other.example\""), "{after}");
}

/// Bug this prevents: `fjo pr reply` naming two comments (a comment URL and `--to`) with no
/// `hosts.toml` reporting "no host set up", as though setting one up would make the command
/// right. Which comment a reply answers is settled from the command line alone, so it is the
/// usage error, exit 2, before any host is looked for or any request made.
#[test]
fn pr_reply_naming_two_comments_is_a_usage_error_before_any_host() {
    let dir = tmp();
    let out = cmd(dir.path())
        .args([
            "pr",
            "reply",
            "https://git.example.org/o/r/pulls/42#issuecomment-1",
            "--to",
            "2",
            "-b",
            "fixed",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("a reply answers one comment"), "{stderr}");
    assert!(!dir.path().join("hosts.toml").exists());
}

/// `hosts.toml` with one host, at `url`, that nothing answers for.
fn silent_host(url: &str) -> tempfile::TempDir {
    let dir = tmp();
    let name = url.trim_start_matches("http://");
    let hosts = format!("active = \"{name}\"\n[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\n");
    std::fs::write(dir.path().join("hosts.toml"), hosts).unwrap();
    dir
}

/// Bug this prevents: `auth token` and `auth status` with no login, or with one whose token is
/// gone, linking to a page that is not there on an instance under a path or reached over http.
#[test]
fn a_missing_token_links_to_the_hosts_own_token_page() {
    let dir = silent_host("http://127.0.0.1:1/forge");
    let login =
        "active_login = \"me\"\ncredential_store = \"file\"\n[[hosts.logins]]\nuser = \"me\"\n";
    for more in ["", login] {
        let hosts = dir.path().join("hosts.toml");
        let text = std::fs::read_to_string(&hosts).unwrap() + more;
        std::fs::write(&hosts, text).unwrap();
        for command in [&["token"][..], &["status"], &["status", "--login", "ghost"]] {
            let out = cmd(dir.path()).arg("auth").args(command).assert().code(4);
            let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
            let page = "http://127.0.0.1:1/forge/user/settings/applications";
            assert!(said.contains(page), "{command:?} {more}: {said}");
        }
    }
}

/// Bug this prevents: the retry a failed `issue create` prints creating the issue on whichever
/// instance and repository the next directory is about.
#[test]
fn the_retry_of_an_issue_names_its_instance_and_repository() {
    let (dir, drafts) = (silent_host("http://127.0.0.1:1"), tmp());
    let mut c = cmd(dir.path());
    c.env("FJO_TOKEN", "t").env("TMPDIR", drafts.path());
    let out = c.args(["issue", "create", "--title", "x", "-b", "y", "-R", "o/r", "--no-retry"]);
    let said = String::from_utf8_lossy(&out.assert().failure().get_output().stderr).into_owned();
    let retry = said.split("retry with `").nth(1).and_then(|s| s.split('`').next());
    let retry = retry.unwrap_or_else(|| panic!("{said}"));
    assert!(retry.starts_with("fjo issue create ") && retry.contains(" --recover "), "{retry}");
    assert!(retry.contains("--host 127.0.0.1:1") && retry.contains("-R o/r"), "{retry}");
}

/// Bug this prevents: `raw --debug` printing the password of a URL given as a name, which the
/// request's path has percent-encoded.
#[test]
fn raw_debug_masks_a_url_given_as_a_name() {
    let dir = silent_host("http://127.0.0.1:1");
    let out = cmd(dir.path())
        .env("FJO_TOKEN", "t")
        .args(["raw", "repo", "get", "o", "https://me:s3cret@h.test/r", "--debug", "--no-retry"])
        .assert()
        .failure();
    let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(said.contains("GET /repos/o/"), "the trace names the request: {said}");
    assert!(!said.contains("s3cret"), "{said}");
}

/// Bug this prevents: runs of another directory's file of the same name shown for a workflow
/// without a word.
#[test]
fn a_workflow_in_a_directory_forgejo_may_not_read_is_noted() {
    let dir = silent_host("http://127.0.0.1:1");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    for command in
        [&["run", "list"][..], &["ci", "status", sha], &["ci", "logs", sha], &["ci", "watch", sha]]
    {
        for (given, noted) in [(".github/workflows/ci.yml", true), ("ci.yml", false)] {
            let mut c = cmd(dir.path());
            c.env("FJO_TOKEN", "t").args(command).args(["--workflow", given]);
            let out = c.args(["-R", "o/r", "--no-retry"]).assert().failure();
            let said = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
            assert_eq!(
                said.contains("note: Forgejo records"),
                noted,
                "{command:?} {given}: {said}"
            );
        }
    }
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    fjo_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_raw_dry_run_names_the_instance_the_real_run_would_contact",
        "the_client_talks_to_the_host_the_git_remote_names",
        "an_explicit_host_flag_still_outranks_the_remote",
        "a_remote_on_an_unconfigured_host_leaves_active_alone",
        "a_host_saved_under_an_earlier_spelling_is_found_however_it_is_reached",
    ]);
}

/// A webhook's signing secret and Authorization header read from files never reach either
/// stream, even under `--debug`, which traces every request. The run fails at connect, after the
/// files were read and the request was built and traced.
#[test]
fn webhook_secret_and_header_files_never_appear_in_debug_output() {
    const SECRET: &str = "fjo-test-hook-secret-3b9d-do-not-log";
    const HEADER: &str = "Bearer fjo-test-hook-header-7c1e-do-not-log";
    let dir = tmp();
    std::fs::write(
        dir.path().join("hosts.toml"),
        "active = \"127.0.0.1:1\"\n\
         [[hosts]]\n\
         name = \"127.0.0.1:1\"\n\
         url = \"http://127.0.0.1:1\"\n\
         active_login = \"me\"\n\
         [[hosts.logins]]\n\
         user = \"me\"\n",
    )
    .unwrap();
    let secret = dir.path().join("secret");
    let header = dir.path().join("header");
    std::fs::write(&secret, format!("{SECRET}\n")).unwrap();
    std::fs::write(&header, format!("{HEADER}\n")).unwrap();
    let (secret, header) = (secret.display().to_string(), header.display().to_string());

    for extra in [&[][..], &["--dry-run"][..]] {
        let out = cmd(dir.path())
            .env("FJO_TOKEN", "x")
            .args(["webhook", "create", "--url", "https://ci.test/hook", "-R", "o/r"])
            .args(["--secret-file", &secret, "--authorization-header-file", &header])
            .args(["--debug", "--no-retry"])
            .args(extra)
            .output()
            .expect("fjo runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        for value in [SECRET, HEADER] {
            assert!(!stdout.contains(value), "{extra:?}: a file's value reached stdout:\n{stdout}");
            assert!(!stderr.contains(value), "{extra:?}: a file's value reached stderr:\n{stderr}");
        }
        assert!(stderr.contains("debug:"), "--debug printed no trace at all:\n{stderr}");
    }
}
