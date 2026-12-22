//! `fjo branch create`, `rename`, `delete`.

use clap::Args as ClapArgs;
use forgejo_core::context::{GitCtx, RepoContext};
use forgejo_core::dry_run::shell_word;
use forgejo_core::error::{ErrorKind, Resource, Result};
use forgejo_core::types::CommitSha;
use forgejo_core::types::sha::abbreviate;
use forgejo_model::{Branch, CreateBranchRepoOption, UpdateBranchRepoOption};

use super::protection_hint;
use super::read::branch_rows;
use crate::args::{RefName, RevArg, YesArg};
use crate::cmd::support::branch::{Deleted, delete_branch};
use crate::cmd::support::resolve::{self, SameName};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, not_found, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a branch on the server, from the default branch or from --source.

A --source that a branch and a tag have the name of is refused: heads/NAME is the branch,
tags/NAME the tag.

  fjo branch create feature
  fjo branch create hotfix --source v1.2.0
  fjo branch create review -s f36d1a7 --json name,commit")]
pub struct CreateArgs {
    /// The new branch's name
    #[arg(value_name = "BRANCH")]
    pub branch: RefName,

    /// Branch, tag or commit to start from. Defaults to the default branch
    #[arg(short = 's', long, value_name = "REF")]
    pub source: Option<RevArg>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Rename a branch on the server. Renaming the default branch makes the new name the default.

A checkout keeps the old name, and tracks the old upstream, until it is renamed there too. In
one that has the branch, the commands for that are printed.

  fjo branch rename feature feature-2")]
pub struct RenameArgs {
    /// The branch to rename
    #[arg(value_name = "BRANCH")]
    pub from: RefName,

    /// Its new name
    #[arg(value_name = "NEW-NAME")]
    pub to: RefName,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete branches on the server. Every branch is checked before any is deleted, and the default
branch and protected ones are refused.

  fjo branch delete old-feature
  fjo branch delete old-a old-b --yes")]
pub struct DeleteArgs {
    /// The branches to delete
    #[arg(value_name = "BRANCH", required = true, num_args = 1..)]
    pub branches: Vec<RefName>,

    #[command(flatten)]
    pub yes: YesArg,
}

pub async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    // Forgejo answers a source it cannot find with a 500, so it is looked up first, and sent as
    // the commit found.
    let source = match &a.source {
        Some(source) => {
            Some(resolve::commit_of(rt.git(), &api, ctx, source, SameName::Refuse).await?)
        }
        None => None,
    };
    let option = CreateBranchRepoOption {
        new_branch_name: a.branch.to_string(),
        old_ref_name: source.map(Into::into),
        ..Default::default()
    };
    let branch = match api.repo().create_branch(&slug.owner, &slug.name, &option).await {
        Ok(branch) => branch,
        Err(e) if matches!(e.kind(), ErrorKind::Conflict { .. }) => {
            // Of a branch there already, or of one or a tag whose name is in the way. Only the
            // first can be shown.
            let there = api.repo().get_branch(&slug.owner, &slug.name, a.branch.as_str()).await;
            return Err(match there {
                Ok(_) => {
                    let view = ctx.command_with("branch view", &[a.branch.as_str()]);
                    e.with_hint(format!("`{view}` shows the branch that is there"))
                }
                Err(_) => e,
            });
        }
        Err(e) => return Err(e),
    };
    let from = a.source.as_ref().map_or("the default branch", RevArg::as_str);
    let at = branch.commit.as_ref().map(|c| format!(" ({})", abbreviate(&c.id, CommitSha::SHORT)));
    let at = at.unwrap_or_default();
    emit.done(&format!("Created branch {} of {slug} from {from}{at}", branch.name));
    emit.detail(support::to_value(&branch)?, branch_rows(&branch))
}

pub async fn rename(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &RenameArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    let default = resolve::default_branch(&api, slug).await?;
    let option = UpdateBranchRepoOption { name: a.to.to_string() };
    api.repo().update_branch(&slug.owner, &slug.name, a.from.as_str(), &option).await.map_err(
        |e| if e.answered_not_found() { not_found(Resource::Branch, &a.from, slug) } else { e },
    )?;
    emit.done(&format!("Renamed branch {} of {slug} to {}", a.from, a.to));
    if a.from.as_str() == default {
        support::note(rt.term(), &format!("{} is now the default branch of {slug}", a.to));
    }
    if let Some(here) = rename_here(rt.git(), ctx, a) {
        support::note(rt.term(), &format!("to rename it here too: {here}"));
    }
    Ok(())
}

/// The commands that rename the branch in the checkout as well, when this is one of the
/// repository and has it.
///
/// A renamed local branch goes on tracking its old upstream, which `fetch --prune` then removes,
/// so the upstream is set too. Not finding out any of it is no reason to fail: the branch is
/// renamed.
pub(super) fn rename_here(git: &dyn GitCtx, ctx: &RepoContext, a: &RenameArgs) -> Option<String> {
    let remote = crate::cmd::repo::remote_in(git, &ctx.host, &ctx.slug).ok()??;
    if !git.rev_exists(&format!("refs/heads/{}", a.from)).ok()? {
        return None;
    }
    let (from, to) = (shell_word(a.from.as_str()), shell_word(a.to.as_str()));
    let upstream = shell_word(&format!("{remote}/{}", a.to));
    let remote = shell_word(&remote);
    Some(format!(
        "git branch -m {from} {to} && git fetch --prune {remote} && git branch -u {upstream} {to}"
    ))
}

pub async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    let default = resolve::default_branch(&api, slug).await?;
    let plan = Plan::resolve(
        &a.branches,
        async |b: &RefName| {
            if b.as_str() == default {
                return Err(usage(format!(
                    "{b} is the default branch of {slug}, which cannot be deleted; make another \
                     one the default first (repo edit, --default-branch)"
                )));
            }
            let ops = api.repo();
            let branch =
                ops.get_branch(&slug.owner, &slug.name, b.as_str()).await.map_err(|e| {
                    if e.answered_not_found() { not_found(Resource::Branch, b, slug) } else { e }
                })?;
            // Forgejo deletes no protected branch, whoever asks.
            if branch.protected {
                let e = usage(format!("{b} of {slug} is protected, so it cannot be deleted"));
                return Err(match protection_hint(ctx, &branch) {
                    Some(hint) => e.with_hint(hint),
                    None => e,
                });
            }
            Ok(branch)
        },
        |b: &Branch| b.name.clone(),
    )
    .await?;
    plan.confirm(a.yes, |b| format!("delete branch {} of {slug}", b.name))?;
    plan.run(async |b| {
        let said = match delete_branch(&api, slug, &b.name).await? {
            Deleted::Now => format!("Deleted branch {} of {slug}", b.name),
            Deleted::Before => format!("Branch {} of {slug} was already gone", b.name),
        };
        emit.done(&said);
        Ok(())
    })
    .await
}
