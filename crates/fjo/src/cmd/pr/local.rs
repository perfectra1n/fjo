//! `fjo pr list --local` — this clone's branches, each with its pull request and checks.
//!
//! The rows are local branches (`git for-each-ref refs/heads`), not pull requests, so `--json`
//! has its own field table ([`FIELDS`]). A branch is matched to a pull request by its head: by
//! name for a pull request whose head is in this repository, and by head commit for any (a
//! fork's, checked out as `pr/N`). An open pull request wins over a closed one; among closed ones
//! only the most recent [`CLOSED_SCAN`] are looked at, so a repository with thousands of old pull
//! requests is not walked. Each open match's checks are read, at most four at a time.

use std::collections::{BTreeMap, BTreeSet};

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::context::git::LocalBranch;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_model::PullRequest;
use futures::{StreamExt, TryStreamExt};

use super::record::{self, Clone};
use super::{checks, common};
use crate::args::{PrState, StateFilter};
use crate::cmd::status_checks::{self, Reading, Required, Scope};
use crate::cmd::support::Window;
use crate::output::project::{FieldKind, FieldSpec};
use crate::output::table::Table;

/// How many open pull requests are read, at most.
const OPEN_SCAN: usize = 500;
/// How many recently closed pull requests are read, at most.
pub const CLOSED_SCAN: usize = 100;

/// `--json` fields of `pr list --local`.
pub const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "branch", kind: FieldKind::Str, doc: "local branch name" },
    FieldSpec { name: "current", kind: FieldKind::Bool, doc: "whether it is checked out" },
    FieldSpec { name: "commit", kind: FieldKind::Str, doc: "the branch's tip, full id" },
    FieldSpec { name: "number", kind: FieldKind::Int, doc: "its pull request, or null" },
    FieldSpec {
        name: "state",
        kind: FieldKind::Enum(&["open", "draft", "merged", "closed"]),
        doc: "the pull request's state, or null",
    },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the pull request's title, or null" },
    FieldSpec { name: "url", kind: FieldKind::Str, doc: "the pull request's web page, or null" },
    FieldSpec {
        name: "head_sha",
        kind: FieldKind::Str,
        doc: "the pull request's head commit on the server, or null",
    },
    FieldSpec {
        name: "checks",
        kind: FieldKind::Enum(&["none", "passed", "pending", "failed"]),
        doc: "an open pull request's checks, or null",
    },
];

/// One local branch and what the server knows about it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LocalRow {
    pub branch: String,
    pub current: bool,
    pub commit: String,
    pub number: Option<i64>,
    pub state: Option<&'static str>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub head_sha: Option<String>,
    /// The branch it is to be merged into, whose protection says which checks it needs.
    #[serde(skip)]
    pub base: Option<String>,
    pub checks: Option<&'static str>,
}

/// [`rows`]: the rows, a note for each open pull request whose checks could not be read, and how
/// many local branches there are in all (more than the rows when a limit left some out).
pub struct Listed {
    pub rows: Vec<LocalRow>,
    pub notes: Vec<String>,
    pub total: usize,
}

