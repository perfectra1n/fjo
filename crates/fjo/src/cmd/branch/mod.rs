//! `fjo branch` — branches on the server, and the rules that protect them.
//!
//! `gh` has no branch group: branches are a `git` matter there. Forgejo's branch routes are worth
//! a porcelain for what `fjo raw` does not do: a list that marks the default and the protected
//! branches, a delete that checks every branch, and refuses the default one, before it deletes
//! any, and protection rules named by the branch or pattern they protect, edited so that a change
//! never drops a setting somebody else made. See [`protect`] for the rules and
//! [`crate::cmd::protection`] for how a name becomes one.

pub mod protect;
pub mod read;
pub mod write;

#[cfg(test)]
mod tests;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::fields;
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_model::Branch;

use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Branches on the server, and the rules that protect them.

  fjo branch list
  fjo branch view main
  fjo branch create feature --source main
  fjo branch rename feature feature-2
  fjo branch delete old-a old-b --yes
  fjo branch protect main --required-approvals 2 --add-status-check ci/build
  fjo branch protect --pattern 'release/*'
  fjo branch protection list
  fjo branch unprotect 'release/*' --yes")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "List branches")]
    List(read::ListArgs),
    #[command(about = "Show a branch: its tip, protection and what you may do on it")]
    View(read::ViewArgs),
    #[command(about = "Create a branch on the server")]
    Create(write::CreateArgs),
    #[command(about = "Rename a branch on the server")]
    Rename(write::RenameArgs),
    #[command(about = "Delete branches on the server")]
    Delete(write::DeleteArgs),
    #[command(about = "Protect branches, or change their protection")]
    Protect(protect::ProtectArgs),
    #[command(about = "Remove branch protection rules")]
    Unprotect(protect::UnprotectArgs),
    /// Branch protection rules
    Protection(read::ProtectionArgs),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) | Self::Create(_) => {
                FieldTable::Model(fields::FIELDS_BRANCH)
            }
            Self::Protect(_) | Self::Protection(_) => {
                FieldTable::Model(fields::FIELDS_BRANCH_PROTECTION)
            }
            Self::Rename(_) | Self::Delete(_) | Self::Unprotect(_) => FieldTable::REPORTS,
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
        Cmd::Protect(a) => {
            let change = protect::ProtectionChange::check(a)?;
            in_runtime(globals, emit, async |rt, out| {
                protect::protect(rt, globals, a, &change, out).await
            })
        }
        Cmd::Unprotect(a) => {
            in_runtime(globals, emit, async |rt, out| protect::unprotect(rt, globals, a, out).await)
        }
        Cmd::Protection(p) => match &p.command {
            read::ProtectionCmd::List => in_runtime(globals, emit, async |rt, out| {
                read::protection_list(rt, globals, out).await
            }),
            read::ProtectionCmd::View(a) => in_runtime(globals, emit, async |rt, out| {
                read::protection_view(rt, globals, a, out).await
            }),
        },
    }
}

/// How to unprotect the protected branch `b`, for an error about it: the rule that protects it,
/// saying so when that covers other branches too. `None` when nothing protects it, or Forgejo
/// does not say which rule does, as it tells the repository's administrators alone.
fn protection_hint(ctx: &RepoContext, b: &Branch) -> Option<String> {
    let rule = &b.effective_branch_protection_name;
    if !b.protected || rule.is_empty() {
        return None;
    }
    let unprotect = ctx.command_with("branch unprotect", &[rule]);
    Some(if crate::cmd::protection::RulePattern::is_exactly(rule, &b.name) {
        format!("{} is protected: `{unprotect}`", b.name)
    } else {
        format!(
            "{} is protected by the rule {rule}, which covers every branch it matches, not only \
             this one: `{unprotect}` unprotects them all",
            b.name
        )
    })
}
