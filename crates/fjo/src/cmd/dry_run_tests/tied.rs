//! No command guesses which host a repository is on.
//!
//! In a checkout whose SSH remote is on a hostname that two saved hosts have, one of the two is
//! only the active one, and a repository looked up there may be somebody else's. Everything that
//! names a repository has to stop; [`Runtime::host_of`](crate::runtime::Runtime::host_of) is how a
//! command asks. Three checks find the one that does not:
//!
//! * [`no_command_asks_the_active_host_for_a_repository`] runs every command line there is a case
//!   for in such a checkout, and looks at what it asked the server for;
//! * [`every_repository_argument_has_a_command_line_here`] fails for an argument no line gives;
//! * [`a_repository_argument_is_a_repo_arg`] fails for an argument that is a repository of another
//!   type, which a command could read without asking.

use std::collections::BTreeSet;
use std::sync::Arc;

use clap::parser::ValueSource;
use forgejo_client::{meta, meta_types};
use forgejo_core::context::git::FakeGit;
use forgejo_core::types::{RepoRef, RepoSlug};

use super::{all_cases, lists, parse, transport};
use crate::args::RepoArg;
use crate::cmd::support::testing::run_argv;
use crate::runtime::testing as seam;

/// A checkout that is on either host: by a remote on the name both have.
fn tied() -> FakeGit {
    FakeGit::repo().with_branch("feature").with_remote("origin", "git@forge.test:o/r.git")
}

/// The same by two remotes, neither of which ranks above the other.
fn two_remotes() -> FakeGit {
    FakeGit::repo()
        .with_branch("feature")
        .with_remote("aa", "https://forge.test/o/r.git")
        .with_remote("bb", "https://forge.test:3000/o/r.git")
}

type Line = (&'static [&'static str], &'static [(&'static str, &'static str)]);

/// Command lines that name a repository and are nowhere else: reads that are no lists, and other
/// ways to name one.
const MORE: &[&[&str]] = &[
    &["api", "-X", "DELETE", "/api/v1/repos/o/r"],
    &["api", "repos/o/r/new-in-18"],
    &["api", "-X", "PUT", "user/starred/o/r"],
    &["api", "-X", "DELETE", "admin/unadopted/o/r"],
    &["api", "-X", "PUT", "teams/3/repos/o/r"],
    &["api", "repos/{owner}/{repo}/issues"],
    &["raw", "user", "current-put-star", "o", "r"],
    &["raw", "admin", "delete-unadopted-repository", "o", "r"],
    &["raw", "org", "add-team-repository", "3", "o", "r"],
    &["raw", "repo", "get", "o", "r"],
    &["web", "POST", "o/r/projects/3/delete"],
    &["web", "{owner}/{repo}/settings"],
    &["issue", "attachment", "download", "4"],
    &["issue", "create", "-t", "T", "-b", "x", "-p", "Roadmap"],
    &["issue", "edit", "4", "-p", "Roadmap"],
    &["milestone", "view", "m"],
    &["package", "link", "tool", "r", "--owner", "o", "--type", "generic"],
    &["pr", "attachment", "download", "4"],
    &["pr", "backport", "4", "--to", "release/1"],
    &["pr", "checks", "4", "--watch"],
    &["pr", "checkout", "4"],
    &["pr", "clean", "4"],
    &["pr", "diff", "4", "--stat"],
    &["pr", "edit", "4", "--remove-project"],
    &["pr", "edit", "4", "--add-reviewer", "o/reviewers"],
    &["pr", "list", "--local"],
    &["pr", "merge", "4", "--auto"],
    &["pr", "review", "4", "--pending", "--line", "f:1=x"],
    &["pr", "review", "list", "4"],
    &["pr", "review", "view", "4", "--review", "9"],
    &["pr", "review", "submit", "4", "--comment"],
    &["repo", "view", "o/r"],
    &["repo", "sync", "o/r", "--source", "o/s"],
    &["repo", "create", "new", "--from-template", "o/r", "--private"],
];

fn lines() -> Vec<Line> {
    // Their file is not there; each of their commands has a case without one.
    let no_file = |argv: &&'static [&'static str]| !argv.iter().any(|w| w.ends_with("-file"));
    let cases = all_cases().into_iter().map(|c| (c.argv, c.reads));
    let more = MORE.iter().map(|argv| (*argv, &[][..]));
    cases.chain(lists::lines()).chain(more).filter(|(argv, _)| no_file(argv)).collect()
}

/// Commands that ask for a repository the server named, not the user: it is where that server is.
const NAMED_BY_THE_SERVER: &[&str] = &["stopwatch stop", "stopwatch cancel"];

/// What `argv` asked for in a tied checkout, and how it ended.
fn asked(
    argv: &[&str],
    reads: Line,
    checkout: fn() -> FakeGit,
) -> (Vec<String>, forgejo_core::Result<()>) {
    seam::tie();
    let fake = Arc::new(transport(reads.1));
    let result = run_argv(argv, fake.clone(), checkout);
    let calls = fake.calls().into_iter().map(|c| format!("{} {}", c.method, c.path)).collect();
    (calls, result)
}

