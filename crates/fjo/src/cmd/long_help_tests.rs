//! The long help of every command is what `--help` prints.
//!
//! clap puts the attributes of an enum variant over those of the arguments it holds, and a doc
//! comment is one: `about` with the text and `long_about` with nothing. A command whose variant
//! had a doc comment and whose arguments had a `long_about` therefore printed one line for the
//! page someone had written. What the variant says goes in `#[command(about = "…")]`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// The value of the string literal `src` opens with, as rustc reads it.
fn literal(src: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = src.strip_prefix('"')?.chars();
    while let Some(c) = rest.next() {
        match c {
            '"' => return Some(out),
            '\\' => match rest.next()? {
                '\n' => rest = rest.as_str().trim_start().chars(),
                'n' => out.push('\n'),
                same @ ('"' | '\\') => out.push(same),
                other => panic!("teach this test the escape \\{other}"),
            },
            c => out.push(c),
        }
    }
    None
}

/// Every long help written in `src`: the literal of a `long_about`, or of the constant one names.
/// The commit it was written in cannot be asked for, so what a `long_about` holds that is neither
/// is a failure here rather than a page nobody checks.
fn long_helps(src: &str, out: &mut Vec<String>) {
    for (at, _) in src.match_indices("long_about = ") {
        let line = src[..at].rsplit('\n').next().unwrap_or_default().trim_start();
        if line.starts_with("//") {
            continue;
        }
        let value = &src[at + "long_about = ".len()..];
        if let Some(text) = literal(value) {
            out.push(text);
            continue;
        }
        let name = value.split([',', ')']).next().unwrap();
        assert!(name.ends_with("LONG_ABOUT") || name.ends_with("LONG_HELP"), "{name}");
    }
    for (at, _) in src.match_indices(": &str = ") {
        let name = src[..at].rsplit(' ').next().unwrap_or_default();
        if name.ends_with("LONG_ABOUT") || name.ends_with("LONG_HELP") {
            out.push(literal(&src[at + ": &str = ".len()..]).unwrap_or_else(|| panic!("{name}")));
        }
    }
}

fn shown(cmd: &clap::Command, out: &mut BTreeSet<String>) {
    for text in [cmd.get_long_about(), cmd.get_after_long_help()].into_iter().flatten() {
        out.insert(text.to_string());
    }
    for sub in cmd.get_subcommands() {
        shown(sub, out);
    }
}

/// Bug this prevents: `fjo repo clone --help` printing the one line of the list of commands, with
/// the page that says what the command does and shows it in use written in the source and nowhere
/// else.
#[test]
fn no_long_help_is_hidden_by_a_doc_comment() {
    let mut seen = BTreeSet::new();
    shown(&crate::cli::command(), &mut seen);
    let mut files = Vec::new();
    rust_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    let (mut checked, mut hidden) = (0, Vec::new());
    for file in files {
        if file.ends_with("long_help_tests.rs") {
            continue;
        }
        let mut texts = Vec::new();
        long_helps(&std::fs::read_to_string(&file).unwrap(), &mut texts);
        checked += texts.len();
        for text in texts.into_iter().filter(|text| !seen.contains(text)) {
            let first = text.lines().next().unwrap_or_default();
            hidden.push(format!("{}: {first}", file.display()));
        }
    }
    assert!(checked > 100, "the scan found {checked} long helps, so it no longer finds them");
    assert!(
        hidden.is_empty(),
        "{} long helps are not in `--help`. Give the variant `#[command(about = \"…\")]` in place \
         of its doc comment:\n{}",
        hidden.len(),
        hidden.join("\n"),
    );
}

/// The `fjo` command lines a help text shows: the lines indented by two spaces that start with
/// `fjo`, up to what the shell or the reader takes for itself: a pipe, a redirect, the next
/// command, or a remark after two spaces.
fn examples(text: &str) -> Vec<Vec<String>> {
    let shell = |word: &str| matches!(word, "|" | "&&" | "<" | ">" | ">>" | "\\");
    let filled = |word: String| match word.as_str() {
        "$sha" | "$(git rev-parse origin/main)" => "f36d1a7".to_owned(),
        "URL" => "https://git.example.org/o/r.git".to_owned(),
        _ => word,
    };
    text.lines()
        .filter_map(|line| line.strip_prefix("  ").filter(|line| line.starts_with("fjo ")))
        .map(|line| {
            let line = line.split("  ").next().unwrap_or(line);
            let line = line.split("; ").next().unwrap_or(line);
            let words = crate::output::pager::split_command(line).into_iter();
            words.take_while(|word| !shell(word)).map(filled).collect()
        })
        .collect()
}

/// Bug this prevents: an example in `--help` that is refused as typed, in a page nobody could see
/// until its command stopped hiding it.
#[test]
fn every_example_in_a_long_help_is_a_command_line_fjo_takes() {
    let mut seen = BTreeSet::new();
    shown(&crate::cli::command(), &mut seen);
    let (mut tried, mut refused) = (0, Vec::new());
    for argv in seen.iter().flat_map(|text| examples(text)) {
        // The first two have trees of their own, and the others are an alias being explained and
        // the shape of every command.
        if matches!(argv[1].as_str(), "raw" | "api" | "co" | "prs" | "<noun>") {
            continue;
        }
        tried += 1;
        if let Err(e) = crate::cli::command().try_get_matches_from(&argv) {
            refused.push(format!("{argv:?}: {}", e.to_string().lines().next().unwrap_or_default()));
        }
    }
    assert!(tried > 200, "{tried}");
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}
