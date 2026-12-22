//! `run list`.

use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::ActionRun;

use super::{ListArgs, here, slug};
use crate::args::ActionsOutcome;
use crate::cmd::ci::target::Target;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    crate::cmd::workflow::note_other_directory(args.workflow.as_deref());
    let window = support::Window::new(globals);
    let (runs, total) = fetch_runs(api, slug, args, window).await?;

    // A repository with Actions switched off answers with an empty list, which reads as "no runs
    // yet" and sends the user looking for a workflow bug that is not there.
    if runs.is_empty() && !window.skips() {
        warn_if_actions_disabled(rt, api, slug).await;
        if let Some(note) = empty_ref_note(args, here(rt, globals)?) {
            support::warn(&note);
        }
    }
    if runs.iter().any(|r| r.run_status().is_queued()) {
        support::note(
            rt.term(),
            &format!(
                "some runs are waiting for a runner. `{}` names the labels each job asks for, and \
                 `{}` shows the labels your runners offer.",
                here(rt, globals)?.command_with("run view ID", &[]),
                here(rt, globals)?.command_with("run runners", &[]),
            ),
        );
    }

    let drawn = *emit.term();
    let shown = Shown::truncated("runs").total(total).window(window);
    emit.list_value(support::to_value(&runs)?, runs.len(), shown, |t| {
        t.headers(["STATUS", "TITLE", "WORKFLOW", "REF", "EVENT", "ID", "INDEX", "AGE"]);
        for r in &runs {
            t.row([
                support::render::state_cell(&drawn, &r.status),
                r.title.clone(),
                r.workflow_id.clone(),
                r.prettyref.clone(),
                r.event.clone(),
                r.id.to_string(),
                r.index_in_repo.to_string(),
                support::render::ago(r.updated.as_ref().or(r.created.as_ref()), Blank::Empty),
            ]);
        }
    })
}

/// What to say when `--ref` matched nothing. Two measured reasons it can, both of which read as
/// "CI never ran":
///
/// * Forgejo compares `ref` against the run's full git reference, so `--ref main` matches
///   nothing where `--ref refs/heads/main` matches the push runs.
/// * A `pull_request` run's ref is the pull request (its `prettyref` reads `#12`), so no branch
///   ref finds it. `fjo ci <branch>` finds those runs by commit instead, so the note names it,
///   unless `fjo ci` would read the branch's name as a pull request number or a commit, which it
///   tries first: then the note says what to give it instead.
pub(super) fn empty_ref_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    let r = args.git_ref.as_deref()?;
    let branch = r.strip_prefix("refs/heads/").unwrap_or(r);
    let word = forgejo_core::dry_run::shell_word;
    let short = if r.starts_with("refs/") {
        String::new()
    } else {
        format!(
            " `--ref` takes a full reference: did you mean `--ref {}`?",
            word(&format!("refs/heads/{r}"))
        )
    };
    let by_commit = match branch.parse::<Target>() {
        Ok(Target::Branch(_)) => {
            format!("`{}` finds them by commit", here.command_with("ci", &[branch]))
        }
        Ok(Target::Pr(_) | Target::Commit(_)) | Err(_) => {
            let prs =
                here.command_with("pr list", &[]).flag_value("--head", branch).flag("--state all");
            format!(
                "fjo ci finds them by commit, given the branch's pull request number, which \
                 `{prs}` shows"
            )
        }
    };
    Some(format!(
        "note: no run has ref {r}.{short} pull_request runs carry the pull request, not the \
         branch, as their ref; {by_commit}."
    ))
}

/// The `ListActionRuns` call, split out so a `FakeTransport` test can assert the query string
/// without a runtime.
pub(super) async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    args: &ListArgs,
    window: support::Window,
) -> Result<(Vec<ActionRun>, Option<u64>)> {
    let mut q = query::ListActionRunsQuery {
        event: args.event.clone(),
        status: args.status.iter().map(|s| s.as_query().to_owned()).collect(),
        ..Default::default()
    };
    q.r#ref = args.git_ref.clone();
    q.head_sha = args.commit.clone();
    q.workflow_id =
        args.workflow.as_deref().map(|w| crate::cmd::workflow::workflow_id(w).to_owned());
    window
        .pages(api.client(), async |page, limit| {
            let q = query::ListActionRunsQuery { page: Some(page), limit, ..q.clone() };
            let response = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((response.workflow_runs, u64::try_from(response.total_count).ok()))
        })
        .await
}

/// Warn when the repository has Actions turned off, which makes every listing empty.
pub(crate) async fn warn_if_actions_disabled(rt: &Runtime, api: &Api, slug: &RepoSlug) {
    let Ok(repo) = api.repo().get(&slug.owner, &slug.name).await else { return };
    if !repo.has_actions {
        support::note(
            rt.term(),
            &format!(
                "Actions is disabled for {slug}. Enable it in repository settings or with `{}` if supported.",
                support::command("repo edit --enable-actions").with_repo(slug)
            ),
        );
    }
}