/// The rows for this clone's branches in `slug` that `window` shows.
///
/// A pull request whose checks cannot be read keeps its row, with the checks unknown (`None`)
/// and a note saying why, rather than failing the whole list.
pub async fn rows(clone: Clone<'_>, api: &Api, slug: &RepoSlug, window: Window) -> Result<Listed> {
    let git = clone.git;
    let mut branches = git.local_branches()?;
    let total = branches.len();
    let current = git.current_branch().ok().flatten();
    // The current branch first, so a limit never leaves out the one you are on; the rest keep
    // their order.
    if let Some(at) = branches.iter().position(|b| Some(&b.name) == current.as_ref()) {
        let here = branches.remove(at);
        branches.insert(0, here);
    }
    window.apply_vec(&mut branches);
    let (prs, capped) = pull_requests(api, slug).await?;
    let mut notes = Vec::new();
    if capped {
        notes.push(format!(
            "only the {OPEN_SCAN} most recently updated open pull requests were matched; a branch \
             of an older one shows none"
        ));
    }
    // A branch `pr checkout` made records its pull request: its match, whatever it is named or
    // tracks, unless that pull request is closed and an open one matches.
    let recorded = record::recorded_checkouts(git);
    let recorded_pr = |b: &LocalBranch| {
        recorded.iter().filter(|(name, _, _)| *name == b.name).find_map(|(name, repo, n)| {
            prs.iter().find(|pr| record::record_names((name, repo, *n), slug, pr))
        })
    };
    let mut rows: Vec<LocalRow> = branches
        .iter()
        .map(|b| {
            // The record wins while its pull request is open, or when no open one matches;
            // an open pull request always wins over a closed record.
            let chosen = common::the_branchs(recorded_pr(b), matching(clone, slug, b, &prs));
            row(b, current.as_deref(), chosen)
        })
        .collect();
    // The branch you are on, matched to nothing in what was read, is looked up as `pr view`
    // looks it up, so the two agree on it at least. One lookup, for that branch alone.
    if let Some(at) = rows.iter().position(|r| r.current && r.number.is_none())
        && let Ok(pr) = common::of_current(api, clone, slug, &rows[at].branch).await?
        // Under the by-name rule `matching` keeps: a branch named like the base or default
        // branch is a pull request's only while that is open.
        && (PrState::from(&pr).is_open() || !record::protected_name(&branches[at].name, &pr))
    {
        rows[at] = row(&branches[at], current.as_deref(), Some(&pr));
    }
    let open = |r: &LocalRow| matches!(r.state, Some("open" | "draft"));
    // What each base branch requires, read once however many of the rows are into it: a required
    // check that is missing keeps a pull request from being merged as a failed one does.
    let bases: BTreeSet<&str> =
        rows.iter().filter(|r| open(r)).filter_map(|r| r.base.as_deref()).collect();
    let required: BTreeMap<&str, Required> = futures::stream::iter(bases)
        .map(|base| async move { (base, checks::required(api, slug, base).await) })
        .buffered(4)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .filter_map(|(base, read)| match read {
            Ok(required) => Some((base, required)),
            Err(e) => {
                notes.push(checks::unread_rule(base, &e));
                None
            }
        })
        .collect();
    let required = &required;
    let checks: Vec<Result<Option<&'static str>>> =
        futures::stream::iter(rows.iter().map(|r| async move {
            match r.head_sha.as_deref().map(str::parse::<CommitSha>) {
                Some(Ok(sha)) if open(r) => {
                    let status = status_checks::combined(api, slug, &sha).await?;
                    let required = r.base.as_deref().and_then(|base| required.get(base));
                    let required = required.unwrap_or(&Required::Nothing);
                    Ok(Some(Reading::new(status, required, Scope::All).verdict().as_str()))
                }
                _ => Ok(None),
            }
        }))
        .buffered(4)
        .collect()
        .await;
    for (row, checks) in rows.iter_mut().zip(checks) {
        row.checks = checks.unwrap_or_else(|e| {
            let why = e.to_string();
            let why = why.lines().next().unwrap_or_default();
            let n = row.number.unwrap_or_default();
            notes.push(format!("the checks of #{n} ({}) could not be read: {why}", row.branch));
            None
        });
    }
    Ok(Listed { rows, notes, total })
}

/// The open pull requests, then the most recently closed ones; and whether the open ones reached
/// [`OPEN_SCAN`], so that some may be missing.
async fn pull_requests(api: &Api, slug: &RepoSlug) -> Result<(Vec<PullRequest>, bool)> {
    let list = |state: StateFilter, take: usize| {
        let query = forgejo_client::query::RepoListPullRequestsQuery::default()
            .with_state(state.as_query())
            .with_sort("recentupdate");
        api.repo().list_pull_requests(&slug.owner, &slug.name, &query).take(take).try_collect()
    };
    let (open, closed): (Vec<PullRequest>, Vec<PullRequest>) = futures::try_join!(
        list(StateFilter::Open, OPEN_SCAN),
        list(StateFilter::Closed, CLOSED_SCAN)
    )?;
    let capped = open.len() >= OPEN_SCAN;
    Ok((open.into_iter().chain(closed).collect(), capped))
}

