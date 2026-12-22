//! `fjo upgrade`, end to end: the real executable replacing itself.
//!
//! Each test copies the built `fjo` into a directory of its own, starts a stub release server on
//! `127.0.0.1`, and runs `<copy> upgrade`. What is asserted is what a user would find on disk
//! afterwards — the bytes at the binary's path, its mode, and everything else in its directory —
//! because "the installed binary is never left broken" is a property of files, not of return
//! values. The unit tests in `src/cmd/upgrade/` cover the same decisions against a fake
//! transport; these prove the process does what those say.
//!
//! # Why this binds a port, and how the binary is pointed at it
//!
//! The suite is otherwise hermetic by avoiding sockets altogether. This file cannot: the thing
//! under test is a download. So it listens on loopback only, on a port the kernel picks.
//!
//! The binary reaches the stub through two environment variables that exist **only in debug
//! builds** (`fjo::cmd::upgrade::release::{API_OVERRIDE, DOWNLOAD_OVERRIDE}`). There is no flag
//! for this and there must not be one — a way to redirect `fjo upgrade` is a way to make it
//! install anything. `mise run override-check` asserts a release build contains neither name.
//! Hence the `cfg` below: under `cargo test --release` the override does not exist, and these
//! tests would be talking to github.com.
//!
//! The "new release" served is a shell script that answers `--version` and `completion`, which
//! is all `fjo upgrade` asks of a binary before and after installing it.

#![cfg(all(unix, debug_assertions))]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fjo::cmd::upgrade::{guard, release, target};
use sha2::{Digest, Sha256};

mod common;
use common::kept_in;

/// The version of the binary under test, and so the "installed" version in every scenario.
const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// The release the stub offers as newest.
const NEW: &str = "9.9.9";

/// Planted in every credential variable `fjo` or a GitHub tool reads. None may reach the stub.
const PLANTED: &str = "planted-credential-5c1e7d";

// ------------------------------------------------------------------------------- stub server

/// One request the stub received: its path and its raw header block.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    head: String,
}

/// A release server: fixed responses by path, and a record of what was asked.
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

type Routes = BTreeMap<String, (u16, Vec<u8>, Vec<(&'static str, String)>)>;

impl Stub {
    fn start(routes: Routes) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("a bound address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        // Detached: every test is its own process under nextest, and the thread dies with it.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream, &routes, &log);
            }
        });
        Self { base, seen }
    }

    fn api(&self) -> String {
        format!("{}/api/releases?per_page=100", self.base)
    }

    fn download(&self) -> String {
        format!("{}/dl", self.base)
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().expect("request log").clone()
    }

    fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|s| s.path).collect()
    }
}

