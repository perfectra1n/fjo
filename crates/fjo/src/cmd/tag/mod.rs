//! `fjo tag` — tags on the server, and the rules that say who may create them.
//!
//! `gh` has no tag group. What earns the porcelain: a delete that checks every tag before it
//! deletes any, and says what to do when a release holds the tag, and protection rules named by
//! their pattern rather than by the database id Forgejo's routes take (see
//! [`crate::cmd::protection`]). An annotated tag's message is `--message`: `-m` means
//! milestone everywhere in fjo.

pub mod protect;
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
Tags on the server, and the rules that say who may create them.

  fjo tag list
  fjo tag view v1.2.0
  fjo tag create v1.2.0 --target main --message 'Release 1.2.0'
  fjo tag delete v1.2.0-rc1 v1.2.0-rc2 --yes
  fjo tag protect 'v*' --add-allowed acme/release
  fjo tag protection list
  fjo tag unprotect 'v*' --yes")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "List tags")]
    List(read::ListArgs),
    #[command(about = "Show a tag")]
    View(read::ViewArgs),
    #[command(about = "Create a tag on the server")]
    Create(write::CreateArgs),
    #[command(about = "Delete tags on the server")]
    Delete(write::DeleteArgs),
    #[command(about = "Protect tags matching a pattern, or change who may create them")]
    Protect(protect::ProtectArgs),
    #[command(about = "Remove tag protection rules")]
    Unprotect(protect::UnprotectArgs),
    /// Tag protection rules
    Protection(read::ProtectionArgs),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) | Self::Create(_) => {
                FieldTable::Model(fields::FIELDS_TAG)
            }
            Self::Protect(_) | Self::Protection(_) => {
                FieldTable::Model(fields::FIELDS_TAG_PROTECTION)
            }
            Self::Delete(_) | Self::Unprotect(_) => FieldTable::REPORTS,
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
            write::check_message(a)?;
            in_runtime(globals, emit, async |rt, out| write::create(rt, globals, a, out).await)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, out| write::delete(rt, globals, a, out).await)
        }
        Cmd::Protect(a) => {
            let change = protect::check(a)?;
            in_runtime(globals, emit, async |rt, out| {
                protect::protect(rt, globals, a, change, out).await
            })
        }
        Cmd::Unprotect(a) => {
            in_runtime(globals, emit, async |rt, out| protect::unprotect(rt, globals, a, out).await)
        }
        Cmd::Protection(p) => match &p.command {
            read::ProtectionCmd::List => in_runtime(globals, emit, async |rt, out| {
                read::protection_list(rt, globals, out).await
            }),
        },
    }
}
