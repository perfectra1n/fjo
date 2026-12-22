//! `fjo schema` against what every command really lists.
//!
//! Bare `--json` is answered before any request, with no host and no token, so every porcelain
//! leaf can be asked for its fields in a sandbox. This runs all of them and holds `fjo schema`'s
//! table to the answers: a command that lists fields must have a row, and the row must list the
//! same names in the same order. A row for a command that lists none is a failure too.

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;

mod common;
use common::kept_in;

/// Every porcelain leaf, and every group that is a command itself.
fn leaves() -> Vec<String> {
    fn collect(cmd: &clap::Command, path: String, out: &mut Vec<String>) {
        let mut children = cmd.get_subcommands().filter(|c| c.get_name() != "help").peekable();
        if children.peek().is_none() {
            out.push(path);
            return;
        }
        // A group that does something on its own is a command as well (`fjo ci`).
        if !cmd.is_subcommand_required_set() {
            out.push(path.clone());
        }
        for sub in children {
            collect(sub, format!("{path} {}", sub.get_name()), out);
        }
    }
    let root = fjo::cli::command();
    let mut out = Vec::new();
    for group in root.get_subcommands() {
        if matches!(group.get_name(), "api" | "web" | "raw" | "help") {
            continue;
        }
        collect(group, group.get_name().to_owned(), &mut out);
    }
    out
}

/// A value clap accepts for an argument with these value names: `1` for most, since most are
/// numbers or free text, and a value of the right shape for the ones parsed into a type.
fn placeholder(names: Option<&[clap::builder::Str]>) -> &'static str {
    match names.and_then(<[_]>::first).map(clap::builder::Str::as_str) {
        Some("DURATION") => "1h",
        Some("OWNER/NAME") => "o/r",
        _ => "1",
    }
}

/// A placeholder for each argument `leaf` requires, and for one member of each required group,
/// so that clap accepts the line and the command itself answers `--json`.
fn required_args(leaf: &str) -> Vec<String> {
    // Kept, since finding them builds the whole command line and a test asks for each leaf's
    // several times.
    static FOUND: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());
    let kept = FOUND.lock().expect("no test panics here").get(leaf).cloned();
    kept.unwrap_or_else(|| {
        let args = find_required_args(leaf);
        FOUND.lock().expect("no test panics here").insert(leaf.to_owned(), args.clone());
        args
    })
}

fn find_required_args(leaf: &str) -> Vec<String> {
    let mut cmd = fjo::cli::command();
    // A group declared from its arguments (`group = "where"`) has no members until this.
    cmd.build();
    for word in leaf.split(' ') {
        cmd = cmd.find_subcommand(word).unwrap_or_else(|| panic!("{leaf}")).clone();
    }
    let mut required: Vec<&clap::Arg> =
        cmd.get_arguments().filter(|a| a.is_required_set()).collect();
    for group in cmd.get_groups().filter(|g| g.is_required_set()) {
        if let Some(first) = group.get_args().next()
            && let Some(arg) = cmd.get_arguments().find(|a| a.get_id() == first)
        {
            required.push(arg);
        }
    }
    let mut out = Vec::new();
    for arg in required {
        let value = arg.get_possible_values().first().map_or_else(
            || placeholder(arg.get_value_names()).to_owned(),
            |v| v.get_name().to_owned(),
        );
        let takes_value = arg.get_num_args().is_none_or(|n| n.takes_values());
        match arg.get_long() {
            Some(long) if takes_value => out.extend([format!("--{long}"), value]),
            Some(long) => out.push(format!("--{long}")),
            None => out.push(value),
        }
    }
    // Clap does not tell which are required unless another is given (a NAME, or its --id).
    let argv = ["fjo".to_owned()].into_iter().chain(out.clone());
    let refused = cmd.clone().try_get_matches_from(argv).err();
    if refused.is_some_and(|e| e.kind() == clap::error::ErrorKind::MissingRequiredArgument) {
        out.push("1".to_owned());
    }
    out
}