fn answer(mut stream: TcpStream, routes: &Routes, log: &Mutex<Vec<Seen>>) -> std::io::Result<()> {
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
    let path = target.split('?').next().unwrap_or("/").to_owned();
    log.lock().expect("request log").push(Seen { path: path.clone(), head });

    let not_found = (404, b"Not Found".to_vec(), Vec::new());
    let (status, body, headers) = routes.get(&path).unwrap_or(&not_found);
    let mut response = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
    // A route may announce a length of its own, which is how a truncated download is staged:
    // promise more than is sent, then close.
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
        response.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    stream.write_all(response.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

// ---------------------------------------------------------------------------------- fixtures

fn triple() -> &'static str {
    target::triple().expect("tests run on a published platform")
}

/// A stand-in for a released `fjo`: answers `--version` as that release and generates a
/// recognisable "completion script".
fn release_binary(version: &str) -> Vec<u8> {
    format!(
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'fjo {version} (Forgejo API 0.0.0)' ;;\n  \
         completion) echo \"# fjo {version} completions for $2\" ;;\nesac\n"
    )
    .into_bytes()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn ok(body: impl Into<Vec<u8>>) -> (u16, Vec<u8>, Vec<(&'static str, String)>) {
    (200, body.into(), Vec::new())
}

/// A release list as api.github.com sends one: newest first, with gea's releases among them.
fn listing(tags: &[&str]) -> Vec<u8> {
    let entries: Vec<String> = tags
        .iter()
        .map(|t| {
            format!(
                r#"{{"tag_name":"{t}","name":"{t}","draft":false,"prerelease":false,"assets":[]}}"#
            )
        })
        .collect();
    format!("[{}]", entries.join(",")).into_bytes()
}

/// Routes for a release list plus one released version's binary and `shasum`-format checksum.
fn release_routes(tags: &[&str], version: &str, binary: &[u8], checksum: &str) -> Routes {
    let name = target::binary_asset(&format!("v{version}"), triple());
    let mut routes = Routes::new();
    routes.insert("/api/releases".to_owned(), ok(listing(tags)));
    routes.insert(format!("/dl/v{version}/{name}"), ok(binary));
    routes.insert(format!("/dl/v{version}/{name}.sha256"), ok(format!("{checksum}  {name}\n")));
    routes
}

/// A private install: a directory holding a copy of the built `fjo`, and a `$HOME` beside it.
struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    bin_dir: PathBuf,
    exe: PathBuf,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        Self::with_bin_dir("bin")
    }

    /// `bin_dir` is relative to the sandbox root, so a test can put the binary in a directory
    /// that means something (`cargo/bin`).
    fn with_bin_dir(bin_dir: &str) -> Self {
        // Under `target/`, not `/tmp`: the copy is a debug binary of a few hundred megabytes,
        // and `/tmp` is often memory.
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("a sandbox directory");
        let root = std::fs::canonicalize(dir.path()).expect("the sandbox exists");
        let bin_dir = root.join(bin_dir);
        let home = root.join("home");
        std::fs::create_dir_all(&bin_dir).expect("create the bin directory");
        std::fs::create_dir_all(&home).expect("create the home directory");
        let exe = bin_dir.join("fjo");
        std::fs::copy(env!("CARGO_BIN_EXE_fjo"), &exe).expect("copy the built fjo");
        Self { _dir: dir, root, bin_dir, exe, home }
    }

    fn run(&self, stub: &Stub, args: &[&str]) -> Output {
        self.run_as(&self.exe, stub, args, &[])
    }

    /// Run `program` — the copy, or a symlink to it — with nothing inherited from the developer's
    /// environment and a credential planted in every variable that could carry one.
    fn run_as(&self, program: &Path, stub: &Stub, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = fjo_testenv::command(program);
        cmd.args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("NO_COLOR", "1")
            .envs(kept_in(&self.home))
            .env(release::API_OVERRIDE, stub.api())
            .env(release::DOWNLOAD_OVERRIDE, stub.download())
            .env("FJO_HOST", "https://git.example.org")
            .env("FJO_TOKEN", PLANTED)
            .env("FORGEJO_TOKEN", PLANTED)
            .env("GITHUB_TOKEN", PLANTED)
            .env("GH_TOKEN", PLANTED);
        for (k, v) in env {
            cmd.env(k, v);
        }
        run_a_fresh_copy(&mut cmd).expect("the copied fjo runs")
    }

    /// Everything in the binary's directory. After any run the only acceptable answer is the
    /// binary itself: no staging file, no probe, no `.old`.
    fn bin_dir_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.bin_dir)
            .expect("list the bin directory")
            .map(|e| e.expect("a directory entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// True when the copy is still, byte for byte, the binary it was copied from.
    fn is_untouched(&self) -> bool {
        same_bytes(&self.exe, Path::new(env!("CARGO_BIN_EXE_fjo")))
    }
}

/// `cmd.output()`, waiting out "Text file busy".
///
/// Linux refuses to run a file somebody has open for writing. Nobody means to: another test
/// thread that starts a process while this one is still copying the binary hands its child the
/// copy's open descriptor, for the instant between the child's `fork` and its `exec`. So that one
/// error, and no other, is worth trying again, for a few seconds at most.
fn run_a_fresh_copy(cmd: &mut Command) -> std::io::Result<Output> {
    let mut attempts = 0;
    loop {
        match cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 100 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(30));
            }
            other => return other,
        }
    }
}

