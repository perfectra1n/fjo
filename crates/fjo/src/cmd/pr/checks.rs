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
use forgejo_model::CombinedStatus;

use super::common;
use crate::args::PrSelector;
use crate::cmd::status_checks::{self, Checked};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::escape;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show CI checks for a pull request.

Exit codes: 0 for passed or no checks, 1 for failed checks, 8 for pending checks.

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
    };
    status_checks::show(rt, emit, &api, at).await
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
