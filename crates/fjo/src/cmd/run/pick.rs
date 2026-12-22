//! The run a subcommand acts on when none was typed: one picked from the newest, on a terminal.
//!
//! `fjo run view` with no RUN is "show me the run I just pushed". Where no question can be asked
//! (a script, `--no-input`, `prompt = "disabled"`) it is refused before any request, naming the
//! command that lists runs.
//!
//! `run delete` never picks: something to destroy is too easily chosen wrongly from a menu.

use forgejo_client::{Api, query};
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_core::types::ids::RunId;
use forgejo_model::ActionRun;

use super::list::or_actions_are_off;
use super::run_ref::{RunRef, repo_of};
use crate::args::{ActionsOutcome, RunStatusFilter};
use crate::cmd::support::interact::{self, Needed};
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{self, usage};
use crate::global::GlobalOpts;
use crate::output::escape::visible;
use crate::runtime::Runtime;

/// How many of the newest runs the picker offers.
const OFFERED: i32 = 10;

/// Which runs a subcommand can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pickable {
    /// `view`, `logs`, `jobs`, `download`.
    Any,
    /// `watch` and `cancel` have nothing to do with a run that has ended.
    Unfinished,
    /// `rerun`: Forgejo refuses to run a run again that has not ended.
    Finished,
}

impl Pickable {
    /// The statuses to ask Forgejo for, so that ten runs come back even when the newest ten are
    /// of the other kind.
    fn statuses(self) -> Vec<String> {
        use RunStatusFilter as S;
        let words: &[S] = match self {
            Self::Any => &[],
            Self::Unfinished => &[S::Unknown, S::Waiting, S::Running, S::Blocked],
            Self::Finished => &[S::Success, S::Failure, S::Cancelled, S::Skipped],
        };
        words.iter().map(|s| s.as_query().to_owned()).collect()
    }

    fn holds(self, run: &ActionRun) -> bool {
        match self {
            Self::Any => true,
            Self::Unfinished => !run.run_status().is_finished(),
            Self::Finished => run.run_status().is_finished(),
        }
    }

    fn none(self) -> &'static str {
        match self {
            Self::Any => "no runs",
            Self::Unfinished => "no unfinished runs",
            Self::Finished => "no finished runs",
        }
    }
}

/// The run a subcommand acts on, and the repository it is in: the one typed (a run URL brings its
/// own repository), else one picked from the newest [`OFFERED`].
pub(super) async fn run_or_pick(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    given: Option<&RunRef>,
    pickable: Pickable,
) -> Result<(RepoContext, RunRef)> {
    if let Some(run) = given {
        return Ok((repo_of(rt, globals, run)?, run.clone()));
    }
    let here = rt.repo(globals)?.clone();
    let needed =
        format!("a RUN (an id, a #number or a URL; `{}` lists them)", here.command("run list"));
    if !support::can_prompt(rt) {
        let why = interact::why_not_asked_rt(rt);
        return Err(usage(format!("pass {needed}: fjo cannot ask for one, as {why}")));
    }
    let slug = &here.slug;
    let q = query::ListActionRunsQuery {
        page: Some(1),
        limit: Some(OFFERED),
        status: pickable.statuses(),
        ..Default::default()
    };
    let runs = match api.run().list(&slug.owner, &slug.name, &q).await {
        Ok(listed) => listed.workflow_runs,
        Err(e) => return Err(or_actions_are_off(api, slug, e).await),
    };
    let choices = pick_choices(&runs, pickable);
    if choices.is_empty() {
        return Err(usage(format!("{} in {slug}", pickable.none())));
    }
    let labels: Vec<String> = choices.iter().map(|(_, label)| label.clone()).collect();
    let chosen = interact::select(Needed::Flag(&needed), "Select a run", &labels)?;
    let (id, _) = choices
        .get(chosen)
        .ok_or_else(|| usage("the picker answered with a run it did not offer"))?;
    Ok((here, RunRef::Bare(*id)))
}

/// The runs on offer and how each is labelled:
/// `failure Fix the table · ci.yml · #12 (run 6442, 3 minutes ago)`.
fn pick_choices(runs: &[ActionRun], pickable: Pickable) -> Vec<(RunId, String)> {
    runs.iter()
        .filter(|r| pickable.holds(r))
        .map(|r| {
            let label = format!(
                "{} {} · {} · {} (run {}, {})",
                r.status,
                r.title,
                r.workflow_id,
                r.prettyref,
                r.id,
                render::ago(r.created.as_ref(), Blank::Dash),
            );
            // A title is somebody else's commit message, and the picker writes it to a terminal.
            (r.id, visible(&label).into_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cmd::support::testing;

    fn run(id: i64, status: &str) -> ActionRun {
        ActionRun {
            id: RunId::new(id),
            status: status.into(),
            title: format!("title {id}"),
            workflow_id: "ci.yml".into(),
            prettyref: "main".into(),
            ..Default::default()
        }
    }

    /// `watch` and `cancel` have nothing to do with a run that ended, and a rerun of one that has
    /// not is refused, so neither is offered, even by a server that ignored the status filter.
    #[test]
    fn only_runs_the_subcommand_can_act_on_are_offered() {
        let runs = [run(3, "running"), run(2, "failure"), run(1, "waiting")];
        let ids =
            |p| pick_choices(&runs, p).into_iter().map(|(id, _)| id.get()).collect::<Vec<_>>();
        assert_eq!(ids(Pickable::Unfinished), [3, 1]);
        assert_eq!(ids(Pickable::Finished), [2]);
        assert_eq!(ids(Pickable::Any), [3, 2, 1]);
        let (_, label) = &pick_choices(&runs, Pickable::Finished)[0];
        assert_eq!(label, "failure title 2 · ci.yml · main (run 2, -)");
    }

    /// The two halves name every status there is, or a run in the one left out could be picked by
    /// neither.
    #[test]
    fn every_status_is_finished_or_not() {
        use clap::ValueEnum as _;
        let mut asked = Pickable::Unfinished.statuses();
        asked.extend(Pickable::Finished.statuses());
        asked.sort_unstable();
        let mut all: Vec<String> =
            RunStatusFilter::value_variants().iter().map(|s| s.as_query().to_owned()).collect();
        all.sort_unstable();
        assert_eq!(asked, all);
        for p in [Pickable::Unfinished, Pickable::Finished] {
            assert!(p.statuses().iter().all(|s| p.holds(&run(1, s))), "{p:?}");
        }
    }

    #[test]
    fn a_label_cannot_carry_an_escape_sequence() {
        let mut hostile = run(1, "waiting");
        hostile.title = "\x1b]0;owned\x07".into();
        let (_, label) = &pick_choices(&[hostile], Pickable::Any)[0];
        assert!(!label.contains(['\x1b', '\x07']), "{label:?}");
    }

    /// Bug this prevents: a script that left RUN out sending requests, or hanging on a question,
    /// before it hears what is missing.
    #[test]
    fn no_run_where_nothing_can_be_asked_names_run_list() {
        let fake = Arc::new(testing::transport());
        for verb in ["view", "logs", "jobs", "watch", "rerun", "cancel", "download"] {
            let argv = ["run", verb, "-R", "o/r"];
            let (result, out) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
            let err = result.expect_err(verb);
            assert_eq!(err.exit_code(), 2, "{verb}: {err}");
            assert!(err.to_string().contains("`fjo run list"), "{verb}: {err}");
            assert!(out.is_empty(), "{verb}: {out}");
        }
        assert_eq!(testing::requests(&fake), Vec::<String>::new());
    }
}
