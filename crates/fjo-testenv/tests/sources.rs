//! A scan for tests that start git or fjo without [`fjo_testenv::command`].

use std::path::{Path, PathBuf};

/// The ways to start one of them that keep the caller's repository variables.
const SPELLINGS: [&str; 5] = [
    r#"new("git")"#,
    "Command::cargo_bin(",
    r#"Command::new(env!("CARGO_BIN_EXE"#,
    "Command::new(fjo_bin(",
    "Command::new(fjo_itest::fjo_bin(",
];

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

#[test]
fn every_test_starts_git_and_fjo_through_the_helper() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates = here.join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("the crates").flatten() {
        if entry.file_name() != "fjo-testenv" {
            rust_files(&entry.path().join("tests"), &mut files);
        }
    }
    rust_files(&crates.join("fjo-itest/src"), &mut files);
    // Unit tests, beside code whose own git does go by the variables.
    files.push(crates.join("forgejo-core/src/dry_run.rs"));
    assert!(files.len() > 30, "the scan found only {} files", files.len());

    let mut found = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).expect("a readable source");
        for (n, line) in source.lines().enumerate() {
            if SPELLINGS.iter().any(|s| line.contains(s)) {
                found.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(found.is_empty(), "start it with `fjo_testenv::command`:\n{}", found.join("\n"));
}
