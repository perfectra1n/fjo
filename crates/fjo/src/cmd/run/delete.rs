//! `run delete`.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::ActionRun;

use super::DeleteArgs;
use super::run_ref::{Fallback, RunRef, repo_of, resolve_run};
use crate::args::YesArg;
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &DeleteArgs,
) -> Result<()> {
    let here = &repo_of(rt, globals, &args.run)?;
    delete_runs(api, here, std::slice::from_ref(&args.run), args.yes, |run| {
        support::note(rt.term(), &format!("deleted run {} (#{})", run.id, run.index_in_repo));
    })
    .await
}

/// Resolve every run, confirm once, delete each, and tell `deleted` about each one that went.
///
/// Resolved before the prompt, so what is confirmed is the run that will go — by its id and its
/// number, whichever of the two the user typed. [`Fallback::Never`], because `--yes` skips that
/// prompt: `fjo run delete 6442 --yes` run a second time, after 6442 is gone, would otherwise
/// delete the unrelated run numbered #6442. Split from [`delete`] (with the report passed in) so
/// a `FakeTransport` test can assert no `DELETE` is ever sent for such an id.
pub(super) async fn delete_runs(
    api: &Api,
    here: &RepoContext,
    runs: &[RunRef],
    yes: YesArg,
    mut deleted: impl FnMut(&ActionRun),
) -> Result<()> {
    let slug = &here.slug;
    let plan = Plan::resolve(
        runs,
        async |r: &RunRef| resolve_run(api, here, r, Fallback::Never).await,
        |run| run.id,
    )
    .await?;
    plan.confirm(yes, |run| delete_prompt(run, slug))?;
    plan.run(async |run| {
        api.run().delete(&slug.owner, &slug.name, run.id.get()).await?;
        deleted(&run);
        Ok(())
    })
    .await
}

pub(super) fn delete_prompt(run: &ActionRun, slug: &RepoSlug) -> String {
    format!(
        "delete run {} (#{}, {}) of {slug} and its logs",
        run.id, run.index_in_repo, run.workflow_id
    )
}
