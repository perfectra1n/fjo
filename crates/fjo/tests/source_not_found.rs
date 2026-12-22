//! A source scan for "did the server answer not found" decided by matching the 404 `ErrorKind`s
//! by hand.
//!
//! `forgejo_core::Error::not_found` is the one place that reads a 404: it names the case
//! (`NotFound::{Object, Unprobed, Repository, Route}`), and `is_not_found` / `answered_not_found`
//! are its two common readings. A command that matches `ResourceNotFound { .. }`,
//! `RepoNotFound { .. }` or `RouteNotFound { .. }` itself picks its own subset of the shapes, and
//! the copies drift apart: that is how five slightly different predicates came to exist.
//!
//! The rule, for the `fjo` crate's shipping code (test modules are exempt, since they assert on
//! the kind a command returned): no pattern on those three variants. Building one (`Error::new(
//! ErrorKind::ResourceNotFound { kind, id, .. })` with its fields) is not a pattern and is fine.
//! A match that means it anyway is marked with an `// allow(not-found-match): <why>` comment on
//! the line before.

use std::path::{Path, PathBuf};

const ALLOW: &str = "// allow(not-found-match):";
const VARIANTS: [&str; 3] = ["ResourceNotFound", "RepoNotFound", "RouteNotFound"];

/// `src` with every inline test module (`#[cfg(…test…)] mod NAME { … }`) blanked out: what ships,
/// on the lines it is on. A declaration of a test module in its own file (`#[cfg(test)] mod
/// tests;`) holds nothing to blank; the file it names is skipped as a test file.
fn shipping(src: &str) -> String {
    let mut out = String::new();
    // Whether the lines since the last item gate it to tests, and the indentation of the test
    // module being skipped. rustfmt puts a module's closing brace in the module's own column.
    let mut gated = false;
    let mut inside: Option<usize> = None;
    for line in src.lines() {
        let code = line.trim();
        let indent = line.len() - line.trim_start().len();
        if let Some(module) = inside {
            if code == "}" && indent == module {
                inside = None;
            }
        } else if gated && opens_a_module(code) {
            inside = (!code.ends_with('}')).then_some(indent);
        } else {
            out.push_str(line);
        }
        out.push('\n');
        if code.starts_with("#[") {
            gated |= gates_to_tests(code);
        } else if !code.is_empty() && !code.starts_with("//") {
            gated = false;
        }
    }
    out
}

/// Whether an attribute is a `cfg` that names `test`: `#[cfg(test)]`, `#[cfg(all(test, unix))]`.
fn gates_to_tests(attribute: &str) -> bool {
    attribute.strip_prefix("#[cfg(").is_some_and(|cfg| {
        !cfg.contains("not(test") && cfg.split(|c: char| !c.is_alphanumeric()).any(|w| w == "test")
    })
}

/// Whether `code` opens an inline module (`mod NAME {`, whatever its visibility) rather than
/// declaring one (`mod NAME;`).
fn opens_a_module(code: &str) -> bool {
    let words = code.split_whitespace().position(|word| word == "mod");
    words.is_some_and(|at| at <= 1) && code.contains('{')
}

/// The 1-based lines of `src` holding a pattern on one of [`VARIANTS`]: the variant's name, then
/// braces whose contents end in `..` (a constructor names every field it sets, a pattern ends
/// in `..`).
fn hand_matches(src: &str) -> Vec<usize> {
    let code = shipping(src);
    let code = code.as_str();
    let lines: Vec<&str> = code.lines().collect();
    let mut found = Vec::new();
    for variant in VARIANTS {
        for (at, _) in code.match_indices(variant) {
            let rest = code[at + variant.len()..].trim_start();
            let Some(inner) = rest.strip_prefix('{') else { continue };
            let Some(close) = inner.find('}') else { continue };
            if !inner[..close].trim_end().ends_with("..") {
                continue;
            }
            let line = code[..at].matches('\n').count();
            let allowed =
                line.checked_sub(1).is_some_and(|p| lines[p].trim_start().starts_with(ALLOW));
            if !allowed {
                found.push(line + 1);
            }
        }
    }
    found.sort_unstable();
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "generated" && name != "tests" && name != "snapshots" {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && name != "tests.rs" {
            out.push(path);
        }
    }
}

/// Bug this prevents: a command deciding "the server answered not found" with its own match on
/// the 404 kinds, which drifts from every other command's. It goes through `Error::not_found`.
#[test]
fn no_command_matches_the_not_found_kinds_by_hand() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 100, "the scan found only {} files under {}", files.len(), src.display());
    let mut bad = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("readable source");
        for line in hand_matches(&text) {
            bad.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        bad.is_empty(),
        "these lines match a 404 ErrorKind by hand; read it with `err.not_found()` (`NotFound::…`), \
         `err.is_not_found()` or `err.answered_not_found()` instead (or mark a meant one \
         `{ALLOW} <why>`):\n{}",
        bad.join("\n")
    );
}

/// Bug this prevents: the scan stopping at the first test module, so that every line after it (or
/// after the declaration of one in its own file) went unread.
#[test]
fn the_scan_goes_on_after_a_test_module() {
    let hit = "    matches!(e.kind(), ErrorKind::ResourceNotFound { .. })";
    let fixture = [
        "#[cfg(test)]",                  // 1
        "mod x;",                        // 2
        "fn f(e: &Error) -> bool {",     // 3
        hit,                             // 4: a match
        "}",                             // 5
        "#[cfg(all(test, unix))]",       // 6
        "// why",                        // 7
        "pub(crate) mod tests {",        // 8
        "    fn t(e: &Error) -> bool {", // 9
        hit,                             // 10: a test's own
        "    }",                         // 11
        "}",                             // 12
        "fn g(e: &Error) -> bool {",     // 13
        hit,                             // 14: a match
        "}",                             // 15
        "#[cfg(not(test))]",             // 16
        "mod ships {",                   // 17
        hit,                             // 18: a match
        "}",                             // 19
    ]
    .join("\n");
    assert_eq!(hand_matches(&fixture), [4, 14, 18]);
}

/// The scan fires on the shapes it exists for and on nothing else.
#[test]
fn the_scan_tells_a_hand_match_from_a_construction() {
    let fixture = [
        "fn f(e: &Error) -> bool {",                                  // 1
        "    matches!(e.kind(), ErrorKind::ResourceNotFound { .. })", // 2: a match
        "}",                                                          // 3
        "fn g(e: &Error) -> bool {",                                  // 4
        "    matches!(e.kind(), ErrorKind::RepoNotFound { probed: false, .. })", // 5: a match
        "}",                                                          // 6
        "fn h() -> Error {",                                          // 7
        "    Error::new(ErrorKind::ResourceNotFound { kind, id, slug: None, org: None, server_message: None })", // 8
        "}",                                                            // 9
        "fn i(e: &Error) -> bool {",                                    // 10
        "    // allow(not-found-match): the one place that classifies", // 11
        "    matches!(e.kind(), ErrorKind::RouteNotFound { .. })",      // 12
        "}",                                                            // 13
        "#[cfg(test)]",                                                 // 14
        "mod tests {",                                                  // 15
        "    fn t(e: &Error) { assert!(matches!(e.kind(), ErrorKind::RouteNotFound { .. })) }", // 16
        "}", // 17
    ]
    .join("\n");
    assert_eq!(hand_matches(&fixture), [2, 5]);
}
