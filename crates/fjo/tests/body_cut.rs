//! A connection lost partway through an answer: a network failure, whatever was reading it.

use std::io::{BufRead, BufReader, Write};

use common::kept_in;

mod common;

/// A server that promises more than it sends, and closes. Its version answers whole.
fn cutting_server() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
            let (length, body) = (1_000, r#"{"version":"17"#);
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {length}\r\nconnection: close\r\n\r\n{body}"
            );
        }
    });
    url
}

/// Bug this prevents: an answer cut short reported as a failed local file operation that a full
/// disk may explain, exit 1, so a script did not try again.
#[test]
fn an_answer_cut_short_is_a_network_failure_everywhere() {
    let server = cutting_server();
    let dir = tempfile::tempdir().expect("a sandbox");
    let file = dir.path().join("out");
    let file = file.to_str().expect("a UTF-8 path");
    for argv in [
        &["api", "version"][..],
        &["api", "-X", "POST", "repos/o/r/issues", "-f", "title=x"],
        &["api", "version", "--output", file],
        &["raw", "misc", "get-version"],
        &["repo", "view", "o/r", "--json", "id"],
        &["raw", "repo", "get-raw-file", "o", "r", "README.md", "--output", file],
    ] {
        let out = fjo_testenv::command(env!("CARGO_BIN_EXE_fjo"))
            .args(argv)
            .env_clear()
            .env("PATH", "")
            .env("HOME", dir.path())
            .envs(kept_in(dir.path()))
            .env("FJO_CONFIG_DIR", dir.path())
            .env("FJO_HOST", &server)
            .env("FJO_TOKEN", "t")
            .current_dir(dir.path())
            .output()
            .expect("fjo runs");
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(6), "{argv:?}: {said}");
        assert!(said.contains("the connection was lost partway through"), "{argv:?}: {said}");
        assert!(!said.contains("disk space"), "{argv:?}: {said}");
        // Bug this prevents: a write told only that it can be repeated, which would do it twice, or
        // told twice that it may have been done. A `POST` is told what to check.
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        let advice = "Check the result before retrying a write.";
        let post = argv.contains(&"POST");
        assert_eq!(said.contains(advice), !post, "{argv:?}: {said}");
        assert_eq!(said.contains("may have arrived: check with"), post, "{argv:?}: {said}");
        assert!(!std::path::Path::new(file).exists(), "{argv:?} left half a file");
    }
}
