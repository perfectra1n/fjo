//! `run list`.

use std::ops::ControlFlow;

use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::{RepoSlug, Timestamp};
use forgejo_model::ActionRun;

use super::{ListArgs, commit, here, slug};
use crate::args::{ActionsOutcome, EndBound, TimeBound, UserArg, check_window};
use crate::cmd::ci::target::Target;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit, Shown};
use crate::cmd::workflow;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// How many pages of runs a filter Forgejo does not have (`--user`, `--since`, `--until`) reads
/// before it stops and says so. Forgejo keeps every run, and a repository with a busy CI has tens
/// of thousands: a filter that matches nothing would otherwise read all of them.
const MAX_SCAN_PAGES: i32 = 100;
/// The largest page Forgejo serves by default (`[api] MAX_RESPONSE_ITEMS`).
const SCAN_PAGE_SIZE: i32 = 50;

/// `run list`'s filters, resolved: what the server is asked for, and what is left out here.
#[derive(Debug, Default)]
pub(super) struct Filter {
    /// The workflow, the statuses, the events, the ref and the whole commit id.
    pub(super) query: query::ListActionRunsQuery,
    /// Who triggered it. Forgejo has no such filter.
    pub(super) user: Option<String>,
    /// The window's first and last instant, both kept. Forgejo has no such filter.
    pub(super) since: Option<Timestamp>,
    pub(super) until: Option<Timestamp>,
}

/// What to do with one run of a listing filtered here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    Keep,
    Skip,
    /// Every later run is older still, so none of them can match either.
    Stop,
}

