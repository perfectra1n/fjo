//! A command that made something, printed it to a reader that has gone away, and still has a
//! failure to report.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};

use common::kept_in;

mod common;

/// What the instance answers `request`, a method and a path: every first step succeeds and every
/// later one is refused.
fn answer(request: &str) -> (u16, &'static str) {
    match request {
        "GET /api/v1/version" => (200, r#"{"version":"17.0.0"}"#),
        "POST /api/v1/admin/users" => (201, r#"{"login":"ada"}"#),
        "PATCH /api/v1/admin/users/ada" => (403, r#"{"message":"not you"}"#),
        "GET /api/v1/repos/o/r/tags" => (200, "[]"),
        "POST /api/v1/repos/o/r/releases" | "GET /api/v1/repos/o/r/releases/3" => {
            (201, r#"{"id":3,"tag_name":"v2","html_url":"http://127.0.0.1/o/r/releases/v2"}"#)
        }
        "DELETE /api/v1/repos/o/r/issues/1" | "DELETE /api/v1/repos/o/r/issues/2" => (204, ""),
        "GET /api/v1/repos/o/r/issues/1" => (200, r#"{"number":1,"title":"a"}"#),
        "POST /api/v1/repos/o/r/releases/3/assets" => (500, r#"{"message":"disk"}"#),
        _ => (404, r#"{"message":"not found"}"#),
    }
}

fn server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut first, mut line, mut length) = (String::new(), String::new(), 0);
            let _ = reader.read_line(&mut first);
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let _ = std::io::copy(&mut reader.by_ref().take(length), &mut std::io::sink());
            let target = first.rsplit_once(' ').map_or("", |(target, _)| target);
            let (status, body) = answer(target.split('?').next().unwrap_or_default());
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Bug this prevents: `SIGPIPE` ending the process while it printed the account or the release it
/// had made, before it said what had failed after that: nothing on stderr, and a status that names
/// no failure.
#[test]
fn a_reader_that_has_gone_does_not_hide_the_failure() {
    let server = server();
    let dir = tempfile::tempdir().expect("a sandbox");
    let asset = dir.path().join("b.txt");
    std::fs::write(&asset, "b").expect("an asset");
    let asset = asset.to_str().expect("a UTF-8 path");
    let user = ["admin", "user", "create", "ada", "--email", "a@x", "--password", "pw"];
    for (argv, code, said) in [
        ([&user[..], &["--prohibit-login"]].concat(), 1, "ada CAN sign in now"),
        (vec!["release", "create", "v2", asset, "-R", "o/r"], 7, "was created"),
        (vec!["release", "create", "v2", asset, "-R", "o/r", "--json", "id"], 7, "was created"),
        (vec!["api", "-i", "repos/o/r/labels/9"], 5, "404"),
        (vec!["doctor", "--offline"], 1, "checks failed"),
    ] {
        let (reader, writer) = std::io::pipe().expect("a pipe");
        drop(reader);
        let out = fjo_testenv::command(env!("CARGO_BIN_EXE_fjo"))
            .args(&argv)
            .env_clear()
            .env("PATH", "")
            .env("HOME", dir.path())
            .envs(kept_in(dir.path()))
            .env("FJO_CONFIG_DIR", dir.path())
            .env("FJO_HOST", &server)
            .env("FJO_TOKEN", "t")
            .current_dir(dir.path())
            .stdout(writer)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(std::process::Child::wait_with_output)
            .expect("fjo runs");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{argv:?}: {err}");
        assert!(err.contains(said), "{argv:?}: {err}");
        assert!(!err.contains("could not print"), "a reader that left asked for nothing: {err}");
    }
}
