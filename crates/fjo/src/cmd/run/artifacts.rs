//! `run artifacts`.

use forgejo_client::{Api, query};
use forgejo_core::error::Result;

use super::run_ref::{Fallback, repo_of, resolve_run};
use super::{ArtifactsArgs, here};
use crate::cmd::support::render::{Blank, YesNo};
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn artifacts(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ArtifactsArgs,
) -> Result<()> {
    let here = &match &args.run {
        Some(run) => repo_of(rt, globals, run)?,
        None => here(rt, globals)?.clone(),
    };
    let slug = &here.slug;
    let window = support::Window::new(globals);
    let items: Vec<forgejo_model::ActionArtifact> = match &args.run {
        Some(r) => {
            let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
            let q = query::ListActionRunArtifactsQuery {
                name: args.name.clone(),
                ..Default::default()
            };
            window.drain(api.run().artifacts(&slug.owner, &slug.name, run.id.get(), &q)).await?
        }
        None => {
            let q =
                query::ListActionArtifactsQuery { name: args.name.clone(), ..Default::default() };
            window.drain(api.artifact().list(&slug.owner, &slug.name, &q)).await?
        }
    };

    let shown = Shown::truncated("artifacts").window(window);
    emit.list_value(support::to_value(&items)?, items.len(), shown, |t| {
        t.headers(["ID", "NAME", "SIZE", "RUN", "EXPIRED", "AGE"]);
        for a in &items {
            t.row([
                a.id.to_string(),
                a.name.clone(),
                crate::args::bytes::human(a.size_in_bytes),
                a.run_id.to_string(),
                support::render::yes_no(a.expired, YesNo::YesBlank).to_owned(),
                support::render::ago(a.created_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}
