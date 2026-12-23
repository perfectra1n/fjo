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
//! * **`-d/--draft` and `--no-assignee`.** Neither is a parameter of that route either. They are
//!   kept here under the same scan bound as `-a` and `-S`.
//! * **Several `-l`.** Forgejo answers with what carries *any* of the labels, and once for each it
//!   carries. So it is asked for the first, and the others are held against each answer.
//!
//! `-m/--milestone` and `--sort` are the server's own parameters. A milestone is a title, or its id
//! as `pr edit -m` takes it.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::PullRequest;
use futures::{StreamExt, TryStreamExt};

use super::common;
use super::record::Clone;
use crate::args::{PrSort, PrState, PrStateFilter, UserArg, open_enum};
use crate::cmd::support::filters;
use crate::cmd::support::resolve::{self, IdFallback, same_name_ci};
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
  fjo pr list -B main -l bug
  fjo pr list -m v1.2 --draft --sort oldest
  fjo pr list --local")]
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

    /// Only pull requests carrying this label. Repeatable: all of them
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Only pull requests whose title or body contains this text
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Only pull requests in this milestone: its title, or its id
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Only drafts
    #[arg(short = 'd', long)]
    pub draft: bool,

    /// Only pull requests nobody is assigned to
    #[arg(long, conflicts_with = "assignee")]
    pub no_assignee: bool,

    /// Order: oldest, recentupdate, recentclose, leastupdate, mostcomment, leastcomment or
    /// priority (default: newest first)
    #[arg(long, value_name = "ORDER", value_parser = open_enum::<PrSort>(),
          hide_possible_values = true)]
    pub sort: Option<PrSort>,

    /// This clone's branches instead, each with its pull request and checks. All of them, unless
    /// --limit or --page is given
    #[arg(long, conflicts_with_all = [
        "base", "head", "assignee", "author", "label", "search", "milestone", "draft",
        "no_assignee", "sort", "web",
    ])]
    pub local: bool,

    /// Open the pull request list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

impl Args {
    /// `--local` with `-s`, which has a default and so is no clap conflict: refused before the
    /// runtime.
    pub fn check(&self) -> Result<()> {
        if self.local && self.state != PrStateFilter::Open {
            return Err(support::usage(
                "--local lists every branch, whatever the state of its pull request; it does not \
                 take -s/--state",
            ));
        }
        Ok(())
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    if args.local && !matches!(rt.git().git_dir(), Ok(Some(_))) {
        return Err(support::usage(
            "--local lists this clone's branches, and this is not a git checkout; run it inside \
             one, or drop --local",
        ));
    }
    let api = support::api(rt);
    let repo = rt.repo(globals)?;
    let slug = repo.slug.clone();
    if args.local {
        // `-R` or `$FJO_REPO` may name another repository than this clone's, whose pull requests
        // these branches say nothing about.
        resolve::in_checkout_of(rt.git(), repo, "its own checkout with --cwd, or drop --local")?;
        return local(rt, globals, &api, &slug, emit).await;
    }

    if args.web {
        // The page has no `merged` tab, and its `closed` one shows the merged ones as well.
        support::left_behind(
            "pull request list",
            &[
                ("--state merged", args.state == PrStateFilter::Merged),
                ("--state closed", args.state == PrStateFilter::Closed),
                ("--base", args.base.is_some()),
                ("--head", args.head.is_some()),
                ("--draft", args.draft),
            ],
        );
        let filters = support::ListPage {
            state: args.state.server_state().as_query(),
            search: args.search.as_deref(),
            labels: &args.label,
            milestone: args.milestone.as_deref(),
            author: args.author.as_ref(),
            assignee: args.assignee.as_ref(),
        };
        let mut query = filters.query(&api, &slug).await?;
        if let Some(sort) = &args.sort {
            query.push(("sort", sort.as_str().to_owned()));
        }
        if args.no_assignee {
            query.push(("assignee", "-1".to_owned()));
        }
        let url = support::WebUrl::root(rt).repo(&slug)?.segment("pulls")?.query(&query);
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

/// `--local`: this clone's branches and their pull requests.
async fn local(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    emit: &mut Emit,
) -> Result<()> {
    let window = support::Window::whole(globals);
    let super::local::Listed { rows, notes, total } =
        super::local::rows(Clone::of(rt), api, slug, window).await?;
    for note in &notes {
        support::warn(note);
    }
    let shown = support::Shown::counted("local branches").total(u64::try_from(total).ok());
    emit.list(&rows, shown.window(window), |t| super::local::draw(&rows, t))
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
            return Ok(Vec::new());
        }
        support::resolve::label_ids(api, slug, &args.label).await
    };
    let resolve_assignee = async {
        match &args.assignee {
            Some(a) => a.resolve(api).await.map(Some),
            None => Ok(None),
        }
    };
    let resolve_milestone = async {
        match &args.milestone {
            Some(title) => {
                support::resolve::milestone_id(api, slug, title, IdFallback::Accept).await.map(Some)
            }
            None => Ok(None),
        }
    };
    let resolved =
        futures::join!(resolve_author, resolve_labels, resolve_assignee, resolve_milestone);
    let author = resolved.0?;
    let labels = resolved.1?;
    let assignee = resolved.2?;
    if let Some(id) = resolved.3? {
        query = query.with_milestone(id.get());
    }
    if let Some(sort) = &args.sort {
        query = query.with_sort(sort.as_str());
    }

    // Applied in the order the serial version applied them, so the query string is unchanged.
    if let Some(poster) = &author {
        query = query.with_poster(poster);
    }
    if let Some(first) = labels.first() {
        query = query.with_labels(vec![first.get()]);
    }
    let client_side = assignee.is_some()
        || args.no_assignee
        || args.draft
        || labels.len() > 1
        || args.search.is_some()
        || args.state.filters_locally();
    let scan = if client_side { window.end().saturating_mul(SCAN_FACTOR) } else { usize::MAX };

    let mut looked_at = 0_usize;
    let found = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &query)
        .take(scan)
        .inspect_ok(|_| looked_at += 1)
        .try_filter(|pr| {
            let labelled = labels.iter().all(|id| pr.labels.iter().any(|l| l.id == *id));
            std::future::ready(labelled && keep(pr, args, assignee.as_deref()))
        });
    let kept = window.drain(found).await;
    let kept = match (kept, &author) {
        (Err(e), Some(login)) => return Err(filters::blame_the_author(api, e, login).await),
        (kept, _) => kept?,
    };
    if kept.is_empty()
        && let Some(login) = &assignee
    {
        filters::exists(api, login).await?;
    }
    // Stopped by the bound, not by the end of the list: fewer rows than were asked for do not mean
    // that there are no more.
    if client_side && looked_at >= scan && kept.len() < window.cap() {
        support::warn(&format!(
            "looked at the first {scan} pull requests only; a larger --limit, or --paginate, looks \
             further"
        ));
    }
    Ok(kept)
}

