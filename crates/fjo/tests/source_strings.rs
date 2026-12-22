//! A source scan for string literals that wrap without a `\`.
//!
//! A literal broken over two lines keeps the newline and the next line's indentation unless the
//! first line ends in `\`. Written as a continuation, that is a message with a line break and a
//! run of spaces in the middle of a sentence; joined back onto one line by an editor, it is the
//! same run of spaces with no line break. Neither shows up in a test that only looks for a word.
//!
//! The rule: a non-raw string literal that does not open with `"\` followed by a line break (the
//! shape of a help text, whose lines are meant) must end every line inside it with `\` when the
//! next line starts with whitespace. Raw strings are exempt: their line breaks are always meant.
//! A literal that means it anyway is marked with an `// allow(string-continuation): <why>` comment
//! on the line before the one it opens on.

use std::path::{Path, PathBuf};

const ALLOW: &str = "// allow(string-continuation):";

/// One string literal: where its body starts in the source and the body itself.
struct Literal<'a> {
    start: usize,
    raw: bool,
    body: &'a str,
}

/// Every string literal in `src`, skipping comments and char literals. Byte strings count as
/// strings. Good enough for this workspace's source, not a Rust lexer.
fn literals(src: &str) -> Vec<Literal<'_>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let ident =
        |at: usize| at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
    while i < bytes.len() {
        let rest = &src[i..];
        if rest.starts_with("//") {
            i += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            let mut depth = 0;
            while i < bytes.len() {
                if src[i..].starts_with("/*") {
                    depth += 1;
                    i += 2;
                } else if src[i..].starts_with("*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if let Some((open, hashes)) = raw_opening(rest).filter(|_| !ident(i)) {
            let close = format!("\"{}", "#".repeat(hashes));
            let body_start = i + open;
            let len = src[body_start..].find(&close).expect("a closed raw string");
            out.push(Literal {
                start: body_start,
                raw: true,
                body: &src[body_start..body_start + len],
            });
            i = body_start + len + close.len();
        } else if bytes[i] == b'\'' {
            i += char_literal(rest).unwrap_or(1);
        } else if bytes[i] == b'"' {
            let mut j = i + 1;
            while bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            out.push(Literal { start: i + 1, raw: false, body: &src[i + 1..j] });
            i = j + 1;
        } else {
            i += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

/// The length of `r"`, `r#"`, `br##"`… and its number of `#`, when `rest` opens a raw string.
fn raw_opening(rest: &str) -> Option<(usize, usize)> {
    let after_b = rest.strip_prefix('b').unwrap_or(rest);
    let after_r = after_b.strip_prefix('r')?;
    let hashes = after_r.len() - after_r.trim_start_matches('#').len();
    after_r[hashes..].starts_with('"').then(|| (rest.len() - after_r.len() + hashes + 1, hashes))
}

/// The length of a char literal at the start of `rest` (`'a'`, `'\n'`, `'\''`, `'\u{1F600}'`),
/// or `None` for a lifetime.
fn char_literal(rest: &str) -> Option<usize> {
    let inner = &rest[1..];
    let len = if let Some(escaped) = inner.strip_prefix('\\') {
        1 + escaped.find('\'')?
    } else {
        inner.chars().next()?.len_utf8()
    };
    inner[len..].starts_with('\'').then_some(len + 2)
}

/// The lines (1-based) of `src` on which a literal wraps without a `\`.
fn broken(src: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for lit in literals(src) {
        if lit.raw || lit.body.starts_with("\\\n") || !lit.body.contains('\n') {
            continue;
        }
        let opens_on = src[..lit.start].matches('\n').count();
        let previous = opens_on.checked_sub(1).and_then(|n| src.lines().nth(n));
        if previous.is_some_and(|line| line.trim_start().starts_with(ALLOW)) {
            continue;
        }
        let lines: Vec<&str> = lit.body.split('\n').collect();
        for (k, pair) in lines.windows(2).enumerate() {
            if !pair[0].ends_with('\\') && pair[1].starts_with([' ', '\t']) {
                found.push(opens_on + k + 2);
            }
        }
    }
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "generated" && name != "target" {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Bug this prevents: a message wrapped onto a second line without a `\`, which prints a line
/// break and a run of indentation in the middle of a sentence.
#[test]
fn no_string_literal_wraps_without_a_backslash() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    rust_files(&crates, &mut files);
    assert!(
        files.len() > 100,
        "the scan found only {} files under {}",
        files.len(),
        crates.display()
    );
    let mut bad = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).expect("readable source");
        for line in broken(&src) {
            bad.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(
        bad.is_empty(),
        "these lines continue a string literal whose previous line does not end in `\\`; end \
         it with `\\` (or mark a meant line break `{ALLOW} <why>`):\n{}",
        bad.join("\n")
    );
}

/// The scan fires on the shape it exists for and on nothing else.
#[test]
fn the_scan_tells_a_broken_continuation_from_a_meant_one() {
    let fixture = [
        "let a = \"one \\",     // 1
        "         two\";",      // 2: fine
        "let b = \"one",        // 3
        "         two\";",      // 4: broken
        "let c = \"\\",         // 5
        "Help text.",           // 6
        "  fjo x   # meant\";", // 7: a help text's lines are meant
        "let d = r#\"raw",      // 8
        "    kept\"#;",         // 9: raw
        "// allow(string-continuation): a fixture",
        "let e = \"one", // 11
        "    two\";",    // 12: allowed
        "let f = '\"'; let g = \"x",
        "   y\"; // a quote in a char literal does not open a string",
        "/* \"not",
        "   a string\" */ let h = b\"bytes",
        "  too\";",
    ]
    .join("\n");
    assert_eq!(broken(&fixture), [4, 14, 17]);
}

/// Bug this prevents: a table row that says "see 11 below" in a document whose sections stop at
/// 10. A numbered reference names a section the document has.
#[test]
fn a_numbered_reference_in_the_docs_has_its_section() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    let mut found = 0;
    for entry in std::fs::read_dir(&docs).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for said in text.split(" below").filter_map(|before| before.rsplit_once("ee ")) {
            let Ok(number) = said.1.parse::<u32>() else { continue };
            found += 1;
            let section = format!("\n## {number}. ");
            assert!(text.contains(&section), "{}: see {number} below", path.display());
        }
    }
    assert!(found > 0, "no numbered reference found: this test reads nothing");
}
