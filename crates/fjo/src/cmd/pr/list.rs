//! `fjo pr list` — the table people will look at most.
//!
//! Two filters are done here rather than by the server, and both for the same reason: the endpoint
//! does not have them.
//!
//! * **`-s merged`.** Forgejo's `state` is `open`/`closed`/`all` and nothing else; a merged pull
//!   request is a *closed* one with `merged: true`. So `merged` asks the server for `closed` and
//!   keeps the merged ones, and `closed` asks for `closed` and keeps the rest. Passing `merged`
//!   through to the API would return an empty list with no error.
//! * **`-a/--assignee` and `-S/--search`.** `GET /repos/{owner}/{repo}/pulls` has neither. The
//!   issue endpoint does, but it answers with `Issue` objects rather than `PullRequest` ones, which
//!   would change every `--json` field name for one filter — see `docs/output.md` on never
//!   inventing field names.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::ErrorKind;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::LabelId;
use forgejo_model::PullRequest;
use futures::{StreamExt, TryStreamExt};

use super::common;
use crate::args::{PrState, PrStateFilter, UserArg};
use crate::cmd::support::filters;
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;
use crate::runtime::Runtime;

/// How many rows to look at per row kept, at most, when a client-side filter is in play.
///
/// Without a bound, `-a nobody -L 30` on a busy repository would walk every pull request ever
/// opened looking for a thirtieth match. Ten pages' worth of slack is generous for a real filter and
/// finite for an empty one. `--paginate` without a limit has no bound: it was asked for everything.
const SCAN_FACTOR: usize = 10;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List pull requests (open by default).

-s merged lists merged pull requests; -s closed lists closed, unmerged requests.
Piped output is tab-separated. Use -L or --limit to cap the result count.

  fjo pr list
  fjo pr list -s merged -L 10
  fjo pr list -A @me --json number,title
  fjo pr list -B main -l bug")]
pub struct Args {
    /// open, closed, merged, or all
    #[arg(short = 's', long, value_name = "STATE", value_enum,
          default_value_t = PrStateFilter::Open)]
    pub state: PrStateFilter,

    /// Only pull requests targeting this branch
    #[arg(short = 'B', long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub base: Option<String>,

    /// Only pull requests from this branch
    #[arg(short = 'H', long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub head: Option<String>,

    /// Only pull requests assigned to this user; `@me` is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Option<UserArg>,

    /// Only pull requests opened by this user; `@me` is you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,

    /// Only pull requests carrying this label. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Only pull requests whose title or body contains this text
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Open the pull request list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let slug = rt.repo(globals)?.slug.clone();

    if args.web {
        // The page has no `merged` tab, and its `closed` one shows the merged ones as well.
        support::left_behind(
            "pull request list",
            &[
                ("--state merged", args.state == PrStateFilter::Merged),
                ("--state closed", args.state == PrStateFilter::Closed),
                ("--base", args.base.is_some()),
                ("--head", args.head.is_some()),
            ],
        );
        let filters = support::ListPage {
            state: args.state.server_state().as_query(),
            search: args.search.as_deref(),
            labels: &args.label,
            milestone: None,
            author: args.author.as_ref(),
            assignee: args.assignee.as_ref(),
        };
        let url = support::WebUrl::root(rt)
            .repo(&slug)?
            .segment("pulls")?
            .query(&filters.query(&api, &slug).await?);
        return support::Interact::of(rt).open(&url);
    }

    let window = support::Window::new(globals);
    let prs = fetch(&api, &slug, args, window).await?;

    if emit.machine() {
        return emit.json(&prs);
    }
    if prs.is_empty() {
        let otherwise = format!("no {} pull requests", args.state);
        let note = window.empty_note(None, otherwise);
        if window.skips() {
            return emit.empty(&note);
        }
        support::note(rt.term(), &note);
    }
    let drawn = *emit.term();
    emit.text(&table(&prs, &drawn))
}

