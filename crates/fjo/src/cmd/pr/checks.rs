//! `fjo pr checks` and `fjo pr status`.
//!
//! The checks themselves — reading them, the table, the summary and `next:` lines, and the exit
//! codes 0/1/8 — are [`crate::cmd::status_checks`], shared with `fjo commit status`. This module
//! is the pull-request glue: which commit is the pull request's head, and the `pr status` view.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::CheckSubject;
use forgejo_core::types::CommitSha;
use forgejo_model::{CombinedStatus, StateType};

use super::common;
use crate::args::PrSelector;
use crate::cmd::status_checks::{self, Checked, Required};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::escape;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show CI checks for a pull request.

Exit codes: 0 for passed or no checks, 1 for failed checks, 8 for pending checks. A check the
protection rule of the base branch requires is pending until it reports.

  fjo pr checks
  fjo pr checks 42
  fjo pr checks --json state,statuses
  fjo pr checks; case $? in 0) echo green;; 8) echo waiting;; *) echo red;; esac")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Open the pull request, whose page shows the checks, in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request's state, checks, and merge status.

Without an argument, uses the pull request for the current branch.

  fjo pr status
  fjo pr status 42")]
pub struct StatusArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.web {
        // The pull request's own page: it is where Forgejo shows the checks, and there is no
        // page of its own for them.
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&found.pr.html_url));
    }

    let Some(sha) = head_sha(&found.pr) else {
        return emit.empty(&format!(
            "#{} has no head commit, so there is nothing to check",
            found.pr.number
        ));
    };
    let at = Checked {
        host: rt.host(),
        slug: &found.slug,
        sha: &sha,
        subject: CheckSubject::PullRequest { index: found.pr.number.to_string() },
        required: required(&api, &found).await,
    };
    status_checks::show(rt, emit, &api, at).await
}