/// Bug this prevents: a test failing now and then with "Text file busy". Held open here on
/// purpose, for as long as the first attempts take.
#[cfg(target_os = "linux")]
#[test]
fn a_binary_still_open_for_writing_is_waited_for() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("a directory");
    let program = dir.path().join("true");
    std::fs::copy("/bin/sh", &program).expect("copy a small program");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let writer = std::fs::OpenOptions::new().append(true).open(&program).expect("open for writing");
    let busy = fjo_testenv::command(&program).args(["-c", ":"]).output().expect_err("busy");
    assert_eq!(busy.kind(), std::io::ErrorKind::ExecutableFileBusy);
    let closing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(writer);
    });
    let out = run_a_fresh_copy(fjo_testenv::command(&program).args(["-c", ":"]))
        .expect("runs in the end");
    assert!(out.status.success());
    closing.join().expect("closed");

    let missing = run_a_fresh_copy(&mut fjo_testenv::command(dir.path().join("missing")));
    assert_eq!(missing.expect_err("no such file").kind(), std::io::ErrorKind::NotFound);
}

/// Streamed, because the two files are each a few hundred megabytes.
fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    if ma.len() != mb.len() {
        return false;
    }
    let mut ra = BufReader::with_capacity(1 << 20, std::fs::File::open(a).expect("open a"));
    let mut rb = BufReader::with_capacity(1 << 20, std::fs::File::open(b).expect("open b"));
    loop {
        let (ca, cb) = (ra.fill_buf().expect("read a").to_vec(), rb.fill_buf().expect("read b"));
        if ca.is_empty() || cb.is_empty() {
            return ca.is_empty() && cb.is_empty();
        }
        let n = ca.len().min(cb.len());
        if ca[..n] != cb[..n] {
            return false;
        }
        ra.consume(n);
        rb.consume(n);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[track_caller]
fn assert_exit(out: &Output, want: i32) {
    assert_eq!(
        out.status.code(),
        Some(want),
        "expected exit {want}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

// ------------------------------------------------------------------------------------- tests

/// The whole point: after `fjo upgrade`, the file at the binary's path is the released one.
#[test]
fn upgrade_replaces_the_running_binary_with_the_released_one() {
    let new = release_binary(NEW);
    // A gea release is first and has the highest number in the list; it must not be chosen.
    let current_tag = format!("v{CURRENT}");
    let tags = ["gea-v99.0.0", "v9.9.9", current_tag.as_str()];
    let stub = Stub::start(release_routes(&tags, NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();

    let out = sandbox.run(&stub, &["upgrade"]);
    assert_exit(&out, 0);

    assert_eq!(std::fs::read(&sandbox.exe).expect("read the binary"), new, "the served bytes");
    let mode = std::fs::metadata(&sandbox.exe).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"], "no staging file may remain");

    let stdout = text(&out.stdout);
    let said = format!("upgraded fjo {CURRENT} -> {NEW} at {}", sandbox.exe.display());
    assert_eq!(stdout.trim_end(), said);
    // The override can never be in effect silently.
    assert!(text(&out.stderr).contains("release URLs are overridden"), "{}", text(&out.stderr));

    // And it is now the new version, for real: run what is at the path.
    let version = run_a_fresh_copy(fjo_testenv::command(&sandbox.exe).arg("--version"));
    let version = version.expect("run the new binary");
    assert_eq!(text(&version.stdout).trim(), format!("fjo {NEW} (Forgejo API 0.0.0)"));
}

/// Bug this prevents: a token reaching github.com. Every credential variable is set, and the
/// stub must see none of them — nor anything else that identifies the user.
#[test]
fn no_credential_and_nothing_identifying_is_sent() {
    let new = release_binary(NEW);
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();
    assert_exit(&sandbox.run(&stub, &["upgrade"]), 0);

    let requests = stub.requests();
    assert_eq!(requests.len(), 3, "the list, the checksum, the binary: {:?}", stub.paths());
    for request in &requests {
        let head = request.head.to_ascii_lowercase();
        assert!(!head.contains(&PLANTED.to_ascii_lowercase()), "a credential was sent:\n{head}");
        assert!(!head.contains("authorization"), "an Authorization header was sent:\n{head}");
        assert!(!head.contains("cookie"), "a cookie was sent:\n{head}");
        assert!(!head.contains("git.example.org"), "the Forgejo host was sent:\n{head}");
        assert!(
            head.contains(&format!("user-agent: fjo/{CURRENT}\r\n")),
            "the User-Agent must be exactly fjo/<version>:\n{head}"
        );
    }
}

/// Bug this prevents: installing bytes that are not the released ones. The copy must be
/// byte-identical afterwards, and nothing else may be left beside it.
#[test]
fn a_checksum_mismatch_leaves_the_binary_byte_identical() {
    let new = release_binary(NEW);
    let wrong = "0".repeat(64);
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &wrong));
    let sandbox = Sandbox::new();

    let out = sandbox.run(&stub, &["upgrade"]);
    assert_exit(&out, 1);
    let stderr = text(&out.stderr);
    assert!(stderr.contains("does not match its published checksum"), "{stderr}");
    assert!(stderr.contains(&wrong) && stderr.contains(&sha256(&new)), "{stderr}");
    assert!(text(&out.stdout).is_empty(), "a failure must not print a result");

    assert!(sandbox.is_untouched(), "the installed binary changed");
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"], "the staging file was left behind");
}

/// Bug this prevents: half a binary being installed, or a dropped connection being reported as
/// a checksum problem. The server promises more bytes than it sends and hangs up.
#[test]
fn a_truncated_download_leaves_the_binary_byte_identical() {
    let new = release_binary(NEW);
    let name = target::binary_asset("v9.9.9", triple());
    let mut routes = release_routes(&["v9.9.9"], NEW, &new, &sha256(&new));
    let half = new[..new.len() / 2].to_vec();
    routes.insert(
        format!("/dl/v9.9.9/{name}"),
        (200, half, vec![("Content-Length", new.len().to_string())]),
    );
    let stub = Stub::start(routes);
    let sandbox = Sandbox::new();

    let out = sandbox.run(&stub, &["upgrade"]);
    let stderr = text(&out.stderr);
    assert!(stderr.contains("could not download the release"), "{stderr}");
    assert!(!stderr.contains("checksum"), "a short download is not a checksum mismatch: {stderr}");
    assert_ne!(out.status.code(), Some(0));
    assert!(sandbox.is_untouched());
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);

    // An empty 200 is not a binary either.
    let mut routes = release_routes(&["v9.9.9"], NEW, &new, &sha256(&new));
    routes.insert(format!("/dl/v9.9.9/{name}"), (200, Vec::new(), Vec::new()));
    let out = sandbox.run(&Stub::start(routes), &["upgrade"]);
    assert_exit(&out, 1);
    assert!(text(&out.stderr).contains("the download is empty"), "{}", text(&out.stderr));
    assert!(sandbox.is_untouched());
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);
}

/// `--check` is the scriptable question: 3 for "there is one", 0 for "this is it", and in
/// neither case a download or a change.
#[test]
fn check_reports_by_exit_code_and_changes_nothing() {
    let new = release_binary(NEW);
    let sandbox = Sandbox::new();

    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let out = sandbox.run(&stub, &["upgrade", "--check"]);
    assert_exit(&out, 3);
    assert_eq!(text(&out.stdout).trim_end(), format!("fjo {NEW} is available; this is {CURRENT}"));
    assert!(text(&out.stderr).contains("fjo upgrade"), "the advice names the command");
    assert_eq!(stub.paths(), ["/api/releases"], "--check must fetch nothing but the list");

    let current_tag = format!("v{CURRENT}");
    let stub =
        Stub::start(release_routes(&[&current_tag, "gea-v99.0.0"], NEW, &new, &sha256(&new)));
    for args in [&["upgrade", "--check"][..], &["upgrade"][..]] {
        let out = sandbox.run(&stub, args);
        assert_exit(&out, 0);
        assert_eq!(text(&out.stdout).trim_end(), format!("fjo {CURRENT} is the newest release"));
    }
    assert_eq!(stub.paths(), ["/api/releases", "/api/releases"]);

    assert!(sandbox.is_untouched());
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);
}

