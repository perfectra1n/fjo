//! `run cancel`.

use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_model::ActionRun;

use super::OneArgs;
use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, RunRef, resolve_run};
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn cancel(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let (here, given) =
        &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Unfinished).await?;
    let slug = &here.slug;
    let run = cancel_run(api, here, given).await?;
    // The endpoint answers 204 for a run that had already finished, so this deliberately does
    // not claim the run *was* running.
    support::note(
        rt.term(),
        &format!("asked {slug} to cancel run {} (#{})", run.id, run.index_in_repo),
    );
    Ok(())
}

/// Resolve the run and ask for it to be cancelled. [`Fallback::Never`], as for [`rerun_run`]: a
/// bare id that is not a run must not cancel the run *numbered* that.
pub(super) async fn cancel_run(api: &Api, here: &RepoContext, r: &RunRef) -> Result<ActionRun> {
    let slug = &here.slug;
    let run = resolve_run(api, here, r, Fallback::Never).await?;
    api.run().cancel(&slug.owner, &slug.name, run.id.get()).await?;
    Ok(run)
}