/// `branch`'s pull request. Open ones first, then closed; within each, the one whose head it is
/// ([`record::is_the_branchs`]), then by commit anywhere (`feature`, checked out under another
/// name), so an old closed pull request of the same name never hides an open one.
///
/// Never by commit for the pull request's base or the default branch ([`record::protected`]), whose
/// tip is the head commit after a fast-forward merge, nor for a branch cut from the updated base
/// ([`record::commit_match_is_the_heads`]). By name for one of those two only while the pull request
/// is open (git-flow's `develop` into `main`): a merged one whose head was `main` is not the local
/// `main` for ever after.
fn matching<'a>(
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &LocalBranch,
    prs: &'a [PullRequest],
) -> Option<&'a PullRequest> {
    let open = |pr: &&PullRequest| PrState::from(*pr).is_open();
    let the_head = |pr: &&PullRequest| {
        record::is_the_branchs(clone, slug, branch, pr)
            && (open(pr) || !record::protected_name(&branch.name, pr))
    };
    let by_commit = |pr: &&PullRequest| {
        pr.head.as_ref().is_some_and(|h| !h.sha.is_empty() && h.sha == branch.tip)
            && !record::protected(branch, pr)
            && record::commit_match_is_the_heads(clone.git, branch, pr)
    };
    let (opened, closed): (Vec<&PullRequest>, Vec<&PullRequest>) = prs.iter().partition(open);
    [opened, closed].into_iter().find_map(|group| {
        group.iter().copied().find(the_head).or_else(|| group.iter().copied().find(by_commit))
    })
}