/// The checks an open pull request's base branch requires, which anyone who can read the branch is
/// told.
///
/// Not being told is no reason to withhold the checks that did report, but it is said: exit 0 then
/// means less than it does otherwise.
async fn required(api: &Api, found: &common::Found) -> Required {
    let Some(base) = found.pr.base.as_ref().map(|b| b.r#ref.as_str()).filter(|b| !b.is_empty())
    else {
        return Required::Nothing;
    };
    if found.pr.state != StateType::Open {
        return Required::Nothing;
    }
    match api.repo().get_branch(&found.slug.owner, &found.slug.name, base).await {
        Ok(branch) if branch.enable_status_check => {
            Required::Contexts(branch.status_check_contexts)
        }
        Ok(_) => Required::Nothing,
        Err(e) => {
            support::warn(&format!(
                "the checks {base:?} requires could not be read, so one that has not reported is \
                 not listed: {e}"
            ));
            Required::Nothing
        }
    }
}

pub async fn run_status(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &StatusArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    let checks = status_for(&api, &found, !emit.machine()).await;

    let shown = escape::shown(emit.term(), found.pr.clone())?;
    emit.one_text(&found.pr, |term| {
        let mut view = common::detail(&shown, term, false);
        let mut table = Table::new(term);
        table.row([
            "mergeable".to_owned(),
            if found.pr.merged {
                "already merged".to_owned()
            } else if found.pr.mergeable {
                "yes".to_owned()
            } else {
                "no (conflict or merge rule)".to_owned()
            },
        ]);
        table.row([
            "checks".to_owned(),
            match &checks {
                Some(s) if s.statuses.is_empty() => "none configured".to_owned(),
                Some(s) => status_checks::summary(s),
                None => "unknown".to_owned(),
            },
        ]);
        table.row(["comments".to_owned(), found.pr.comments.to_string()]);
        table.row(["review comments".to_owned(), found.pr.review_comments.to_string()]);
        view.push('\n');
        view.push_str(&table.render_to_string());
        view
    })
}

/// The combined status, but only when something is going to print it.
///
/// Two rules, both load-bearing:
///
/// * Best-effort. `pr status` is a summary, and a repository whose status endpoint is unavailable
///   should still get the pull request's state and mergeability rather than an error — which is
///   why this answers `Option` and not `Result`.
/// * Bug this prevents: `fjo pr status --json state` paying for a status request that only the
///   human table reads. The machine path prints the pull request alone, and `pr status --json`
///   is precisely the shape a script polls in a loop, so that wasted call was being made once a
///   second.
///
/// Takes a bare [`Api`] rather than the [`Runtime`] it comes from, so a `FakeTransport` test can
/// assert the request this does *not* make without a network or a config file.
async fn status_for(api: &Api, found: &common::Found, wanted: bool) -> Option<CombinedStatus> {
    if !wanted {
        return None;
    }
    let sha = head_sha(&found.pr)?;
    status_checks::combined(api, &found.slug, &sha).await.ok()
}

/// The commit the checks are attached to. A head the server reports without a well-formed id has
/// nothing to look checks up for.
fn head_sha(pr: &forgejo_model::PullRequest) -> Option<CommitSha> {
    pr.head.as_ref().and_then(|h| h.sha.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::types::RepoSlug;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    /// Bug this prevents: a pull request with no head commit leaving an earlier run's checks in
    /// `--output`'s file, read by a script as this pull request's.
    #[test]
    fn a_pull_request_with_no_head_replaces_an_old_output_file() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            forgejo_core::http::transport::Canned::json(200, r#"{"number":5}"#),
        );
        let argv = ["pr", "checks", "5", "-R", "o/r"];
        let saved = testing::saved_over_stale(&argv, &std::sync::Arc::new(fake), testing::checkout);
        assert_eq!(saved, "");
    }

    /// `pr checks 5` with `statuses` reported and `branch` as the answer for its base, `main`:
    /// the exit code, and what was said about it.
    fn checked(state: &str, statuses: &str, branch: Canned) -> (i32, String, Vec<String>) {
        let pr = format!(
            r#"{{"number":5,"state":"{state}","head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let status = format!(r#"{{"sha":"{SHA}","state":"success","statuses":[{statuses}]}}"#);
        let on = |fake, path: &str, answer| {
            testing::on(fake, "GET", &format!("/api/v1/repos/o/r/{path}"), answer)
        };
        let fake = on(testing::transport(), "pulls/5", Canned::json(200, pr));
        let fake = on(fake, &format!("commits/{SHA}/status"), Canned::json(200, status));
        let fake = std::sync::Arc::new(on(fake, "branches/main", branch));
        let argv = ["pr", "checks", "5", "-R", "o/r"];
        let (result, said) = testing::run_said(&argv, fake, testing::checkout);
        let pending = match result.as_ref().map_err(forgejo_core::Error::kind) {
            Err(forgejo_core::ErrorKind::ChecksPending { pending, .. }) => pending.clone(),
            _ => Vec::new(),
        };
        (result.map_or_else(|e| i32::from(e.exit_code()), |()| 0), said, pending)
    }

    /// Bug this prevents: `pr checks && pr merge` going on before the required check, which had
    /// not started yet, has reported anything.
    #[test]
    fn a_required_check_that_has_not_reported_is_pending() {
        const LINT: &str = r#"{"id":1,"context":"ci/lint","status":"success"}"#;
        const BAD: &str = r#"{"id":1,"context":"ci/lint","status":"failure"}"#;
        let main = |enabled: bool, contexts: &str| {
            Canned::json(
                200,
                format!(
                    r#"{{"name":"main","protected":true,"enable_status_check":{enabled},"status_check_contexts":{contexts}}}"#
                ),
            )
        };
        let build = r#"["ci/build","ci/lint"]"#;
        let missing = vec!["ci/build (required, not reported yet)".to_owned()];
        let (code, _, pending) = checked("open", LINT, main(true, build));
        assert_eq!((code, pending), (8, missing.clone()));
        let (code, _, pending) = checked("open", "", main(true, build));
        assert_eq!((code, pending.len()), (8, 2), "{pending:?}");
        assert_eq!(checked("open", "", main(true, "[]")).0, 8, "at least one has to report");
        assert_eq!(checked("open", BAD, main(true, build)).0, 1, "a failure outranks it");
        assert_eq!(checked("open", LINT, main(true, r#"["ci/*"]"#)).0, 0);
        assert_eq!(checked("open", LINT, main(false, build)).0, 0, "the requirement is off");
        assert_eq!(checked("closed", LINT, main(true, build)).0, 0, "nothing left to require");

        let (code, said, _) = checked("open", LINT, Canned::json(403, r#"{"message":"no"}"#));
        assert_eq!(code, 0);
        assert!(said.contains(r#"the checks "main" requires could not be read"#), "{said}");
    }

    /// Bug this prevents — the reported one. `fjo pr status --json state` fetched the combined
    /// commit status and then threw it away: the machine path prints the pull request alone, and
    /// the status only ever reaches the human table. `pr status --json` is exactly the shape a
    /// script polls in a loop, so that was a wasted request once a second.
    #[tokio::test]
    async fn the_machine_path_does_not_fetch_checks_it_will_not_print() {
        let head = forgejo_model::PrBranchInfo {
            sha: SHA.to_owned(),
            ..forgejo_model::PrBranchInfo::default()
        };
        let found = common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: forgejo_model::PullRequest {
                number: forgejo_core::types::ids::IssueIndex::new(42),
                head: Some(head),
                ..forgejo_model::PullRequest::default()
            },
        };
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            &format!("/api/v1/repos/them/proj/commits/{SHA}/status"),
            forgejo_core::http::transport::Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[]}}"#),
            ),
        ));
        let api = testing::api_at(testing::EXAMPLE, fake.clone());

        assert!(status_for(&api, &found, false).await.is_none());
        assert_eq!(fake.call_count(), 0, "--json must not pay for checks: {:?}", fake.calls());

        // ...and the human table still gets them, in one request.
        assert!(status_for(&api, &found, true).await.is_some());
        assert_eq!(fake.call_count(), 1);
        assert_eq!(fake.calls()[0].path, format!("/api/v1/repos/them/proj/commits/{SHA}/status"));
    }
}