/// Bug this prevents: a rate-limited or broken listing being reported as "up to date". It is an
/// error that names its cause and the way round it, for `upgrade` and for `--check` alike.
#[test]
fn a_failed_listing_is_an_error_that_offers_an_explicit_version() {
    let sandbox = Sandbox::new();
    let limited = (
        403,
        br#"{"message":"API rate limit exceeded for 203.0.113.7."}"#.to_vec(),
        vec![("X-RateLimit-Remaining", "0".to_owned())],
    );
    let cases: [(_, i32, &str); 3] = [
        (limited, 8, "API rate limit exceeded"),
        ((500, b"oops".to_vec(), Vec::new()), 1, "HTTP 500"),
        (ok(&b"<html>not json</html>"[..]), 1, "not a list of releases"),
    ];
    for (response, code, cause) in cases {
        let mut routes = Routes::new();
        routes.insert("/api/releases".to_owned(), response);
        let stub = Stub::start(routes);
        for args in [&["upgrade"][..], &["upgrade", "--check"][..]] {
            let out = sandbox.run(&stub, args);
            assert_exit(&out, code);
            let stderr = text(&out.stderr);
            assert!(stderr.contains(cause), "the cause is named: {stderr}");
            assert!(stderr.contains("pass its tag, vX.Y.Z, to fjo upgrade"), "{stderr}");
            assert!(text(&out.stdout).is_empty(), "nothing may read as a result: {:?}", out.stdout);
        }
    }
    assert!(sandbox.is_untouched());
}

