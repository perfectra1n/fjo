//! A scan for tests that start git or fjo without [`fjo_testenv::command`], and a check that the
//! helper knows every variable git does.

use std::path::{Path, PathBuf};

/// Programs that start others, or are git, and so get no variables they should not have.
const PROGRAMS: [&str; 5] = [r#""git""#, r#""sh""#, r#""bash""#, r#""env""#, r#""xargs""#];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Whether `line` starts one of [`PROGRAMS`], or something it does not name on the spot, which may
/// be fjo. A program named there that starts nothing else (`curl`, `head`) needs no helper.
fn starts_past_the_helper(line: &str) -> bool {
    let line = line.trim_start();
    if line.starts_with("//") {
        return false;
    }
    let named = |rest: &str| {
        rest.starts_with('"') && !PROGRAMS.iter().any(|program| rest.starts_with(program))
    };
    line.contains("Command::cargo_bin(")
        // An `ExecCommand` runs in the container.
        || line.replace("ExecCommand", "").split("Command::new(").skip(1).any(|rest| !named(rest))
}

/// The lines of `source`, numbered from 1, that only a test build has: all of a file of tests, and
/// what follows the `#[cfg(test)]` module that ends another.
fn test_lines(path: &Path, source: &str) -> Vec<(usize, String)> {
    let tests_only = path.components().any(|part| {
        let part = part.as_os_str().to_string_lossy();
        part == "tests" || part.ends_with("tests.rs") || part.ends_with("_tests")
    }) || path.ends_with("support/testing.rs")
        || path.ends_with("steps/replay.rs")
        || path.components().any(|part| part.as_os_str() == "fjo-itest");
    let mut inside = tests_only;
    let mut attribute = false;
    let mut out = Vec::new();
    for (n, line) in source.lines().enumerate() {
        inside |= attribute && line.starts_with("mod ") && line.ends_with('{');
        attribute = line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test");
        if inside {
            out.push((n + 1, line.to_owned()));
        }
    }
    out
}

#[test]
fn every_test_starts_git_and_fjo_through_the_helper() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = here.join("..").canonicalize().expect("the crates");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("the crates").flatten() {
        if entry.file_name() != "fjo-testenv" {
            rust_files(&entry.path().join("tests"), &mut files);
            rust_files(&entry.path().join("src"), &mut files);
        }
    }

    let (mut found, mut with_tests) = (Vec::new(), 0);
    for file in files {
        // Its `Command` is the text of one, for a message.
        if file.ends_with("forgejo-core/src/error/render.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&file).expect("a readable source");
        let lines = test_lines(file.strip_prefix(&crates).expect("inside"), &source);
        with_tests += usize::from(!lines.is_empty());
        for (n, line) in lines {
            if starts_past_the_helper(&line) {
                found.push(format!("{}:{n}: {}", file.display(), line.trim()));
            }
        }
    }
    assert!(with_tests > 150, "the scan found only {with_tests} files with tests");
    assert!(found.is_empty(), "start it with `fjo_testenv::command`:\n{}", found.join("\n"));
}

#[test]
fn the_scan_knows_the_ways_to_start_a_program() {
    for bad in [
        r#"Command::new("git")"#,
        r#"std::process::Command::new("sh").args(["-c", &line])"#,
        "let mut fjo = Command::new(&exe)",
        r#"Command::new(env!("CARGO_BIN_EXE_fjo"))"#,
        "StdCommand::new(fjo_bin())",
        r#"Command::cargo_bin("fjo")"#,
    ] {
        assert!(starts_past_the_helper(bad), "{bad}");
    }
    for good in [
        r#"Command::new("curl")"#,
        r#"clap::Command::new("t")"#,
        r#"fjo_testenv::command(&exe)"#,
        r#"// Command::new("git")"#,
        ".exec(ExecCommand::new(cmd))",
    ] {
        assert!(!starts_past_the_helper(good), "{good}");
    }
    let source = "fn run() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
    let of = |path: &str| test_lines(Path::new(path), source).len();
    assert_eq!(of("fjo/src/a.rs"), 3);
    assert_eq!(of("fjo/tests/a.rs"), 5);
}

/// A variable a newer git adds is reported here rather than let through.
#[test]
fn every_variable_git_calls_local_is_taken_away() {
    let out =
        fjo_testenv::git().args(["rev-parse", "--local-env-vars"]).output().expect("git runs");
    assert!(out.status.success());
    let all = String::from_utf8(out.stdout).expect("names");
    let missing: Vec<&str> =
        all.lines().filter(|var| !fjo_testenv::REPOSITORY_VARS.contains(var)).collect();
    assert!(missing.is_empty(), "add {missing:?} to REPOSITORY_VARS");
}