/// The client-side half of the filter.
pub(crate) fn keep(pr: &PullRequest, args: &Args, assignee: Option<&str>) -> bool {
    if !args.state.admits(PrState::from(pr)) {
        return false;
    }
    if args.draft && !pr.draft {
        return false;
    }
    if args.no_assignee && (!pr.assignees.is_empty() || pr.assignee.is_some()) {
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
    use forgejo_core::http::transport::Canned;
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
            head: Some(PrBranchInfo { r#ref: "feature".to_owned(), ..PrBranchInfo::default() }),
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
            Canned::json(200, format!("[{}]", prs.join(",")))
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

    const PULLS: &str = "/api/v1/repos/o/r/pulls";

    /// The pulls route, answering one page of `body`, two milestones, three labels and one user.
    fn serving(body: &str) -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        use crate::cmd::support::testing::{on, one_page, transport};
        let fake = on(transport(), "GET", PULLS, one_page(body));
        let fake = on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            one_page(r#"[{"id":41,"title":"v1.2"},{"id":42,"title":"v2"}]"#),
        );
        let fake = on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            one_page(r#"[{"id":1,"name":"bug"},{"id":2,"name":"ui"},{"id":3,"name":"p1"}]"#),
        );
        let missing = || Canned::json(404, r#"{"message":"user does not exist"}"#);
        let fake = on(fake, "GET", "/api/v1/users/nobody", missing());
        let fake = on(fake, "GET", "/api/v1/users/bob", Canned::json(200, r#"{"login":"bob"}"#));
        std::sync::Arc::new(fake)
    }

    async fn asked(
        body: &str,
        words: &[&str],
    ) -> (Vec<i64>, forgejo_core::http::transport::RecordedCall) {
        use crate::cmd::support::testing;
        let fake = serving(body);
        let api = testing::api(fake.clone());
        let args = args(words);
        let window = support::Window::new(&GlobalOpts::default());
        let prs = fetch(&api, &RepoSlug::new("o", "r"), &args, window).await.unwrap();
        let call = testing::calls(&fake, "GET", PULLS).into_iter().next().expect("asked");
        (prs.iter().map(|p| p.number.get()).collect(), call)
    }

    #[tokio::test]
    async fn a_milestone_is_sent_as_its_id() {
        for (typed, id) in [("v1.2", "41"), ("7", "7")] {
            let (_, call) = asked("[]", &["x", "-m", typed]).await;
            assert_eq!(call.query_param("milestone"), Some(id), "-m {typed}");
        }
    }

    #[tokio::test]
    async fn sort_reaches_the_server_only_when_given() {
        let (_, call) = asked("[]", &["x", "--sort", "oldest"]).await;
        assert_eq!(call.query_param("sort"), Some("oldest"));
        let (_, call) = asked("[]", &["x"]).await;
        assert_eq!(call.query_param("sort"), None);
    }

    #[tokio::test]
    async fn draft_and_no_assignee_are_kept_here() {
        let body = r#"[
            {"number":1,"title":"WIP: one","state":"open","draft":true},
            {"number":2,"title":"two","state":"open"},
            {"number":3,"title":"three","state":"open","assignees":[{"login":"bob"}]},
            {"number":4,"title":"WIP: four","state":"open","draft":true,"assignee":{"login":"al"}}
        ]"#;
        assert_eq!(asked(body, &["x", "-d"]).await.0, [1, 4]);
        assert_eq!(asked(body, &["x", "--no-assignee"]).await.0, [1, 2]);
        assert_eq!(asked(body, &["x", "--no-assignee", "--draft"]).await.0, [1]);
    }

    /// Bug this prevents: `-l bug -l ui` listing what carries either, and twice what carries both.
    /// Forgejo is asked for the first label alone, and the rest are held against its answers.
    #[tokio::test]
    async fn several_labels_are_all_of_them() {
        let body = r#"[
            {"number":1,"state":"open","labels":[{"id":1,"name":"bug"},{"id":2,"name":"ui"}]},
            {"number":2,"state":"open","labels":[{"id":1,"name":"bug"}]}
        ]"#;
        let (got, call) = asked(body, &["x", "-l", "bug", "-l", "ui"]).await;
        assert_eq!(got, [1]);
        assert_eq!(call.query_param("labels"), Some("1"));
        assert_eq!(asked(body, &["x", "-l", "bug"]).await.0, [1, 2]);
    }

    /// Bug this prevents: a mistyped user read as "no pull requests". Forgejo answers an unknown
    /// author with a 400; an assignee is compared here, so only an empty answer needs a look.
    #[tokio::test]
    async fn a_user_nobody_has_is_not_an_empty_list() {
        use crate::cmd::support::testing;
        let refused = |fake: forgejo_core::http::FakeTransport| {
            let missing = Canned::json(404, r#"{"message":"user does not exist"}"#);
            let fake = testing::on(fake, "GET", "/api/v1/users/nobody", missing);
            testing::api(std::sync::Arc::new(fake))
        };
        let slug = RepoSlug::new("o", "r");
        let window = support::Window::new(&GlobalOpts::default());
        let poster = Canned::json(400, r#"{"message":"Poster not found"}"#);
        let api = refused(testing::on(testing::transport(), "GET", PULLS, poster));
        let e = fetch(&api, &slug, &args(&["x", "-A", "nobody"]), window).await.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(e.to_string().contains("nobody"), "{e}");

        let api = testing::api(serving("[]"));
        let e = fetch(&api, &slug, &args(&["x", "-a", "nobody"]), window).await.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let none = fetch(&api, &slug, &args(&["x", "-a", "bob"]), window).await.unwrap();
        assert!(none.is_empty(), "bob exists and has none");
    }

    /// Bug this prevents: a filter kept here that stops at its bound and reads as "there are no
    /// others". It says how far it looked.
    #[test]
    fn a_filter_that_stops_early_says_so() {
        use crate::cmd::support::testing::{checkout, run_both};
        let said = run_both(&["pr", "list", "-L", "1", "--draft"], &sixty_prs(), checkout);
        said.result.unwrap();
        assert!(said.err.contains("looked at the first 10 pull requests only"), "{}", said.err);
        let said = run_both(&["pr", "list", "-L", "1", "-S", "wip"], &sixty_prs(), checkout);
        said.result.unwrap();
        assert!(!said.err.contains("looked at"), "{}", said.err);
    }

    #[test]
    fn the_page_gets_what_it_can_show_and_names_the_rest() {
        use crate::cmd::support::testing::{checkout, run_both};
        let argv = ["pr", "list", "--web", "--sort", "oldest", "--no-assignee", "--draft"];
        let said = run_both(&argv, &serving("[]"), checkout);
        said.result.unwrap();
        assert!(said.out.contains("sort=oldest"), "{}", said.out);
        assert!(said.out.contains("assignee=-1"), "{}", said.out);
        assert!(said.err.contains("--draft"), "{}", said.err);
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