/// No server at all: a network failure, exit 6, and still not "up to date".
#[test]
fn an_unreachable_server_is_a_network_error() {
    let sandbox = Sandbox::new();
    // Bound and dropped, so the port is known to refuse.
    let dead = TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr");
    let stub = Stub { base: format!("http://{dead}"), seen: Arc::default() };
    let out = sandbox.run(&stub, &["upgrade", "--check"]);
    assert_exit(&out, 6);
    assert!(
        text(&out.stderr).contains("could not read fjo's release list"),
        "{}",
        text(&out.stderr)
    );
    assert!(text(&out.stdout).is_empty());
}

/// Every release up to v0.3.4 has archives and no bare binary. Asking for one has to explain
/// that and print the installer command for it, aimed at this copy's directory.
#[test]
fn a_release_older_than_self_update_points_at_the_installer() {
    let name = target::archive_asset("v0.3.4", triple());
    let mut routes = Routes::new();
    routes.insert(format!("/dl/v0.3.4/{name}.sha256"), ok(format!("{}  {name}\n", "a".repeat(64))));
    let stub = Stub::start(routes);
    let sandbox = Sandbox::new();

    // `--force`, so this is reached whatever version the tests are built at.
    let out = sandbox.run(&stub, &["upgrade", "0.3.4", "--force"]);
    assert_exit(&out, 1);
    let stderr = text(&out.stderr);
    assert!(stderr.contains("was released before `fjo upgrade` existed"), "{stderr}");
    let installer = format!("FJO_VERSION=v0.3.4 FJO_INSTALL_DIR={} sh", sandbox.bin_dir.display());
    assert!(stderr.contains(&installer), "{stderr}");
    assert!(!stub.paths().contains(&"/api/releases".to_owned()), "a named version skips the API");
    assert!(sandbox.is_untouched());
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);
}

/// A rollback by name, and `--force` for the version already installed.
#[test]
fn a_named_version_is_installed_and_the_same_version_needs_force() {
    let same = release_binary(CURRENT);
    let stub = Stub::start(release_routes(&[], CURRENT, &same, &sha256(&same)));
    let sandbox = Sandbox::new();

    let out = sandbox.run(&stub, &["upgrade", &format!("v{CURRENT}")]);
    assert_exit(&out, 0);
    assert!(text(&out.stdout).contains("is already installed"), "{}", text(&out.stdout));
    assert!(stub.paths().is_empty(), "nothing is fetched to learn it is already installed");
    assert!(sandbox.is_untouched());

    let out = sandbox.run(&stub, &["upgrade", CURRENT, "--force"]);
    assert_exit(&out, 0);
    assert_eq!(
        text(&out.stdout).trim_end(),
        format!("reinstalled fjo {CURRENT} at {}", sandbox.exe.display())
    );
    assert_eq!(std::fs::read(&sandbox.exe).expect("read"), same);
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);
}

