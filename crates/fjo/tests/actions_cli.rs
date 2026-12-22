//! What the Actions commands say on stderr, which only the binary shows: warnings and notes that
//! have to reach a script's log too, so with nothing here a terminal.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

mod common;
use common::kept_in;

type Answer = (u16, String);

const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","default_branch":"main",
    "has_actions":true}"#;

/// A Forgejo that answers each `METHOD /path?query` with what the test says, and keeps them.
struct Server {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// `answer` gets `METHOD /path`, below `/api/v1/repos/o/r/actions` when it is there.
    fn start(answer: impl Fn(&str) -> Answer + Send + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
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
                let _ = reader.read_exact(&mut vec![0; length]);
                let mut words = head.split_whitespace();
                let (method, path) = (words.next(), words.next());
                let path = path.unwrap_or_default().replace("/api/v1/repos/o/r/actions", "");
                let asked = format!("{} {path}", method.unwrap_or_default());
                let (status, body) = match asked.split('?').next().unwrap_or_default() {
                    "GET /api/v1/repos/o/r" => ok(REPO),
                    asked => answer(asked),
                };
                log.lock().expect("the log").push(asked);
                let to =
                    if status == 302 { format!("location: {body}\r\n") } else { String::new() };
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} X\r\n{to}content-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, asked }
    }

    /// Run `fjo` on `o/r`: its exit code, stdout and stderr.
    fn fjo(&self, args: &[&str]) -> (i32, String, String) {
        let home = tempfile::tempdir().expect("a temporary directory");
        let mut c = fjo_testenv::command(env!("CARGO_BIN_EXE_fjo"));
        for (var, _) in std::env::vars_os() {
            let name = var.to_string_lossy();
            if ["FJO_", "FJ_", "FORGEJO_", "GITHUB_"].iter().any(|p| name.starts_with(p)) {
                c.env_remove(&var);
            }
        }
        c.env("FJO_CONFIG_DIR", home.path().join("config")).env("FORGEJO_TOKEN", "t");
        c.env("FORGEJO_HOST", &self.url).envs(kept_in(home.path())).current_dir(home.path());
        let out = c.args(args).args(["-R", "o/r", "--no-retry"]).output().expect("fjo runs");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
    }

    fn sent(&self, method: &str) -> Vec<String> {
        let asked = self.asked.lock().expect("the log");
        asked.iter().filter(|a| a.starts_with(method)).cloned().collect()
    }
}

fn ok(body: impl Into<String>) -> Answer {
    (200, body.into())
}