async fn fetch(
    api: &Api,
    slug: &RepoSlug,
    args: &Args,
    window: support::Window,
) -> Result<Vec<PullRequest>> {
    let mut query = forgejo_client::query::RepoListPullRequestsQuery::default()
        .with_state(args.state.server_state().as_query());
    if let Some(base) = &args.base {
        query = query.with_base(base);
    }
    if let Some(head) = &args.head {
        query = query.with_head(head);
    }
    // `--author @me --assignee @me` used to be two identical `GET /user` requests one after the
    // other, with the label lookup in between; all three depend on nothing but the command line,
    // so they run at the same time. `join!` with a fixed unwrap order rather than `try_join!`, so
    // a command with two bad names reports the same one it always did.
    let resolve_author = async {
        match &args.author {
            Some(a) => a.resolve(api).await.map(Some),
            None => Ok(None),
        }
    };
    let resolve_labels = async {
        if args.label.is_empty() {
            return Ok(None);
        }
        support::resolve::label_ids(api, slug, &args.label).await.map(Some)
    };
    let resolve_assignee = async {
        match &args.assignee {
            Some(a) => a.resolve(api).await.map(Some),
            None => Ok(None),
        }
    };
    let resolved = futures::join!(resolve_author, resolve_labels, resolve_assignee);
    let author = resolved.0?;
    let labels = resolved.1?;
    let assignee = resolved.2?;

    // Applied in the order the serial version applied them, so the query string is unchanged.
    if let Some(poster) = &author {
        query = query.with_poster(poster);
    }
    if let Some(ids) = labels {
        query = query.with_labels(ids.into_iter().map(LabelId::get).collect());
    }
    let client_side = assignee.is_some() || args.search.is_some() || args.state.filters_locally();
    let scan = if client_side { window.end().saturating_mul(SCAN_FACTOR) } else { usize::MAX };

    let found = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &query)
        .take(scan)
        .try_filter(|pr| std::future::ready(keep(pr, args, assignee.as_deref())));
    let found = window.drain(found).await;
    match (&found, &author, &assignee) {
        // Forgejo's bare 400 for an author nobody has (`ListPullRequests`).
        (Err(e), Some(login), _)
            if matches!(e.kind(), ErrorKind::Validation { status: 400, .. }) =>
        {
            filters::exists(api, login).await?;
        }
        // It has no filter for assignees, so a login nobody has would read as somebody without
        // pull requests.
        (Ok(prs), _, Some(login)) if prs.is_empty() => filters::exists(api, login).await?,
        _ => {}
    }
    found
}

/// The client-side half of the filter.
pub(crate) fn keep(pr: &PullRequest, args: &Args, assignee: Option<&str>) -> bool {
    if !args.state.admits(PrState::from(pr)) {
        return false;
    }
    if let Some(who) = assignee {
        let assigned = pr.assignees.iter().any(|u| same_name_ci(&u.login, who))
            || pr.assignee.as_ref().is_some_and(|u| same_name_ci(&u.login, who));
        if !assigned {
            return false;
        }
    }
    if let Some(text) = &args.search {
        let needle = text.to_lowercase();
        if !pr.title.to_lowercase().contains(&needle) && !pr.body.to_lowercase().contains(&needle) {
            return false;
        }
    }
    true
}