/// Bug this prevents: replacing the symlink a user runs `fjo` through instead of the file it
/// points at. The link has to survive, and the summary has to say what was replaced.
#[test]
fn a_binary_run_through_a_symlink_is_replaced_at_its_real_path() {
    let new = release_binary(NEW);
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();
    let links = sandbox.root.join("links");
    std::fs::create_dir_all(&links).expect("create the link directory");
    let link = links.join("fjo");
    std::os::unix::fs::symlink(&sandbox.exe, &link).expect("symlink");

    let out = sandbox.run_as(&link, &stub, &["upgrade"], &[]);
    assert_exit(&out, 0);

    assert!(std::fs::symlink_metadata(&link).expect("lstat").file_type().is_symlink());
    assert_eq!(std::fs::read(&sandbox.exe).expect("read the target"), new);
    let stdout = text(&out.stdout);
    assert!(stdout.contains(&format!("at {}", sandbox.exe.display())), "{stdout}");
    assert!(stdout.contains(&format!("{} is a symlink to that file", link.display())), "{stdout}");
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"]);
    assert_eq!(
        std::fs::read_dir(&links).expect("list").count(),
        1,
        "nothing staged beside the link"
    );
}

/// Completions are regenerated from the new binary where an installer put them, and nowhere else.
#[test]
fn only_completion_files_that_exist_are_refreshed() {
    let new = release_binary(NEW);
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();
    let fish = sandbox.home.join(".config/fish/completions/fjo.fish");
    let bash = sandbox.home.join(".local/share/bash-completion/completions/fjo");
    for file in [&fish, &bash] {
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("create");
    }
    std::fs::write(&fish, "# stale").expect("write the old fish completions");

    assert_exit(&sandbox.run(&stub, &["upgrade"]), 0);

    let refreshed = std::fs::read_to_string(&fish).expect("read");
    assert_eq!(refreshed, format!("# fjo {NEW} completions for fish\n"));
    assert!(!bash.exists(), "a completion file that was not there was created");
    assert!(!sandbox.home.join(".local/share/zsh").exists());
    assert_eq!(sandbox.bin_dir_entries(), ["fjo"], "no PowerShell completions beside the binary");
}

/// Bug this prevents: a completion failure turning a successful upgrade into a reported failure.
#[test]
fn a_completion_that_cannot_be_refreshed_is_a_warning_not_an_error() {
    // A release whose `completion` prints nothing.
    let new =
        format!("#!/bin/sh\n[ \"$1\" = --version ] && echo 'fjo {NEW} (Forgejo API 0.0.0)'\n")
            .into_bytes();
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();
    let fish = sandbox.home.join(".config/fish/completions/fjo.fish");
    std::fs::create_dir_all(fish.parent().expect("a parent")).expect("create");
    std::fs::write(&fish, "# stale").expect("write");

    let out = sandbox.run(&stub, &["upgrade"]);
    assert_exit(&out, 0);
    let stderr = text(&out.stderr);
    assert!(stderr.contains("warning: fjo was upgraded, but the fish completions"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&fish).expect("read"), "# stale", "the old script is kept");
    assert_eq!(std::fs::read(&sandbox.exe).expect("read"), new);
}

#[test]
fn json_output_describes_the_run() {
    let new = release_binary(NEW);
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();

    let out = sandbox.run(
        &stub,
        &[
            "upgrade",
            "--check",
            "--json",
            "current_version,target_version,tag,update_available,updated",
        ],
    );
    assert_exit(&out, 3);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(
        doc,
        serde_json::json!({
            "current_version": CURRENT,
            "target_version": NEW,
            "tag": "v9.9.9",
            "update_available": true,
            "updated": false,
        })
    );

    let out = sandbox.run(&stub, &["upgrade", "--jq", ".updated, .path, .platform"]);
    assert_exit(&out, 0);
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, ["true", sandbox.exe.to_str().expect("utf-8"), triple()]);
}

