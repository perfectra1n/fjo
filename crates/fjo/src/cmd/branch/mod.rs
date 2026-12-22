//! `fjo branch` — branches on the server.
//!
//! `gh` has no branch group: branches are a `git` matter there. Forgejo's branch routes are worth
//! a porcelain for what `fjo raw` does not do: a list that marks the default and the protected
//! branches, and a delete that checks every branch, and refuses the default one, before it deletes
//! any.

pub mod read;
pub mod write;

#[cfg(test)]
mod tests;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::fields;
use forgejo_core::error::Result;

use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Branches on the server.

  fjo branch list
  fjo branch view main
  fjo branch create feature --source main
  fjo branch rename feature feature-2
  fjo branch delete old-a old-b --yes")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List branches
    List(read::ListArgs),
    /// Show a branch: its tip, protection and what you may do on it
    View(read::ViewArgs),
    /// Create a branch on the server
    Create(write::CreateArgs),
    /// Rename a branch on the server
    Rename(write::RenameArgs),
    /// Delete branches on the server
    Delete(write::DeleteArgs),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) | Self::Create(_) => {
                FieldTable::Model(fields::FIELDS_BRANCH)
            }
            Self::Rename(_) | Self::Delete(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(a) => {
            in_runtime(globals, emit, async |rt, out| read::list(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| read::view(rt, globals, a, out).await)
        }
        Cmd::Create(a) => {
            in_runtime(globals, emit, async |rt, out| write::create(rt, globals, a, out).await)
        }
        Cmd::Rename(a) => {
            in_runtime(globals, emit, async |rt, out| write::rename(rt, globals, a, out).await)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, out| write::delete(rt, globals, a, out).await)
        }
    }
}
