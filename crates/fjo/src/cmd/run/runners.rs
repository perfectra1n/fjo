//! `run runners`, and why a job is waiting for one.

use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{ActionRunJob, ActionRunner, ActionRunnerStatus};
use futures::{StreamExt, TryStreamExt};

use super::{RunnersArgs, labels, slug};
use crate::args::{ActionsOutcome, OwnerScope, RunStatus};
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn runners(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunnersArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    // `visible` is the interesting part: a repository's jobs can be picked up by runners
    // registered against the organization or the whole instance, and a listing that hid those
    // would answer "no runners" for a repository whose jobs run fine.
    let visible = Some(!args.owned_only);

    let scope = OwnerScope::from_flags(args.org.as_deref(), args.user, args.admin, || {
        slug(rt, globals).cloned()
    })?;
    let items: Vec<ActionRunner> = match &scope {
        OwnerScope::Global => {
            let q = query::GetAdminRunnersQuery::default();
            window.drain(api.admin().get_admin_runners(&q)).await?
        }
        OwnerScope::Me => {
            let q = query::GetUserRunnersQuery { visible, ..Default::default() };
            window.drain(api.user().get_user_runners(&q)).await?
        }
        OwnerScope::Org(org) => {
            let q = query::GetOrgRunnersQuery { visible, ..Default::default() };
            window.drain(api.org().get_org_runners(org, &q)).await?
        }
        OwnerScope::Repo(slug) => {
            let q = query::GetRepoRunnersQuery { visible, ..Default::default() };
            window.drain(api.repo().get_repo_runners(&slug.owner, &slug.name, &q)).await?
        }
    };

    let drawn = *emit.term();
    let shown = Shown::truncated("runners").window(window);
    emit.list_value(support::to_value(&items)?, items.len(), shown, |t| {
        t.headers(["ID", "NAME", "STATUS", "LABELS", "VERSION", "SCOPE"]);
        for r in &items {
            t.row([
                r.id.to_string(),
                r.name.clone(),
                support::render::state_cell(&drawn, r.status.as_str()),
                labels(&r.labels),
                r.version.clone(),
                runner_scope(r),
            ]);
        }
    })?;
    if items.is_empty() {
        support::note(
            rt.term(),
            "no runner is visible here, so any job this repository starts will wait forever. \
             Register one with `forgejo-runner register`, and give it the labels your workflows' \
             `runs-on:` values name.",
        );
    }
    Ok(())
}

/// Where a runner is registered, which decides which repositories can use it.
pub(super) fn runner_scope(r: &ActionRunner) -> String {
    match (r.repo_id, r.owner_id) {
        (0, 0) => "instance".to_owned(),
        (0, owner) => format!("owner {owner}"),
        (repo, _) => format!("repo {repo}"),
    }
}

/// How many runners a diagnosis reads: more than any instance is likely to show one repository.
const MOST_RUNNERS: usize = 1_000;

/// Explain, in words, why each waiting job is waiting.
///
/// This is the command group's reason to exist. Forgejo will not tell you that a job's
/// `runs-on:` label matches no runner — the job simply sits in `waiting` with no error, no
/// warning, and a green API response. So: fetch the runners *visible to this repository* and
/// compare label sets.
///
/// A runner can take a job only if it carries **every** label the job asks for, which is why the
/// check is a superset test rather than an intersection.
///
/// Only an administrator of the repository may list its runners. When the listing is refused, or
/// fails, nothing is known about them and each line says only what its job asks for.
pub(crate) async fn diagnose_waiting(
    api: &Api,
    slug: &RepoSlug,
    jobs: &[ActionRunJob],
) -> Vec<String> {
    let q = query::GetRepoRunnersQuery { visible: Some(true), ..Default::default() };
    let runners: Result<Vec<ActionRunner>> = api
        .repo()
        .get_repo_runners(&slug.owner, &slug.name, &q)
        .take(MOST_RUNNERS)
        .try_collect()
        .await;
    jobs.iter()
        .filter(|j| j.run_status().is_queued())
        .map(|job| match &runners {
            Ok(runners) => explain_job(job, runners),
            Err(e) => format!(
                "job {} is {} and wants runs-on {}; which runners could take it is not known ({e})",
                job.name,
                job.status,
                labels(&job.runs_on)
            ),
        })
        .collect()
}

pub(super) fn explain_job(job: &ActionRunJob, runners: &[ActionRunner]) -> String {
    let wanted = &job.runs_on;
    if wanted.is_empty() {
        return format!("job {} is {} and declares no runs-on labels", job.name, job.status);
    }
    let matching: Vec<&ActionRunner> =
        runners.iter().filter(|r| wanted.iter().all(|l| r.labels.contains(l))).collect();

    if matching.is_empty() {
        let offered: Vec<String> =
            runners.iter().map(|r| format!("{} [{}]", r.name, r.labels.join(","))).collect();
        let have = if offered.is_empty() {
            "no runner is visible to this repository".to_owned()
        } else {
            format!("visible runners offer: {}", offered.join("; "))
        };
        return format!(
            "job {} requires runs-on {}, but no runner matches all labels. The job will wait indefinitely. {have}",
            job.name,
            labels(wanted),
        );
    }
    if matching.iter().all(|r| r.status == ActionRunnerStatus::Offline) {
        return format!(
            "job {} wants runs-on {}, and the only runner(s) with those labels are offline: {}",
            job.name,
            labels(wanted),
            matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    if job.run_status() == RunStatus::Blocked && !job.needs.is_empty() {
        return format!("job {} waits for the jobs it needs: {}", job.name, job.needs.join(", "));
    }
    format!(
        "job {} wants runs-on {} and {} could take it; it is queued behind other work",
        job.name,
        labels(wanted),
        matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    )
}
