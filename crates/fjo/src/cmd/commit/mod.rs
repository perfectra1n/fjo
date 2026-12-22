//! `fjo commit` — commits: list, view, diff, compare, CI status, and the pull request that
//! merged one, and the git note on one.
//!
//! Every verb but `compare` and `pr` takes an optional REF (a branch, a tag or a commit SHA,
//! resolved by the server), and without one acts on the commit [`target`] says you are on.
//! `commit status` shares the table and the exit codes of `fjo pr checks` through
//! [`crate::cmd::status_checks`], and `commit diff` shares how `fjo pr diff` shows a diff through
//! [`crate::cmd::diff_view`].

pub mod compare;
pub mod diff;
pub mod list;
pub mod note;
pub mod pr;
pub mod status;
pub mod target;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::fields;
use forgejo_core::error::Result;
use forgejo_core::types::{CommitSha, sha};
use forgejo_model::Commit;

use crate::cmd::support::render::{Blank, ago};
use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;
use crate::output::Table;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Commits: list, view, diff, compare, CI status.

Without a REF, a verb acts on the branch you are on as the server has it, or on the commit a
detached HEAD is at. Outside a checkout of the repository, it acts on the default branch.
HEAD as a REF is the commit checked out here, which must have been pushed. Where a branch and a
tag have one name, heads/NAME is the branch and tags/NAME the tag.

  fjo commit list -L 5
  fjo commit view v1.2.0
  fjo commit diff f36d1a7
  fjo commit compare main...feature
  fjo commit status main
  fjo commit pr f36d1a7
  fjo commit note set f36d1a7 -m 'Reverted in v1.2.1'")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "List commits, newest first")]
    List(list::Args),
    #[command(about = "Show a commit: author, signature, stats, message and files")]
    View(view::Args),
    #[command(about = "Show a commit's diff, or its patch")]
    Diff(diff::Args),
    #[command(about = "List the commits one ref has that another has not")]
    Compare(compare::Args),
    #[command(about = "Show a commit's CI checks; exits 1 when one failed, 8 while one is pending")]
    Status(status::Args),
    #[command(about = "Show the pull request that was merged as a commit")]
    Pr(pr::Args),
    /// Show, set and remove the git note on a commit
    Note {
        #[command(subcommand)]
        command: note::Cmd,
    },
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) => FieldTable::Model(fields::FIELDS_COMMIT),
            Self::Compare(_) => FieldTable::Model(fields::FIELDS_COMPARE),
            Self::Status(_) => FieldTable::Model(fields::FIELDS_COMBINED_STATUS),
            Self::Pr(_) => FieldTable::Model(fields::FIELDS_PULL_REQUEST),
            Self::Note { command } => command.fields(),
            Self::Diff(_) => {
                FieldTable::Prose("`commit diff` prints the diff itself, not a document")
            }
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(a) => {
            in_runtime(globals, emit, async |rt, out| list::run(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::Diff(a) => {
            in_runtime(globals, emit, async |rt, out| diff::run(rt, globals, a, out).await)
        }
        Cmd::Compare(a) => {
            let spec = compare::CompareSpec::parse(&a.refs)?;
            in_runtime(globals, emit, async |rt, out| {
                compare::run(rt, globals, a, &spec, out).await
            })
        }
        Cmd::Status(a) => {
            in_runtime(globals, emit, async |rt, out| status::run(rt, globals, a, out).await)
        }
        Cmd::Pr(a) => in_runtime(globals, emit, async |rt, out| pr::run(rt, globals, a, out).await),
        Cmd::Note { command } => {
            in_runtime(globals, emit, async |rt, out| note::run(rt, globals, command, out).await)
        }
    }
}

/// Who wrote a commit, as a column shows it: the Forgejo login when the author has an account,
/// else the name in the commit.
fn author(commit: &Commit) -> &str {
    let account = commit.author.as_ref().map(|u| u.login.as_str()).filter(|l| !l.is_empty());
    let named = || commit.commit.as_ref()?.author.as_ref().map(|a| a.name.as_str());
    account.or_else(named).unwrap_or_default()
}

/// The table of `commit list` and `commit compare`: a commit's id, the first line of its message,
/// who wrote it and when.
fn table(table: &mut Table, commits: &[Commit]) {
    table.headers(["SHA", "SUBJECT", "AUTHOR", "DATE"]);
    for c in commits {
        let message = c.commit.as_ref().map_or("", |rc| rc.message.as_str());
        table.row([
            sha::abbreviate(&c.sha, CommitSha::SHORT),
            message.lines().next().unwrap_or_default(),
            author(c),
            &ago(c.created.as_ref(), Blank::Empty),
        ]);
    }
}

#[cfg(test)]
mod tests;