fn row(branch: &LocalBranch, current: Option<&str>, pr: Option<&PullRequest>) -> LocalRow {
    LocalRow {
        branch: branch.name.clone(),
        current: current == Some(branch.name.as_str()),
        commit: branch.tip.clone(),
        number: pr.map(|p| p.number.get()),
        state: pr.map(|p| PrState::from(p).as_str()),
        title: pr.map(|p| p.title.clone()),
        url: pr.map(|p| p.html_url.clone()),
        head_sha: pr.and_then(|p| p.head.as_ref()).map(|h| h.sha.clone()),
        base: pr.and_then(|p| p.base.as_ref()).map(|b| b.r#ref.clone()).filter(|b| !b.is_empty()),
        checks: None,
    }
}

/// The human view: `*` on the branch you are on, then its pull request and checks.
pub fn draw(rows: &[LocalRow], t: &mut Table) {
    t.headers(["", "BRANCH", "PR", "STATE", "CHECKS", "TITLE"]);
    for r in rows {
        let dash = || "-".to_owned();
        t.row([
            if r.current { "*".to_owned() } else { String::new() },
            r.branch.clone(),
            r.number.map_or_else(dash, |n| format!("#{n}")),
            r.state.map_or_else(dash, str::to_owned),
            r.checks.map_or_else(dash, str::to_owned),
            r.title.clone().unwrap_or_else(dash),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::config::Instance;
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;
    use crate::global::GlobalOpts;

    const OPEN: &str = r#"[
        {"number":3,"title":"feature work","state":"open","html_url":"https://forge.test/o/r/pulls/3",
         "head":{"ref":"feature","sha":"1111111111111111111111111111111111111111","repo":{"full_name":"o/r"}}},
        {"number":4,"title":"from a fork","state":"open","html_url":"https://forge.test/o/r/pulls/4",
         "head":{"ref":"feature","sha":"2222222222222222222222222222222222222222","repo":{"full_name":"alice/r"}}}
    ]"#;
    const CLOSED: &str = r#"[
        {"number":1,"title":"old \u001b[2J one","state":"closed","merged":true,"html_url":"https://forge.test/o/r/pulls/1",
         "head":{"ref":"done","sha":"3333333333333333333333333333333333333333","repo":{"full_name":"o/r"}}}
    ]"#;

    fn server() -> Arc<forgejo_core::http::FakeTransport> {
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, if c.query_param("state") == Some("open") { OPEN } else { CLOSED })
        });
        // The fork's head has no CI: Forgejo answers 404, which is "none".
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/2222222222222222222222222222222222222222/status",
            Canned::json(404, r#"{"message":"not found"}"#),
        );
        Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/1111111111111111111111111111111111111111/status",
            Canned::json(
                200,
                r#"{"state":"pending","statuses":[{"context":"ci","status":"pending"}]}"#,
            ),
        ))
    }

    /// `git`, read against the test host.
    fn clone(git: &FakeGit) -> Clone<'_> {
        static HOST: std::sync::LazyLock<Instance> =
            std::sync::LazyLock::new(|| Instance::alone("forge.test").unwrap());
        Clone { git, host: &HOST }
    }

    fn git() -> FakeGit {
        FakeGit::repo()
            .with_branch("feature")
            .with_local_branch(
                "feature",
                "1111111111111111111111111111111111111111",
                Some("origin"),
            )
            .with_local_branch("pr/4", "2222222222222222222222222222222222222222", None)
            .with_local_branch("done", "3333333333333333333333333333333333333333", None)
            .with_local_branch("orphan", "4444444444444444444444444444444444444444", None)
    }

    async fn listed() -> Vec<LocalRow> {
        let api = testing::api(server());
        let listed =
            rows(clone(&git()), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert!(listed.notes.is_empty(), "{:?}", listed.notes);
        listed.rows
    }

    /// Bug this prevents: one pull request whose checks could not be read failed the whole list.
    /// That row's checks are unknown (null) and a note says why; the other rows are as they were.
    #[tokio::test]
    async fn checks_that_cannot_be_read_leave_that_row_unknown() {
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, if c.query_param("state") == Some("open") { OPEN } else { CLOSED })
        });
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/2222222222222222222222222222222222222222/status",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        // `feature`'s status route is not answered: the read fails.
        let api = testing::api(fake);
        let listed =
            rows(clone(&git()), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        let checks: Vec<_> = listed.rows.iter().map(|r| (r.branch.as_str(), r.checks)).collect();
        assert_eq!(
            checks,
            [("feature", None), ("pr/4", Some("none")), ("done", None), ("orphan", None)]
        );
        assert_eq!(listed.notes.len(), 1, "{:?}", listed.notes);
        assert!(
            listed.notes[0].contains("#3") && listed.notes[0].contains("feature"),
            "{:?}",
            listed.notes
        );
    }

    /// Bug this prevents: a pull request with a required check that never started listed as
    /// `passed`.
    #[tokio::test]
    async fn a_missing_required_check_is_pending_in_the_list_too() {
        let head = "1111111111111111111111111111111111111111";
        let open = r#"[{"number":3,"state":"open","base":{"ref":"main"},"head":{"ref":"feature",
            "sha":"1111111111111111111111111111111111111111","repo":{"full_name":"o/r"}}}]"#;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", {
            move |c| {
                testing::paged(c, if c.query_param("state") == Some("open") { open } else { "[]" })
            }
        });
        let on = |fake, path: &str, body: &str| {
            testing::on(fake, "GET", &format!("/api/v1/repos/o/r/{path}"), Canned::json(200, body))
        };
        let passed = r#"{"statuses":[{"id":1,"context":"lint","status":"success"}]}"#;
        let fake = on(fake, &format!("commits/{head}/status"), passed);
        let rule = r#"{"name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#;
        let api = testing::api(Arc::new(on(fake, "branches/main", rule)));
        let git = FakeGit::repo().with_local_branch("feature", head, Some("origin"));
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert_eq!((listed.rows[0].number, listed.rows[0].checks), (Some(3), Some("pending")));
        assert_eq!(listed.notes, Vec::<String>::new());
    }

    #[tokio::test]
    async fn local_rows_match_branches_to_prs_and_mark_current() {
        let rows = listed().await;
        let summary: Vec<_> = rows
            .iter()
            .map(|r| (r.branch.as_str(), r.current, r.number, r.state, r.checks))
            .collect();
        assert_eq!(
            summary,
            [
                ("feature", true, Some(3), Some("open"), Some("pending")),
                ("pr/4", false, Some(4), Some("open"), Some("none")),
                ("done", false, Some(1), Some("merged"), None),
                ("orphan", false, None, None, None),
            ]
        );
    }

    /// Bug this prevents: a fork's `feature` taken for this repository's `feature` because the
    /// names agree. The fork's pull request matches the branch holding its commit, `pr/4`.
    #[tokio::test]
    async fn a_forks_pr_matches_by_head_sha_not_name() {
        let rows = listed().await;
        assert_eq!(rows[0].number, Some(3), "feature is #3, not the fork's #4");
        assert_eq!(rows[1].number, Some(4));
    }

    /// Bug this prevents: the local `main` shown as the old, merged pull request whose head was
    /// a `main` (into a release branch, with `main` the default), forever. A branch named like
    /// the pull request's base or default branch matches by name only while that pull request is
    /// open: git-flow's `develop` → `main` still shows on `develop`.
    #[tokio::test]
    async fn a_protected_name_matches_only_an_open_pull_request_by_name() {
        let closed = r#"[{"number":9,"title":"old","state":"closed","merged":true,
            "head":{"ref":"main","sha":"9999999999999999999999999999999999999999","repo":{"full_name":"o/r"}},
            "base":{"ref":"release","repo":{"full_name":"o/r","default_branch":"main"}}}]"#;
        let open = r#"[{"number":10,"title":"flow","state":"open",
            "head":{"ref":"develop","sha":"8888888888888888888888888888888888888888","repo":{"full_name":"o/r"}},
            "base":{"ref":"main","repo":{"full_name":"o/r","default_branch":"develop"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(
                    c,
                    if c.query_param("state") == Some("open") { open } else { closed },
                )
            },
        ));
        let git = FakeGit::repo()
            .with_branch("main")
            .with_local_branch("main", "1111111111111111111111111111111111111111", Some("origin"))
            .with_local_branch(
                "develop",
                "7777777777777777777777777777777777777777",
                Some("origin"),
            );
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        let numbers: Vec<_> = listed.rows.iter().map(|r| (r.branch.as_str(), r.number)).collect();
        assert_eq!(numbers, [("main", None), ("develop", Some(10))]);
    }

    #[tokio::test]
    async fn the_table_marks_the_current_branch() {
        let mut t = Table::new(&crate::output::Term::tty(100));
        draw(&listed().await, &mut t);
        let shown = t.render_to_string();
        assert!(shown.lines().any(|l| l.starts_with('*') && l.contains("feature")), "{shown}");
    }

    #[test]
    fn local_outside_a_checkout_is_a_usage_error() {
        let fake = Arc::new(testing::transport());
        let err = testing::run_argv(&["pr", "list", "--local"], fake.clone(), FakeGit::not_a_repo)
            .expect_err("no clone, no branches");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--local"), "{err}");
        assert_eq!(fake.call_count(), 0);
        // And the flags it cannot honour are refused before anything is asked.
        for extra in [&["-R", "x/y"][..], &["-s", "closed"]] {
            let mut argv = vec!["pr", "list", "--local"];
            argv.extend_from_slice(extra);
            let err = testing::run_argv(&argv, fake.clone(), git).expect_err("refused");
            assert_eq!(err.exit_code(), 2, "{extra:?}: {err}");
        }
    }

    #[test]
    fn local_json_uses_local_fields() {
        let (result, out) = testing::run_captured(
            &["pr", "list", "--local", "--json", "branch,number,checks"],
            server(),
            git_in_o_r,
        );
        result.unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(
            rows[0],
            serde_json::json!({"branch": "feature", "number": 3, "checks": "pending"})
        );
        assert_eq!(
            rows[3],
            serde_json::json!({"branch": "orphan", "number": null, "checks": null})
        );
    }

    fn git_in_o_r() -> FakeGit {
        git().with_remote("origin", "https://forge.test/o/r.git")
    }

    /// Bug this prevents: `pr/10`, which `pr checkout` made for git-flow's `develop` → `main`
    /// and which tracks `develop`, listed with no pull request: not named after it, and moved
    /// past its head. The pull request recorded on it is its match.
    #[tokio::test]
    async fn a_branch_checkout_recorded_shows_its_pull_request() {
        let open = r#"[{"number":10,"title":"flow","state":"open",
            "head":{"ref":"develop","sha":"8888888888888888888888888888888888888888","repo":{"full_name":"o/r"}},
            "base":{"ref":"main","repo":{"full_name":"o/r","default_branch":"develop"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(c, if c.query_param("state") == Some("open") { open } else { "[]" })
            },
        ));
        let git = FakeGit::repo().with_branch("main").with_tracking_branch(
            "pr/10",
            "9999999999999999999999999999999999999999",
            "origin",
            "develop",
        );
        record::record_checkout(
            &git,
            "pr/10",
            &RepoSlug::new("o", "r"),
            forgejo_core::types::ids::IssueIndex::new(10),
        )
        .unwrap();
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert_eq!(listed.rows[0].branch, "pr/10");
        assert_eq!(listed.rows[0].number, Some(10));
    }

    /// Bug this prevents: `next-thing`, cut from `main` after #1 was fast-forwarded into it,
    /// listed as #1's branch because its tip is #1's head. A commit-only match that the base
    /// already contains, on a branch not tracking the head, is no match.
    #[tokio::test]
    async fn a_branch_cut_from_the_updated_base_is_not_labelled_with_the_pull_request() {
        let tip = "3333333333333333333333333333333333333333";
        let git = FakeGit::repo()
            .with_branch("main")
            .with_local_branch("main", tip, Some("origin"))
            .with_local_branch("next-thing", tip, None)
            .with_ancestor(tip, "refs/heads/main");
        let closed = r#"[{"number":1,"title":"old","state":"closed","merged":true,
            "head":{"ref":"done","sha":"3333333333333333333333333333333333333333","repo":{"full_name":"o/r"}},
            "base":{"ref":"main","repo":{"full_name":"o/r"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(
                    c,
                    if c.query_param("state") == Some("open") { "[]" } else { closed },
                )
            },
        ));
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        let next = listed.rows.iter().find(|r| r.branch == "next-thing").expect("listed");
        assert_eq!(next.number, None, "{next:?}");
    }

    /// Bug this prevents: `feature`, which `pr checkout` once made for #1 (now merged), listed
    /// as #1 though #3, open, has it as its head now. The record wins only for an open pull
    /// request, or when no open one matches; an open pull request always wins.
    #[tokio::test]
    async fn an_open_pull_request_wins_over_a_recorded_closed_one() {
        let git = git();
        record::record_checkout(
            &git,
            "feature",
            &RepoSlug::new("o", "r"),
            forgejo_core::types::ids::IssueIndex::new(1),
        )
        .unwrap();
        let api = testing::api(server());
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        let feature = listed.rows.iter().find(|r| r.branch == "feature").expect("listed");
        assert_eq!(feature.number, Some(3), "{feature:?}");
    }

    /// Bug this prevents: a recorded pull request trusted for a branch named like its base or
    /// default branch (a `main` recorded by mistake, or by a `-b main` checkout), labelling the
    /// local `main` with it. The record is read under the same rule `pr clean` reads it.
    #[tokio::test]
    async fn a_record_on_the_base_branch_is_not_trusted() {
        let git = FakeGit::repo().with_branch("other").with_local_branch(
            "main",
            "7777777777777777777777777777777777777777",
            Some("origin"),
        );
        record::record_checkout(
            &git,
            "main",
            &RepoSlug::new("o", "r"),
            forgejo_core::types::ids::IssueIndex::new(10),
        )
        .unwrap();
        let open = r#"[{"number":10,"title":"t","state":"open",
            "head":{"ref":"feature","sha":"8888888888888888888888888888888888888888","repo":{"full_name":"o/r"}},
            "base":{"ref":"main","repo":{"full_name":"o/r"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(c, if c.query_param("state") == Some("open") { open } else { "[]" })
            },
        ));
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        let main = listed.rows.iter().find(|r| r.branch == "main").expect("listed");
        assert_eq!(main.number, None, "{main:?}");
    }

    /// Bug this prevents: `-L 2` on a clone whose current branch sorts last leaving that branch
    /// out, the one a person most wants to see. The current branch is always listed, first.
    #[tokio::test]
    async fn a_limit_keeps_the_current_branch_first() {
        let git = FakeGit::repo()
            .with_branch("zz")
            .with_local_branch("aa", "1111111111111111111111111111111111111111", None)
            .with_local_branch("bb", "2222222222222222222222222222222222222222", None)
            .with_local_branch("zz", "4444444444444444444444444444444444444444", None);
        let two = Window::whole(&GlobalOpts { limit: Some(2), ..GlobalOpts::default() });
        let api = testing::api(server());
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), two).await.unwrap();
        let names: Vec<_> = listed.rows.iter().map(|r| r.branch.as_str()).collect();
        assert_eq!(names, ["zz", "aa"]);
        assert_eq!(listed.total, 3);
    }

    /// Bug this prevents: `pr list --local` showing the current branch with no pull request
    /// while `pr view` found one, an older pull request past the newest closed ones this list
    /// reads. The current branch, unmatched, is looked up as `pr view` looks it up.
    #[tokio::test]
    async fn the_current_branch_is_looked_up_as_pr_view_does() {
        let older = r#"[{"number":2,"title":"old","state":"closed","head":{"ref":"old","sha":"9999999999999999999999999999999999999999","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(c, if c.query_param("state") == Some("all") { older } else { "[]" })
            },
        ));
        let git = FakeGit::repo().with_branch("old").with_local_branch(
            "old",
            "1212121212121212121212121212121212121212",
            None,
        );
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert_eq!(listed.rows[0].number, Some(2), "{:?}", listed.rows[0]);
    }

    /// Bug this prevents: the local `main`, matched to nothing, looked up by name and shown as
    /// `alice/r:main`'s pull request, a fork's head that merely shares the name.
    #[tokio::test]
    async fn a_forks_head_of_the_same_name_is_not_the_current_branchs() {
        let fork = r#"[{"number":3,"title":"t","state":"open","head":{"ref":"main","label":"alice:main","sha":"9999999999999999999999999999999999999999","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r","default_branch":"main"}}}]"#;
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(
                    c,
                    if c.query_param("state") == Some("closed") { "[]" } else { fork },
                )
            },
        ));
        let git = FakeGit::repo()
            .with_branch("main")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_tracking_branch(
                "main",
                "1212121212121212121212121212121212121212",
                "origin",
                "main",
            );
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert_eq!(listed.rows[0].number, None, "{:?}", listed.rows[0]);
    }

    /// The open pull requests are read only up to a bound; when that bound is reached, a note
    /// says some may be missing.
    #[tokio::test]
    async fn a_capped_open_scan_is_noted() {
        let many: String = format!(
            "[{}]",
            (1..=OPEN_SCAN)
                .map(|n| format!(r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"h{n}","sha":"s","repo":{{"full_name":"o/r"}}}}}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        let fake = Arc::new(testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| {
                testing::paged(c, if c.query_param("state") == Some("open") { &many } else { "[]" })
            },
        ));
        let git = FakeGit::repo().with_branch("x").with_local_branch("other", "1", None);
        let api = testing::api(fake);
        let listed = rows(clone(&git), &api, &RepoSlug::new("o", "r"), Window::ALL).await.unwrap();
        assert!(
            listed.notes.iter().any(|n| n.contains(&OPEN_SCAN.to_string())),
            "{:?}",
            listed.notes
        );
    }

    /// A clone with 35 branches, none with a pull request.
    fn many_branches() -> FakeGit {
        (0..35).fold(git_in_o_r(), |g, i| {
            g.with_local_branch(&format!("b{i:02}"), &format!("{i:040}"), None)
        })
    }

    /// Bug this prevents: `pr list --local` silently stopping at 30 branches, the default limit
    /// of a server list, though every branch is already here. All of them are listed unless `-L`
    /// is given; with `-L` the rest are counted, for the "Showing N of M" banner.
    #[test]
    fn every_local_branch_is_listed_unless_limited() {
        let (result, out) = testing::run_captured(
            &["pr", "list", "--local", "--json", "branch"],
            server(),
            many_branches,
        );
        result.unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(rows.as_array().map(Vec::len), Some(39), "the 4 of git() and 35 more");

        let (result, out) = testing::run_captured(
            &["pr", "list", "--local", "-L", "5", "--json", "branch"],
            server(),
            many_branches,
        );
        result.unwrap();
        let rows: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(rows.as_array().map(Vec::len), Some(5));
    }

    #[tokio::test]
    async fn a_limit_counts_what_it_left_out() {
        let api = testing::api(server());
        let five = Window::whole(&GlobalOpts { limit: Some(5), ..GlobalOpts::default() });
        let listed =
            rows(clone(&many_branches()), &api, &RepoSlug::new("o", "r"), five).await.unwrap();
        assert_eq!((listed.rows.len(), listed.total), (5, 39));
        assert_eq!(
            crate::cmd::support::page::truncation_banner(5, Some(listed.total), "local branches")
                .as_deref(),
            Some("Showing 5 of 39 local branches")
        );
    }

    /// After a fast-forward merge `main`'s tip is the merged pull request's head; `main` is
    /// still not that pull request's branch.
    #[test]
    fn the_base_branch_is_not_matched_by_commit() {
        let sha = "5555555555555555555555555555555555555555";
        let pr: PullRequest = serde_json::from_str(&format!(
            r#"{{"number":9,"state":"closed","merged":true,"head":{{"ref":"gone","sha":"{sha}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","sha":"{sha}"}}}}"#
        ))
        .unwrap();
        let slug = RepoSlug::new("o", "r");
        let main = LocalBranch {
            name: "main".into(),
            tip: sha.into(),
            remote: Some("origin".into()),
            upstream: Some("main".into()),
        };
        assert!(
            matching(clone(&FakeGit::repo()), &slug, &main, std::slice::from_ref(&pr)).is_none()
        );
        let copy = LocalBranch { name: "review".into(), upstream: None, remote: None, ..main };
        assert_eq!(
            matching(clone(&FakeGit::repo()), &slug, &copy, std::slice::from_ref(&pr))
                .map(|p| p.number.get()),
            Some(9)
        );
    }

    /// A fork's open pull request, checked out by commit as `patch-1`, wins over an old closed
    /// pull request of this repository that was also called `patch-1`.
    #[test]
    fn an_open_forks_pr_by_commit_wins_over_a_closed_one_by_name() {
        let tip = "6666666666666666666666666666666666666666";
        let pr = |json: String| -> PullRequest { serde_json::from_str(&json).unwrap() };
        let closed = pr(r#"{"number":2,"state":"closed","head":{"ref":"patch-1","sha":"0000000000000000000000000000000000000000","repo":{"full_name":"o/r"}},"base":{"ref":"main"}}"#.to_owned());
        let fork = pr(format!(
            r#"{{"number":8,"state":"open","head":{{"ref":"patch-1","sha":"{tip}","repo":{{"full_name":"alice/r"}}}},"base":{{"ref":"main"}}}}"#
        ));
        let branch =
            LocalBranch { name: "patch-1".into(), tip: tip.into(), remote: None, upstream: None };
        let mut prs = [closed, fork];
        let hit = matching(clone(&FakeGit::repo()), &RepoSlug::new("o", "r"), &branch, &prs)
            .map(|p| p.number.get());
        assert_eq!(hit, Some(8));
        // A draft is open too, and wins the same way.
        prs[1].draft = true;
        let hit = matching(clone(&FakeGit::repo()), &RepoSlug::new("o", "r"), &branch, &prs)
            .map(|p| p.number.get());
        assert_eq!(hit, Some(8), "an open draft by commit beats a closed one by name");
    }
}