impl Filter {
    /// Resolve the flags: `--workflow` by its `name:`, `--commit` to a whole id (Forgejo compares
    /// it whole, so a short one matches nothing), `--branch` to its ref, `--user @me` to a login.
    async fn resolve(
        rt: &Runtime,
        globals: &GlobalOpts,
        api: &Api,
        args: &ListArgs,
    ) -> Result<Self> {
        let here = here(rt, globals)?;
        check_window(args.since.as_ref(), args.until.as_ref())?;
        let query = query::ListActionRunsQuery {
            event: args.event.clone(),
            status: args.status.iter().map(|s| s.as_query().to_owned()).collect(),
            r#ref: match &args.branch {
                Some(branch) => Some(format!("refs/heads/{branch}")),
                None => args.git_ref.clone(),
            },
            head_sha: match &args.commit {
                Some(rev) => Some(commit::named(rt.git(), api, here, rev).await?.to_string()),
                None => None,
            },
            workflow_id: match &args.workflow {
                Some(w) => Some(workflow::id_of(api, &here.slug, w).await?),
                None => None,
            },
            ..Default::default()
        };
        Ok(Self {
            query,
            user: UserArg::resolve_opt(args.user.as_ref(), api).await?,
            since: args.since.map(|TimeBound(t)| t),
            until: args.until.map(|EndBound(t)| t),
        })
    }

    /// Whether runs the server sent are left out here, so that its count is not of what is listed.
    pub(super) fn is_ours(&self) -> bool {
        self.user.is_some() || self.since.is_some() || self.until.is_some()
    }

    /// Runs come newest first, so one created before `--since` ends the listing. One with no
    /// creation time is outside every window: kept, it would make the window match everything.
    fn judge(&self, run: &ActionRun) -> Judged {
        let created = run.created.filter(|t| !t.is_unset()).map(|t| t.as_jiff());
        if self.since.is_some() || self.until.is_some() {
            let Some(created) = created else { return Judged::Skip };
            if self.since.is_some_and(|since| created < since.as_jiff()) {
                return Judged::Stop;
            }
            if self.until.is_some_and(|until| created > until.as_jiff()) {
                return Judged::Skip;
            }
        }
        let by = run.trigger_user.as_ref().map(|u| u.login.as_str());
        match &self.user {
            Some(user) if !by.is_some_and(|by| by.eq_ignore_ascii_case(user)) => Judged::Skip,
            Some(_) | None => Judged::Keep,
        }
    }
}

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    if args.workflow.as_deref().is_some_and(workflow::is_workflow_file) {
        workflow::note_other_directory(args.workflow.as_deref());
    }
    let filter = Filter::resolve(rt, globals, api, args).await?;
    let window = support::Window::new(globals);
    let Listed { runs, total, capped } = match fetch_runs(api, slug, &filter, window).await {
        Ok(listed) => listed,
        Err(e) => return Err(or_actions_are_off(api, slug, e).await),
    };
    if capped {
        support::warn(&format!(
            "warning: read the newest {MAX_SCAN_PAGES} pages of runs and stopped, so older ones \
             may be missing; Forgejo filters by --branch, --workflow, --event and --status itself"
        ));
    }

    if runs.is_empty()
        && !window.skips()
        && let Some(note) = empty_ref_note(args, here(rt, globals)?)
    {
        support::warn(&note);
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

/// What to say when `--ref` or `--branch` matched nothing. Two measured reasons it can, both of which read as
/// "CI never ran":
///
/// * Forgejo compares `ref` against the run's full git reference, so `--ref main` matches
///   nothing where `--ref refs/heads/main` matches the push runs.
/// * A `pull_request` run's ref is the pull request (its `prettyref` reads `#12`), so no branch
///   ref finds it. `fjo ci <branch>` finds those runs by commit instead, so the note names it,
///   unless `fjo ci` would read the branch's name as a pull request number or a commit, which it
///   tries first: then the note says what to give it instead.
pub(super) fn empty_ref_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    let full = args.branch.as_ref().map(|b| format!("refs/heads/{b}"));
    let r = full.as_deref().or(args.git_ref.as_deref())?;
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

/// The runs a listing shows.
#[derive(Debug)]
pub(super) struct Listed {
    pub(super) runs: Vec<ActionRun>,
    /// How many the server has, when every one it counted would be listed.
    pub(super) total: Option<u64>,
    /// [`MAX_SCAN_PAGES`] were read and there were more, so a match may lie beyond them.
    pub(super) capped: bool,
}

/// The `ListActionRuns` calls, split out so a `FakeTransport` test can assert the query string
/// without a runtime.
///
/// What Forgejo filters by itself is walked at the window's own size. With a filter of ours the
/// pages are read whole until the window is full.
pub(super) async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    filter: &Filter,
    window: support::Window,
) -> Result<Listed> {
    let read = async |page, limit| {
        let q = query::ListActionRunsQuery { page: Some(page), limit, ..filter.query.clone() };
        let response = api.run().list(&slug.owner, &slug.name, &q).await?;
        Ok::<_, Error>((response.workflow_runs, response.total_count))
    };
    if !filter.is_ours() {
        let (runs, total) = window
            .pages(api.client(), async |page, limit| {
                let (runs, total) = read(page, limit).await?;
                Ok((runs, u64::try_from(total).ok()))
            })
            .await?;
        return Ok(Listed { runs, total, capped: false });
    }
    let mut runs = Vec::new();
    let walked = support::envelope(
        Some(MAX_SCAN_PAGES),
        async |page| read(page, Some(SCAN_PAGE_SIZE)).await,
        |found: Vec<ActionRun>| {
            for run in found {
                match filter.judge(&run) {
                    Judged::Keep => runs.push(run),
                    Judged::Skip => {}
                    Judged::Stop => return ControlFlow::Break(()),
                }
                if runs.len() >= window.end() {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        },
    )
    .await?;
    window.apply_vec(&mut runs);
    Ok(Listed { runs, total: None, capped: walked == support::Walked::Capped })
}

/// `e`, or what is behind it when the repository has Actions switched off: Forgejo then answers
/// every Actions route with a 404 that does not say so (`ReqRepoReader` in
/// `routers/api/v1/permissions`).
pub(crate) async fn or_actions_are_off(api: &Api, slug: &RepoSlug, e: Error) -> Error {
    if e.not_found().is_none() {
        return e;
    }
    match api.repo().get(&slug.owner, &slug.name).await {
        Ok(repo) if !repo.has_actions => support::usage(actions_are_off(slug)),
        Ok(_) | Err(_) => e,
    }
}

fn actions_are_off(slug: &RepoSlug) -> String {
    format!(
        "Actions is switched off for {slug}, so it has no runs. An administrator of the \
         repository switches it on in its settings, or with `{}`.",
        support::command("repo edit --enable-actions").with_repo(slug)
    )
}