fn names_a_repository(call: &str) -> bool {
    let (method, path) = call.split_once(' ').expect("METHOD PATH");
    match path.strip_prefix("/api/v1") {
        Some(path) => meta_types::names_repository(meta::OPS, method, path),
        None => path.starts_with("/o/r"),
    }
}

/// Bug this prevents: a command that reaches the active host with a repository it was given, or
/// took from the checkout, without asking whether that is where the repository is: `admin adopt
/// delete o/r` erased the directory of another instance's.
#[test]
fn no_command_asks_the_active_host_for_a_repository() {
    in_a_checkout(tied);
}

/// The same in a checkout with two remotes of one rank, each on its own instance.
#[test]
fn no_command_asks_the_active_host_when_two_remotes_disagree() {
    in_a_checkout(two_remotes);
}

fn in_a_checkout(checkout: fn() -> FakeGit) {
    let mut wrong = Vec::new();
    for line in lines() {
        let said = line.0.join(" ");
        let (calls, result) = asked(line.0, line, checkout);
        if calls.iter().any(|c| names_a_repository(c))
            && !NAMED_BY_THE_SERVER.iter().any(|leaf| said.starts_with(leaf))
        {
            wrong.push(format!("{said}: {calls:?}"));
        }
        if MORE.contains(&line.0) {
            let refused = result.is_err_and(|e| e.kind().tie().is_some());
            if !refused || !calls.is_empty() {
                wrong.push(format!("{said}: not refused, {calls:?}"));
            }
        }
        // The same about a typed `-R`, which a command may read for itself.
        if !line.0.contains(&"-R") && !matches!(line.0[0], "raw" | "api" | "web") {
            let argv = [line.0, &["-R", "o/r"]].concat();
            let (calls, _) = asked(&argv, line, checkout);
            if !calls.is_empty() {
                wrong.push(format!("{said} -R o/r: {calls:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The arguments of every leaf, each with the leaf's path.
fn arguments() -> Vec<(String, clap::Arg)> {
    fn walk(cmd: &clap::Command, path: &str, out: &mut Vec<(String, clap::Arg)>) {
        for sub in cmd.get_subcommands().filter(|s| s.get_name() != "help") {
            let path = format!("{path} {}", sub.get_name()).trim_start().to_owned();
            out.extend(sub.get_arguments().map(|a| (path.clone(), a.clone())));
            walk(sub, &path, out);
        }
    }
    let mut out = Vec::new();
    walk(&crate::cli::command(), "", &mut out);
    out.retain(|(_, a)| a.get_id() != crate::global::REPO);
    out
}

fn is<T: 'static>(arg: &clap::Arg) -> bool {
    arg.get_value_parser().type_id() == std::any::TypeId::of::<T>()
}

/// Bug this prevents: a new command with a repository argument that no test runs in a tied
/// checkout.
#[test]
fn every_repository_argument_has_a_command_line_here() {
    let mut given = BTreeSet::new();
    for (argv, _) in lines().into_iter().filter(|(argv, _)| argv[0] != "raw") {
        let parsed = parse(argv);
        let leaf = parsed.leaf();
        for id in leaf.ids().filter(|id| {
            leaf.try_contains_id(id.as_str()).unwrap_or(false)
                && leaf.value_source(id.as_str()) == Some(ValueSource::CommandLine)
        }) {
            given.insert((parsed.leaf_path(), id.to_string()));
        }
    }
    let missing: Vec<_> = arguments()
        .into_iter()
        .filter(|(_, arg)| is::<RepoArg>(arg))
        .map(|(leaf, arg)| (leaf, arg.get_id().to_string()))
        .filter(|arg| !given.contains(arg))
        .collect();
    assert!(missing.is_empty(), "add a line to MORE for each: {missing:?}");
}

/// Repositories that are not looked up, so where they are does not matter.
const NOT_LOOKED_UP: &[(&str, &str)] = &[("status", "exclude")];

/// Bug this prevents: a repository taken as a [`RepoRef`], a [`RepoSlug`] or text, whose owner and
/// name a command can use without asking which host it is on. [`RepoArg::complete`] cannot be
/// called without.
#[test]
fn a_repository_argument_is_a_repo_arg() {
    let wrong: Vec<_> = arguments()
        .into_iter()
        .filter(|(leaf, arg)| {
            let names = arg.get_value_names().filter(|_| arg.get_action().takes_values());
            let named = names.unwrap_or_default().iter().any(|n| {
                let n = n.to_ascii_uppercase();
                n.contains("OWNER/") || n.contains("REPO")
            });
            (is::<RepoRef>(arg) || is::<RepoSlug>(arg) || (named && !is::<RepoArg>(arg)))
                && !NOT_LOOKED_UP.contains(&(leaf.as_str(), arg.get_id().as_str()))
        })
        .map(|(leaf, arg)| format!("{leaf}: {} {:?}", arg.get_id(), arg.get_value_names()))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