fn not_found() -> Answer {
    (404, r#"{"message":"The target couldn't be found."}"#.to_owned())
}

/// Bug this prevents: digits that fall back to a runner's name without a word, or to nothing with
/// no mention of the runner so named.
#[test]
fn a_runner_named_like_an_id_is_pointed_out() {
    let server = Server::start(|asked| match asked {
        "GET /runners" => ok(r#"[{"id":8,"name":"99","status":"idle","repo_id":9}]"#),
        _ => not_found(),
    });
    let (code, _, said) = server.fjo(&["runner", "delete", "99", "--yes"]);
    assert_eq!(code, 5, "{said}");
    assert!(said.contains("pass `name:99` to mean it"), "{said}");
    assert!(server.sent("DELETE").is_empty());
    let (code, _, said) = server.fjo(&["runner", "view", "99"]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("the one named 99 (id 8)"), "{said}");
}

/// Bug this prevents: a script that unregisters a runner in the middle of a job told nothing of
/// the job, whose result Forgejo then never learns.
#[test]
fn unregistering_a_runner_at_work_warns() {
    let server = Server::start(|asked| match asked {
        "GET /runners/5" => ok(r#"{"id":5,"name":"ci","status":"active","repo_id":9}"#),
        "GET /runners/6" => ok(r#"{"id":6,"name":"rest","status":"idle","repo_id":9}"#),
        a if a.starts_with("DELETE") => (204, String::new()),
        _ => not_found(),
    });
    let (code, _, said) = server.fjo(&["runner", "delete", "5", "6", "--yes"]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("runner ci (id 5) is running a job"), "{said}");
    assert!(!said.contains("runner rest"), "{said}");
}

/// Bug this prevents: an input dropped by Forgejo mentioned on a terminal only, where fjo cannot
/// tell whether the file declares it.
#[test]
fn an_input_that_could_not_be_checked_is_warned_about() {
    let file = |on: &'static str| {
        Server::start(move |asked| match asked {
            "GET /api/v1/repos/o/r/contents/.forgejo/workflows" => {
                ok(r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"}]"#)
            }
            "GET /api/v1/repos/o/r/raw/.forgejo/workflows/ci.yml" if !on.is_empty() => ok(on),
            a if a.starts_with("POST") => (201, r#"{"id":7,"run_number":1,"jobs":[]}"#.to_owned()),
            _ => not_found(),
        })
    };
    for (on, said) in [
        ("on: {workflow_dispatch: {}}\n", "\"env\", which Forgejo would ignore"),
        ("", "could not read ci.yml to check the inputs"),
    ] {
        let server = file(on);
        let run = ["workflow", "run", "ci.yml", "--ref", "main", "-f", "env=prod"];
        let (code, _, stderr) = server.fjo(&run);
        assert_eq!((code, server.sent("POST").len()), (0, 1), "{on}: {stderr}");
        assert!(stderr.contains(said), "{on}: {stderr}");
    }
}

/// Bug this prevents: a script's log that says a file of secrets stopped and not which of them are
/// set by now, or advice that sets a part of the file only.
#[test]
fn a_file_of_secrets_that_is_not_all_set_says_what_became_of_each() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let file = dir.path().join("a.env");
    std::fs::write(&file, "ONE=v1\nTWO=v2\nTHREE=v3\n").expect("write the file");
    let file = file.to_str().expect("a path");
    for (group, route) in [("secret", "secrets"), ("variable", "variables")] {
        for (status, code, said) in [
            (409, 1, &["set: ONE, THREE\n", "TWO: "][..]),
            (502, 7, &["set: ONE\n", "not tried: THREE"]),
        ] {
            let refused = format!("PUT /{route}/TWO");
            let forge = Server::start(move |asked| match asked {
                a if *a == refused => (status, r#"{"message":"no"}"#.into()),
                a if a.starts_with("GET /variables/") => ok(r#"{"name":"X","data":"y"}"#),
                a if a.starts_with("PUT ") => (204, String::new()),
                _ => not_found(),
            });
            let (exit, out, err) = forge.fjo(&[group, "set", "--env-file", file]);
            assert_eq!(exit, code, "{group} {status}: {err}");
            for said in said {
                assert!(err.contains(said), "{group} {status}: {said:?}: {err}");
            }
            let again = format!(" -R o/r --env-file {file}");
            let again = err.lines().find(|l| l.contains(&again)).expect(&err);
            assert!(again.contains(&format!("fjo {group} set --host ")), "{again}");
            assert!(!format!("{out}{err}").contains("v2"), "{err}");
        }
    }
}

/// Bug this prevents: a follow in a script's log that skips the job whose log Forgejo has deleted
/// and says nothing.
#[test]
fn a_followed_job_whose_log_is_gone_is_warned_about() {
    let forge = Server::start(|asked| match asked {
        "GET /runs/7" => ok(r#"{"id":7,"status":"success"}"#),
        "GET /runs/7/jobs" => ok(format!("[{},{}]", ended(11, "build"), ended(12, "test"))),
        "GET /jobs/11" => ok(ended(11, "build")),
        "GET /jobs/12" => ok(ended(12, "test")),
        "GET /jobs/12/logs" => ok("two\n"),
        _ => not_found(),
    });
    let (exit, out, err) = forge.fjo(&["run", "logs", "7", "--follow", "-i", "1"]);
    assert_eq!((exit, out.as_str()), (0, "test\ttwo\n"), "{err}");
    assert!(err.contains("build: ended (success), but has no log to read"), "{err}");
}

/// Bug this prevents: a log that the instance keeps on another server printed by `run logs` and
/// refused by `run logs --follow`.
#[test]
fn a_log_kept_on_another_server_is_printed_and_followed() {
    let store = Server::start(|_| ok("one\n"));
    let log = format!("{}/log", store.url);
    let forge = Server::start(move |asked| match asked {
        "GET /runs/7" => ok(r#"{"id":7,"status":"success"}"#),
        "GET /runs/7/jobs" => ok(format!("[{}]", ended(11, "build"))),
        "GET /jobs/11" => ok(ended(11, "build")),
        "GET /jobs/11/logs" => (302, log.clone()),
        _ => not_found(),
    });
    for more in [&[][..], &["--follow", "-i", "1"]] {
        let (exit, out, err) = forge.fjo(&[&["run", "logs", "7"][..], more].concat());
        assert_eq!((exit, out.as_str()), (0, "one\n"), "{more:?}: {err}");
    }
    assert_eq!(store.sent("GET").len(), 2);
}

/// A job that a runner took and that passed.
fn ended(id: i64, name: &str) -> String {
    format!(r#"{{"id":{id},"name":"{name}","status":"success","task_id":{id}}}"#)
}