/// Clap must accept the line [`listed`] runs. Otherwise its refusal would read as "this command
/// lists nothing", and a leaf whose placeholders went stale would drop out of the test unnoticed.
#[test]
fn every_commands_placeholder_arguments_parse() {
    let refused: Vec<String> = leaves()
        .iter()
        .filter_map(|leaf| {
            let argv = ["fjo"].into_iter().chain(leaf.split(' ')).map(str::to_owned);
            let argv = argv.chain(required_args(leaf)).chain(["--json".to_owned()]);
            let e = fjo::cli::command().try_get_matches_from(argv).err()?;
            Some(format!("{leaf}: {}", e.render()))
        })
        .collect();
    assert!(refused.is_empty(), "extend `required_args`:\n{}", refused.join("\n"));
}

/// `fjo <leaf> <its placeholders> <flags>` in a sandbox with no host, no token and no terminal.
fn answer(leaf: &str, flags: &[&str], dir: &std::path::Path) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fjo"));
    c.current_dir(dir)
        .env("FJO_CONFIG_DIR", dir)
        .env("FJO_CREDENTIAL_STORE", "env")
        .envs(kept_in(dir));
    for var in ["FJO_HOST", "FORGEJO_HOST", "FJ_FALLBACK_HOST", "FJO_TOKEN", "FORGEJO_TOKEN"] {
        c.env_remove(var);
    }
    c.args(leaf.split(' ')).args(required_args(leaf)).args(flags);
    c.stdin(std::process::Stdio::null()).output().expect("fjo runs")
}

/// What `fjo <leaf> --json` lists, or `None` when it lists nothing (an error, or no table).
fn listed(leaf: &str, dir: &std::path::Path) -> Option<Vec<String>> {
    let out = answer(leaf, &["--json"], dir);
    let names: Vec<String> =
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect();
    (out.status.success() && !names.is_empty()).then_some(names)
}

fn schema_names(leaf: &str) -> Option<Vec<String>> {
    fjo::cmd::schema::SCHEMA
        .iter()
        .find(|(l, _)| *l == leaf)
        .map(|(_, fields)| fields.specs().iter().map(|s| s.name.to_owned()).collect())
}

#[test]
fn fjo_schema_agrees_with_every_commands_bare_json() {
    let dir = tempfile::tempdir().expect("a sandbox");
    let mut problems = Vec::new();
    for leaf in leaves() {
        match (listed(&leaf, dir.path()), schema_names(&leaf)) {
            (Some(got), Some(want)) if got != want => {
                problems.push(format!("{leaf}: lists {got:?} but fjo schema says {want:?}"));
            }
            (Some(_), None) => problems.push(format!("{leaf}: lists --json fields but has no row")),
            (None, Some(_)) => {
                problems.push(format!("{leaf}: has a row but lists no --json fields"))
            }
            _ => {}
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Commands with no field list whose document `--jq` still reaches.
const FILTERED_ONLY: &[&str] = &["admin adopt list", "ci watch", "schema"];

/// Commands that answer with what to run instead, whatever output flag they are given.
const EXPLAINED: &[&str] = &["git-hook delete", "search code", "secret get"];

/// Bug this prevents: a command that prints no document taking `--json` or `--jq`, doing its
/// write, and printing nothing for the script that asked. A command either has a row in
/// `fjo schema` or refuses every output flag, by name, before it looks for a host.
#[test]
fn a_command_without_a_document_refuses_every_output_flag() {
    let dir = tempfile::tempdir().expect("a sandbox");
    let mut problems = Vec::new();
    for leaf in leaves() {
        if schema_names(&leaf).is_some() || FILTERED_ONLY.contains(&leaf.as_str()) {
            continue;
        }
        for flags in
            [&["--json"][..], &["--json", "id"], &["--csv", "id"], &["--jq", "."], &["-t", "x"]]
        {
            let out = answer(&leaf, flags, dir.path());
            let said = String::from_utf8_lossy(&out.stderr);
            let flag = if flags[0] == "-t" { "--template" } else { flags[0] };
            let refusal = said.lines().next().unwrap_or_default();
            let named =
                refusal.ends_with(&format!("; drop {flag}")) || EXPLAINED.contains(&leaf.as_str());
            if out.status.code() != Some(2) || !out.stdout.is_empty() || !named {
                problems.push(format!("{leaf} {}: {:?} {said}", flags.join(" "), out.status));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
