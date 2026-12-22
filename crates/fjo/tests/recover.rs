//! The command a failed create prints to retry it, run as printed.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use assert_cmd::Command;

mod common;
use common::kept_in;

/// A Forgejo that refuses the first thing it is asked to create, and keeps every body it was sent.
struct Server {
    url: String,
    created: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let created = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&created);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, n)| n.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let mut words = head.split_whitespace();
                let method = words.next().unwrap_or_default();
                let path = words.next().unwrap_or_default().to_owned();
                let (status, answer) = if method == "POST" {
                    let mut log = log.lock().expect("the log");
                    log.push((path, String::from_utf8_lossy(&body).into_owned()));
                    if log.len() == 1 {
                        ("500 Internal Server Error", r#"{"message":"try later"}"#)
                    } else {
                        ("201 Created", r#"{"number":4,"html_url":"https://h.test/4"}"#)
                    }
                } else if path.ends_with("/reviews/9") {
                    ("404 Not Found", r#"{"message":"gone"}"#)
                } else if path.contains("/reviews") {
                    (
                        "200 OK",
                        r#"[{"id":9,"state":"PENDING","commit_id":"abc","user":{"login":"me"}}]"#,
                    )
                } else if path.contains("/pulls/42") {
                    ("200 OK", r#"{"number":42,"state":"open","head":{"ref":"x","sha":"abc"}}"#)
                } else if path.contains("/labels") {
                    ("200 OK", r#"[{"id":7,"name":"it's a bug"}]"#)
                } else {
                    ("200 OK", r#"{"login":"me","full_name":"o/r"}"#)
                };
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nx-total-count: 1\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        Self { url, created }
    }
}

/// `fjo` in a directory that is no checkout, with its files in `home`, whose name a shell splits.
fn hermetic(mut c: Command, home: &Path) -> Command {
    for (var, _) in std::env::vars_os() {
        let name = var.to_string_lossy();
        if ["FJO_", "FJ_", "FORGEJO_", "GITHUB_", "GIT_"].iter().any(|p| name.starts_with(p)) {
            c.env_remove(&var);
        }
    }
    c.env("FJO_CONFIG_DIR", home.join("config")).envs(kept_in(home)).env("FORGEJO_TOKEN", "t");
    c.current_dir(home);
    c
}

/// A home, with two hosts of which the server is not the active one.
fn home(server: &Server) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("my dir's");
    std::fs::create_dir_all(home.join("config")).expect("the config directory");
    let name = server.url.trim_start_matches("http://");
    let hosts = format!(
        "active = \"127.0.0.1:1\"\n\n[[hosts]]\nname = \"127.0.0.1:1\"\nurl = \"http://127.0.0.1:1\"\n\n\
         [[hosts]]\nname = \"{name}\"\nurl = \"{}\"\n",
        server.url
    );
    let file = home.join("config/hosts.toml");
    std::fs::write(&file, hosts).expect("write hosts.toml");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    (dir, home)
}

fn fjo() -> Command {
    Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")))
}

/// Bug this prevents: a retry command that is refused as printed, because it names no repository
/// and no instance, or because the shell splits the draft's path.
#[test]
fn the_retry_a_failed_create_prints_works_as_printed() {
    for (create, posted) in [
        (&["issue", "create", "--label", "it's a bug"][..], "/api/v1/repos/o/r/issues"),
        (
            &["pr", "create", "--head", "fix it", "--base", "main", "--label", "it's a bug"][..],
            "/api/v1/repos/o/r/pulls",
        ),
    ] {
        let server = Server::start();
        let (_dir, home) = home(&server);
        let failed = hermetic(fjo(), &home)
            .args(create)
            .args(["--title", "My title", "--body", "words", "--no-retry"])
            .args(["--host", &server.url, "-R", "o/r"])
            .env("FORGEJO_HOST", &server.url)
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
        assert_eq!(times_arrived(&stderr), 1, "{stderr}");
        let retry = stderr
            .split('`')
            .find(|s| s.starts_with("fjo ") && s.contains("--recover"))
            .unwrap_or_else(|| panic!("no retry in {stderr}"));

        let bin = assert_cmd::cargo::cargo_bin("fjo");
        let path = std::env::join_paths(
            std::iter::once(bin.parent().expect("a directory").to_owned())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
        )
        .expect("a PATH");
        let mut shell = Command::from_std(fjo_testenv::command("sh"));
        shell.args(["-c", retry]).env("PATH", path);
        // The token is for the instance the environment names, as in the first run.
        hermetic(shell, &home).env("FORGEJO_HOST", &server.url).assert().success();

        let created = server.created.lock().expect("the log");
        let [first, second] = created.as_slice() else { panic!("{retry}: {created:?}") };
        assert_eq!(first, second, "{retry}");
        assert_eq!(second.0, posted);
        assert!(second.1.contains("My title") && second.1.contains("[7]"), "{second:?}");
    }
}

/// How often `said` has that the write may have arrived all the same, however it is wrapped.
fn times_arrived(said: &str) -> usize {
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    ["may have arrived", "may have completed", "may have succeeded", "before retrying a write"]
        .iter()
        .map(|words| said.matches(words).count())
        .sum()
}

/// Bug this prevents: that a comment may have arrived said twice, where the text is saved and again
/// in the error itself.
#[test]
fn a_comment_from_the_editor_that_may_have_arrived_is_said_to_once() {
    let comment = |format: &str| {
        let server = Server::start();
        let (_dir, home) = home(&server);
        let failed = hermetic(fjo(), &home)
            .args(["issue", "comment", "4", "-e", "--no-retry", "--host", &server.url, "-R", "o/r"])
            .env("FORGEJO_HOST", &server.url)
            .env("FJO_EDITOR", "echo hello >>")
            .env("FJO_ERROR_FORMAT", format)
            .assert()
            .failure();
        String::from_utf8_lossy(&failed.get_output().stderr).into_owned()
    };
    // A format there is no such is said, and the error is text.
    for format in ["text", "yaml"] {
        let stderr = comment(format);
        assert!(stderr.contains("what you wrote in the editor may have arrived"), "{stderr}");
        assert_eq!(times_arrived(&stderr), 1, "{stderr}");
    }
    // A program reads the JSON alone, which has to say it too.
    let stderr = comment("json");
    let json = stderr.lines().find(|line| line.starts_with('{')).expect("the error as JSON");
    assert_eq!(times_arrived(json), 1, "{stderr}");
}

/// Bug this prevents: a retry that leaves out the branch the checkout supplied, so it is refused
/// anywhere else, and from another branch opens another pull request.
#[test]
fn the_retry_from_a_checkout_names_its_branch() {
    let server = Server::start();
    let (_dir, home) = home(&server);
    let checkout = home.join("checkout");
    // An SSH alias, whose repository is taken from its path.
    for args in [
        &["init", "-q", "-b", "fix-it", "checkout"][..],
        &["-C", "checkout", "remote", "add", "origin", "git@work-forge:o/r.git"],
    ] {
        let mut git = fjo_testenv::git();
        assert!(git.current_dir(&home).args(args).status().expect("git runs").success());
    }
    let failed = hermetic(fjo(), &home)
        .current_dir(&checkout)
        .args(["pr", "create", "--base", "main", "--title", "t", "--body", "b", "--no-retry"])
        .args(["--host", &server.url, "-R", "o/r"])
        .env("FORGEJO_HOST", &server.url)
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(stderr.contains("pr create --recover --base=main --head=fix-it"), "{stderr}");
    assert_eq!(server.created.lock().expect("the log").len(), 1);
}

/// Bug this prevents: a draft an older fjo saved said not to be there, or posted to a repository
/// it was not written for.
#[test]
fn a_draft_an_older_fjo_saved_is_named_and_not_used() {
    let server = Server::start();
    let (_dir, home) = home(&server);
    let old = home.join("config/recover/pr-create-a-b-c.json");
    std::fs::create_dir_all(old.parent().expect("a directory")).expect("mkdir");
    std::fs::write(&old, r#"{"title":"private","body":"text"}"#).expect("the draft");
    for (repo, named) in [("a-b/c", true), ("a/b-c", true), ("o/r", false)] {
        let refused = hermetic(fjo(), &home)
            .args(["pr", "create", "--recover", "--head", "x", "--base", "main"])
            .args(["--host", &server.url, "-R", repo])
            .env("FORGEJO_HOST", &server.url)
            .assert()
            .code(2);
        // Wrapped for the terminal, and the path may be broken at its space.
        let said = String::from_utf8_lossy(&refused.get_output().stderr).replace(['\n', ' '], "");
        assert_eq!(said.contains("pr-create-a-b-c.json"), named, "{repo}: {said}");
        assert!(!said.contains("private"), "{said}");
    }
    assert!(server.created.lock().expect("the log").is_empty());
}

/// Bug this prevents: a text that was piped in lost, when the review it was for was deleted while it
/// was written.
#[test]
fn a_piped_text_is_saved_when_the_review_it_is_for_is_gone() {
    let server = Server::start();
    let (_dir, home) = home(&server);
    let failed = hermetic(fjo(), &home)
        .args(["pr", "review", "submit", "42", "--comment", "-F", "-", "-R", "o/r"])
        .args(["--host", &server.url])
        .env("FORGEJO_HOST", &server.url)
        .write_stdin("two long\nparagraphs\n")
        .assert()
        .code(1);
    let said = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(said.contains("review 9 was deleted"), "{said}");
    assert!(said.contains("the text from standard input was not sent, and is saved"), "{said}");
    let saved = std::fs::read_dir(&home).expect("the home").flatten().map(|f| f.path());
    let saved: Vec<_> = saved.filter(|p| p.to_string_lossy().contains("fjo-body")).collect();
    let [saved] = &saved[..] else { panic!("{saved:?}: {said}") };
    assert_eq!(std::fs::read_to_string(saved).expect("the text"), "two long\nparagraphs\n");
    assert!(server.created.lock().expect("the log").is_empty());
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    fjo_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "the_retry_from_a_checkout_names_its_branch",
    ]);
}