pub(crate) fn table(prs: &[PullRequest], term: &Term) -> String {
    let mut t = Table::new(term);
    t.headers(["NUMBER", "TITLE", "BRANCH", "STATE", "UPDATED"]);
    for pr in prs {
        t.row(common::row(pr, term));
    }
    t.render_to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::types::ids::IssueIndex;
    use forgejo_model::{PrBranchInfo, StateType, User};

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    fn pr(number: i64, state: &str, merged: bool) -> PullRequest {
        PullRequest {
            number: IssueIndex::new(number),
            title: format!("change {number}"),
            state: StateType::from(state),
            merged,
            head: Some(PrBranchInfo { label: "feature".to_owned(), ..PrBranchInfo::default() }),
            ..PullRequest::default()
        }
    }

    /// Bug this prevents: passing `-s merged` to the API, which answers with an empty list and no
    /// error — so the command reports "no pull requests matched" for a repository full of them.
    #[test]
    fn merged_is_translated_for_the_server_and_filtered_here() {
        let merged = pr(1, "closed", true);
        let abandoned = pr(2, "closed", false);
        assert!(keep(&merged, &args(&["fjo", "-s", "merged"]), None));
        assert!(!keep(&abandoned, &args(&["fjo", "-s", "merged"]), None));
        // ...and `closed` is the complement, so the two answers are disjoint.
        assert!(!keep(&merged, &args(&["fjo", "-s", "closed"]), None));
        assert!(keep(&abandoned, &args(&["fjo", "-s", "closed"]), None));
        // `all` keeps both.
        assert!(keep(&merged, &args(&["fjo", "-s", "all"]), None));
        assert!(keep(&abandoned, &args(&["fjo", "-s", "all"]), None));
    }

    #[test]
    fn the_assignee_filter_looks_at_both_shapes_the_api_sends() {
        let mut one = pr(1, "open", false);
        one.assignee = Some(User { login: "alice".to_owned(), ..User::default() });
        let mut many = pr(2, "open", false);
        many.assignees = vec![User { login: "Bob".to_owned(), ..User::default() }];

        assert!(keep(&one, &args(&["fjo"]), Some("alice")));
        // Logins are compared case-insensitively, as Forgejo treats them.
        assert!(keep(&many, &args(&["fjo"]), Some("bob")));
        assert!(!keep(&one, &args(&["fjo"]), Some("bob")));
    }

    #[test]
    fn the_search_filter_covers_the_title_and_the_body() {
        let mut p = pr(1, "open", false);
        p.body = "fixes the PARSER".to_owned();
        assert!(keep(&p, &args(&["fjo", "-S", "parser"]), None));
        assert!(keep(&p, &args(&["fjo", "-S", "change 1"]), None));
        assert!(!keep(&p, &args(&["fjo", "-S", "unrelated"]), None));
    }

    #[test]
    fn table_snapshots_for_a_terminal_and_a_pipe() {
        let prs = vec![pr(3, "open", false), pr(1, "closed", true)];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&prs, &Term::tty(80)));
        report.push_str("== piped\n");
        report.push_str(&table(&prs, &Term::piped()));
        insta::assert_snapshot!(report);
    }

    /// A repository of 60 pull requests where the even-numbered ones carry `wip` in the title.
    fn sixty_prs() -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let prs: Vec<String> = (page * 50 - 49..=page * 50)
                .filter(|n| *n <= 60)
                .map(|n| {
                    let wip = if n % 2 == 0 { "wip " } else { "" };
                    format!(r#"{{"number":{n},"title":"{wip}change {n}","state":"open"}}"#)
                })
                .collect();
            forgejo_core::http::transport::Canned::json(200, format!("[{}]", prs.join(",")))
        });
        std::sync::Arc::new(fake)
    }

    async fn numbers(words: &[&str], globals: GlobalOpts) -> Vec<i64> {
        let fake = sixty_prs();
        let api = crate::cmd::support::testing::api(fake);
        let args = args(words);
        let window = support::Window::new(&globals);
        let prs = fetch(&api, &RepoSlug::new("o", "r"), &args, window).await.unwrap();
        prs.iter().map(|p| p.number.get()).collect()
    }

    /// `--page` counts the rows that match, so page 1 is what the list shows without `--page`
    /// and page 2 carries on from it, whatever the client-side filter skipped on the way.
    #[tokio::test]
    async fn page_two_is_the_next_slice_of_matching_pull_requests() {
        let five = || GlobalOpts { limit: Some(5), ..GlobalOpts::default() };
        let page = |n: &str| GlobalOpts { page: n.parse().ok(), ..five() };
        assert_eq!(numbers(&["x"], page("2")).await, [6, 7, 8, 9, 10]);
        assert_eq!(
            numbers(&["x", "--search", "wip"], page("2")).await,
            [12, 14, 16, 18, 20],
            "the second five matches, not the matches among rows 6 to 10"
        );
        assert_eq!(numbers(&["x", "--search", "wip"], five()).await, [2, 4, 6, 8, 10]);
        assert!(numbers(&["x", "--search", "wip"], page("7")).await.is_empty());
    }

    /// Bug this prevents: `pr list --paginate` stopping at 30.
    #[tokio::test]
    async fn paginate_lists_every_pull_request() {
        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!(numbers(&["x"], all).await.len(), 60);
    }

    /// Bug this prevents: `-a typo` answering "no open pull requests", as if there were somebody
    /// of that name without any, and `-A typo` answering Forgejo's bare 400.
    #[test]
    fn a_user_who_does_not_exist_is_an_error() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let run = |argv: &[&str]| {
            let fake = t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
                match c.query_param("poster") {
                    Some("typo") => Canned::json(400, r#"{"message":"user does not exist"}"#),
                    _ => t::one_page("[]"),
                }
            });
            let fake = t::on(fake, "GET", "/api/v1/users/typo", Canned::json(404, "{}"));
            let ada = Canned::json(200, r#"{"id":2,"login":"ada"}"#);
            let fake = std::sync::Arc::new(t::on(fake, "GET", "/api/v1/users/ada", ada));
            t::run_captured(&[&["pr", "list"], argv].concat(), fake, t::checkout)
        };
        for flag in ["-a", "-A"] {
            let (result, out) = run(&[flag, "typo"]);
            let e = result.expect_err(flag);
            assert_eq!((e.exit_code(), out.as_str()), (5, ""), "{flag}: {e}");
            assert!(e.to_string().contains("typo"), "{flag}: {e}");
            run(&[flag, "ada"]).0.expect(flag);
        }
    }

    #[test]
    fn the_default_state_is_open() {
        assert_eq!(args(&["fjo"]).state, PrStateFilter::Open);
    }
}
