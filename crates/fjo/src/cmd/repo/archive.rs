//! `fjo repo archive`, `unarchive`, and `delete` — the three that need a confirmation.
//!
//! All three are one API call, so what earns them a place in layer 3 is context inference plus the
//! confirmation: `fjo raw repo delete o r` deletes a repository with no questions asked, and a
//! porcelain command that did the same would be a footgun with a friendlier name.
//!
//! Destructive on a terminal means *ask*; destructive without one means **require `--yes`**. Never
//! "proceed because nobody was watching".

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::types::RepoSlug;

use super::edit::patch_repo;
use crate::args::{RepoArg, YesArg};
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Archive a repository.

An archived repository is read-only until it is un-archived.

  fjo repo archive
  fjo repo archive them/proj --yes")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete a repository. This cannot be undone.

You will be asked to confirm. Without a terminal, --yes is required.

  fjo repo delete old-experiment --yes")]
pub struct DeleteArgs {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    #[command(flatten)]
    pub yes: YesArg,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, archived: bool) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;

    let (verb, question) = if archived {
        ("Archived", format!("Archive {slug}? It becomes read-only."))
    } else {
        ("Un-archived", format!("Un-archive {slug}?"))
    };
    support::confirm(args.yes, support::Action::Question(&question))?;

    // `archived` and nothing else: every other field of `EditRepoOption` stays `None` and is
    // skipped on serialisation, so the two dozen settings nobody mentioned are not rewritten.
    let body = forgejo_model::EditRepoOption {
        archived: Some(archived),
        ..forgejo_model::EditRepoOption::default()
    };
    patch_repo(rt, &api, &slug, &body).await?;
    support::note(rt.term(), &format!("{verb} {slug}"));
    Ok(())
}

pub async fn run_delete(rt: &Runtime, globals: &GlobalOpts, args: &DeleteArgs) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;
    confirm_delete(&slug, args.yes)?;
    api.repo().delete(&slug.owner, &slug.name).await?;
    support::note(rt.term(), &format!("Deleted {slug}"));
    Ok(())
}

/// The delete confirmation, which asks for the repository's **name** rather than a yes.
///
/// A `y/N` prompt is muscle memory and gets a reflexive `y`; typing `owner/name` cannot be done by
/// reflex, and this is the one command in the group with no undo. `gh repo delete` does the same,
/// and for the same reason.
fn confirm_delete(slug: &RepoSlug, yes: YesArg) -> Result<()> {
    support::interact::confirm_typed(
        yes,
        &slug.to_string(),
        format!(
            "deleting {slug} cannot be undone, and fjo cannot ask you to confirm it ({}); pass \
             --yes",
            support::interact::why_not_asked(None)
        ),
    )
}
