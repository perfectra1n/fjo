//! `run jobs`.

use forgejo_client::Api;
use forgejo_core::error::Result;

use super::pick::{Pickable, run_or_pick};
use super::runners::diagnose_waiting;
use super::view::fetch_view;
use super::{OneArgs, labels};
use crate::args::ActionsOutcome;
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn jobs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let (here, given) = &run_or_pick(rt, globals, api, args.run.as_ref(), Pickable::Any).await?;
    let slug = &here.slug;
    let (_, jobs) = fetch_view(api, here, given).await?;
    // A run's jobs arrive whole.
    let jobs = support::Window::whole(globals).of_whole(jobs);
    let shown = Shown::truncated("jobs").total(jobs.total).window(jobs.window);
    let jobs = jobs.items;
    let drawn = *emit.term();
    emit.list_value(support::to_value(&jobs)?, jobs.len(), shown, |t| {
        t.headers(["ID", "NAME", "STATUS", "RUNS-ON", "ATTEMPT", "NEEDS"]);
        for j in &jobs {
            t.row([
                j.id.to_string(),
                j.name.clone(),
                support::render::state_cell(&drawn, &j.status),
                labels(&j.runs_on),
                j.attempt.to_string(),
                j.needs.join(", "),
            ]);
        }
    })?;
    if jobs.iter().any(|j| j.run_status().is_queued()) {
        for line in diagnose_waiting(api, slug, &jobs).await? {
            support::note(rt.term(), &line);
        }
    }
    Ok(())
}
