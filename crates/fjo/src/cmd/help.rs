//! `fjo help` — a command's help, or one of the topics no single command owns.
//!
//! The topics are the files under `docs/topics/`, compiled in. They are the documentation, not a
//! copy of it: the page a reader finds in the repository and the text `fjo help environment`
//! prints cannot disagree, because they are the same bytes.

use std::io::Write;

use clap::Args as ClapArgs;
use forgejo_core::Result;

use super::support;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// A topic (environment, exit-codes, formatting) or a command, e.g. `pr create`
    #[arg(value_name = "TOPIC|COMMAND", num_args = 0.., trailing_var_arg = true)]
    pub words: Vec<String>,
}

/// A help topic: something every command shares, documented once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Environment,
    ExitCodes,
    Formatting,
}

impl Topic {
    pub const ALL: [Topic; 3] = [Topic::Environment, Topic::ExitCodes, Topic::Formatting];

    pub fn name(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::ExitCodes => "exit-codes",
            Self::Formatting => "formatting",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::Environment => "Environment variables and global flags",
            Self::ExitCodes => "What each exit code means",
            Self::Formatting => "--json, --csv, --jq and --template, and the dry-run report",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Environment => include_str!("../../../../docs/topics/environment.md"),
            Self::ExitCodes => include_str!("../../../../docs/topics/exit-codes.md"),
            Self::Formatting => include_str!("../../../../docs/topics/formatting.md"),
        }
    }

    pub fn find(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    if globals.wants_machine_output() {
        return Err(support::usage(
            "help is text, not a JSON document; drop --json, --jq, --template and --csv",
        ));
    }
    let text = render(&args.words)?;
    let mut out = support::writer(globals)?;
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(())
}

/// What `fjo help <words>` prints.
pub fn render(words: &[String]) -> Result<String> {
    if words.is_empty() {
        return Ok(overview());
    }
    if let [one] = words
        && let Some(topic) = Topic::find(one)
    {
        return Ok(topic.text().to_owned());
    }
    command_help(words)
}

fn overview() -> String {
    let mut text = crate::cli::command().render_long_help().to_string();
    text.push_str("\nHelp topics:\n");
    for topic in Topic::ALL {
        text.push_str(&format!("  {:<12} {}\n", topic.name(), topic.summary()));
    }
    text.push_str("\nRun `fjo help TOPIC` to read one, or `fjo help COMMAND` for a command.\n");
    text
}

/// A command's long help, rendered through the real root so the global flags are in it.
fn command_help(words: &[String]) -> Result<String> {
    let mut argv: Vec<&str> = vec!["fjo"];
    argv.extend(words.iter().map(String::as_str));
    argv.push("--help");
    match crate::cli::command().try_get_matches_from(&argv) {
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => Ok(e.render().to_string()),
        // `fjo help raw repo get`: layer 2 is built on demand, so its help comes from there.
        _ if words.first().is_some_and(|w| w == "raw" || w == "x") => raw_help(words),
        _ => Err(support::usage(format!(
            "no help topic or command `{}`. Topics: {}; `fjo help` lists the commands",
            words.join(" "),
            Topic::ALL.map(Topic::name).join(", ")
        ))),
    }
}

fn raw_help(words: &[String]) -> Result<String> {
    let group = words.get(1).map(String::as_str);
    let leaf = words.get(2).map(String::as_str);
    let mut argv: Vec<&str> = vec!["fjo"];
    argv.extend(words.iter().map(String::as_str));
    argv.push("--help");
    match crate::raw::root(group, leaf).try_get_matches_from(&argv) {
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => Ok(e.render().to_string()),
        _ => Err(support::usage(format!(
            "no command `fjo {}`; `fjo raw search WORDS` finds an operation",
            words.join(" ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    /// Bug this prevents: `fjo help <topic>` in the overview, which a shell reads as a redirect.
    #[test]
    fn the_overview_names_commands_that_paste() {
        let text = overview();
        assert!(text.contains("`fjo help TOPIC`") && !text.contains("fjo help <"), "{text}");
    }

    #[test]
    fn each_topic_prints_its_document() {
        for topic in Topic::ALL {
            let text = render(&words(topic.name())).unwrap();
            assert!(text.starts_with("# "), "{} should be a titled document", topic.name());
        }
        assert!(render(&words("environment")).unwrap().contains("FJO_ERROR_FORMAT"));
        assert!(render(&words("exit-codes")).unwrap().contains("130"));
        assert!(render(&words("formatting")).unwrap().contains("--csv"));
    }

    #[test]
    fn a_command_gets_its_own_help_with_the_globals_and_raw_works_too() {
        let text = render(&words("pr create")).unwrap();
        assert!(text.contains("--title"), "{text}");
        assert!(text.contains("--dry-run"), "the global flags are part of it: {text}");
        assert!(render(&words("raw repo get")).unwrap().contains("/repos/{owner}/{repo}"));
    }

    #[test]
    fn no_words_lists_the_commands_and_the_topics() {
        let text = render(&[]).unwrap();
        assert!(text.contains("issue"));
        assert!(text.contains("exit-codes"));
    }

    /// Bug this prevents: a variable fjo reads that `fjo help environment` never mentions, which
    /// a user can only discover by reading the source. Every `"FJO_…"`/`"FORGEJO_…"` literal in
    /// the shipping crates must appear in the topic, except the test and debug-build hooks.
    #[test]
    fn every_environment_variable_fjo_reads_is_documented() {
        const NOT_FOR_USERS: &[&str] =
            &["FJO_UPGRADE_TEST_", "FJO_ITEST", "FJO_TEST_", "FJO_COVERAGE_DIR"];
        let doc = Topic::Environment.text();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut missing = std::collections::BTreeSet::new();
        for krate in ["fjo/src", "forgejo-core/src"] {
            for path in rust_files(&root.join(krate)) {
                let text = std::fs::read_to_string(&path).unwrap();
                // Shipping code only: a test may name a variable fjo deliberately does not read.
                let shipping = text.split("#[cfg(test)]").next().unwrap_or("");
                for name in env_literals(shipping) {
                    if !NOT_FOR_USERS.iter().any(|p| name.starts_with(p)) && !doc.contains(&name) {
                        missing.insert(name);
                    }
                }
            }
        }
        assert!(missing.is_empty(), "undocumented in docs/topics/environment.md: {missing:?}");
    }

    fn rust_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(rust_files(&path));
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
        out
    }

    /// `"FJO_HOST"`-shaped string literals: a quote, the prefix, capitals and underscores, a
    /// closing quote. A prefix on its own (`"FJO_"`) is not a variable.
    fn env_literals(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (i, _) in text.match_indices('"') {
            let rest = &text[i + 1..];
            if !["FJO_", "FORGEJO_", "FJ_"].iter().any(|p| rest.starts_with(p)) {
                continue;
            }
            let name: String =
                rest.chars().take_while(|c| c.is_ascii_uppercase() || *c == '_').collect();
            if rest[name.len()..].starts_with('"') && !name.ends_with('_') {
                out.push(name);
            }
        }
        out
    }

    #[test]
    fn an_unknown_word_is_a_usage_error_naming_the_topics() {
        let e = render(&words("nosuch")).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("environment"), "{e}");
    }
}