/// The refusals, through the real process, and each before a single request is made.
#[test]
fn installs_that_are_not_ours_to_change_are_refused_before_any_request() {
    let new = release_binary(NEW);

    // A Cargo bin directory, named by CARGO_HOME.
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::with_bin_dir("cargo/bin");
    let cargo_home = sandbox.root.join("cargo");
    let env = [("CARGO_HOME", cargo_home.to_str().expect("utf-8"))];
    let out = sandbox.run_as(&sandbox.exe, &stub, &["upgrade"], &env);
    assert_exit(&out, 1);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("installed with cargo") && stderr.contains("cargo install"),
        "{stderr}"
    );
    assert!(stub.paths().is_empty(), "refused after a request: {:?}", stub.paths());

    // The same binary under ~/.cargo/bin, with CARGO_HOME unset.
    let sandbox = Sandbox::with_bin_dir("home/.cargo/bin");
    let out = sandbox.run(&stub, &["upgrade"]);
    assert_exit(&out, 1);
    assert!(text(&out.stderr).contains("installed with cargo"), "{}", text(&out.stderr));

    // The container image's marker.
    let sandbox = Sandbox::new();
    let out = sandbox.run_as(&sandbox.exe, &stub, &["upgrade"], &[(guard::CONTAINER_MARKER, "1")]);
    assert_exit(&out, 1);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("part of a container image") && stderr.contains("docker pull"),
        "{stderr}"
    );
    assert!(stub.paths().is_empty(), "refused after a request: {:?}", stub.paths());
    // ...but asking is still allowed there.
    let out = sandbox.run_as(
        &sandbox.exe,
        &stub,
        &["upgrade", "--check"],
        &[(guard::CONTAINER_MARKER, "1")],
    );
    assert_exit(&out, 3);

    // A directory this user cannot write. root can write anywhere, so there is nothing to
    // refuse and nothing to assert.
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let sandbox = Sandbox::new();
    std::fs::set_permissions(&sandbox.bin_dir, std::fs::Permissions::from_mode(0o555))
        .expect("chmod");
    let root_can_write = std::fs::write(sandbox.bin_dir.join("probe"), b"").is_ok();
    let out = sandbox.run(&stub, &["upgrade"]);
    std::fs::set_permissions(&sandbox.bin_dir, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    if !root_can_write {
        assert_exit(&out, 1);
        let stderr = text(&out.stderr);
        assert!(stderr.contains("is not writable"), "{stderr}");
        assert!(!stderr.contains("sudo"), "{stderr}");
        assert!(sandbox.is_untouched());
        assert!(stub.paths().is_empty(), "refused after a request: {:?}", stub.paths());
    }
}

/// Bug this prevents: reading a little of a file to decide it "looks the same".
#[test]
fn the_byte_comparison_helper_really_compares() {
    let dir = tempfile::tempdir().expect("a directory");
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    let mut data = vec![7u8; 3 << 20];
    std::fs::write(&a, &data).expect("write a");
    std::fs::write(&b, &data).expect("write b");
    assert!(same_bytes(&a, &b));
    *data.last_mut().expect("non-empty") = 8;
    std::fs::write(&b, &data).expect("rewrite b");
    assert!(!same_bytes(&a, &b), "a difference in the last byte was missed");
}

/// `--insecure-skip-tls-verify` is for a Forgejo instance's certificate. `fjo upgrade` downloads a
/// binary it then runs, so it keeps verifying GitHub — and says so rather than ignoring the flag
/// silently, or printing the "verification is off" warning that would be false here.
#[test]
fn upgrade_says_it_keeps_verifying_when_given_the_insecure_flag() {
    let new = release_binary(NEW);
    let sandbox = Sandbox::new();
    let stub = Stub::start(release_routes(&["v9.9.9"], NEW, &new, &sha256(&new)));
    let out = sandbox.run(&stub, &["--insecure-skip-tls-verify", "upgrade", "--check"]);
    assert_exit(&out, 3);
    let stderr = text(&out.stderr);
    assert!(stderr.contains("always verifies GitHub's TLS certificate"), "{stderr}");
    assert!(!stderr.contains("verification is off"), "{stderr}");
}
