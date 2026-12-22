//! `fjo search` — instance-wide search for repositories, issues, pull requests, users and topics.
//!
//! # Everything here works outside a checkout
//!
//! No subcommand resolves a repository, so nothing shells out to `git` and nothing fails in `/tmp`.
//! That is a requirement from `docs/porcelain-conventions.md` (`fjo search` is named in it) and it
//! is asserted by a test that runs the binary with `--repo`-less arguments in an empty directory.
//! The one place a repository *could* creep in is `issues --repo`, which is why that filter is
//! spelled `--owner`/`--repo-name` against the API's own parameters rather than reusing `-R`.
//!
//! # `code` has no API
//!
//! Forgejo 16.0.4 has no code-search endpoint at all: the instance's `/explore/code` page is web
//! UI only. `search code` therefore exists to say so and to offer `-w/--web`, which opens exactly
//! that page with the query filled in. A subcommand that explains a gap and then does the next
//! best thing beats "unrecognized subcommand", which reads as a spelling mistake.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::{Error, Result};
use forgejo_model::{Issue, Repository, TopicResponse, User};

use crate::args::{RepoKindArgs, RepoSort, UserArg, VisibilityArgs, open_enum};
use crate::args::{SortOrder, StateFilter};
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::usage;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::output::project::{FieldKind, FieldSpec};
use crate::runtime::Runtime;

/// `TopicResponse`'s own field names. Hand-written because `topicSearch`'s generated table
/// describes the *envelope* (`{"topics": […]}`) and this command unwraps it, so the envelope's
/// single `topics` key would be the only thing `--json` could select.
pub(crate) const TOPIC_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the topic's id" },
    FieldSpec { name: "topic_name", kind: FieldKind::Str, doc: "the topic" },
    FieldSpec { name: "repo_count", kind: FieldKind::Int, doc: "repositories carrying it" },
    FieldSpec { name: "created", kind: FieldKind::DateTime, doc: "when it first appeared" },
    FieldSpec { name: "updated", kind: FieldKind::DateTime, doc: "when it was last used" },
];

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Search repositories
    Repos(ReposArgs),
    /// Search issues
    Issues(IssuesArgs),
    /// Search pull requests
    Prs(IssuesArgs),
    /// Search users
    Users(QueryArgs),
    /// Search repository topics
    Topics(QueryArgs),
    /// Search code — no API exists; use -w to open the instance's code search
    Code(CodeArgs),
}

#[derive(Debug, ClapArgs)]
pub struct QueryArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ReposArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// Only repositories owned by this user or organization
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,
    /// Treat the query as a topic name
    #[arg(long)]
    pub topic: bool,
    /// Include archived repositories, or only them
    #[arg(long, value_name = "BOOL", num_args = 0..=1, default_missing_value = "true")]
    pub archived: Option<bool>,
    #[command(flatten)]
    pub visibility: VisibilityArgs,
    #[command(flatten)]
    pub kind: RepoKindArgs,
    /// Sort by `alpha`, `created`, `updated`, `size`, `id`, or `stars`
    #[arg(long, value_name = "FIELD", value_parser = open_enum::<RepoSort>(), hide_possible_values = true)]
    pub sort: Option<RepoSort>,
    /// `asc` or `desc`
    #[arg(long, value_name = "ORDER", value_enum)]
    pub order: Option<SortOrder>,
}

#[derive(Debug, ClapArgs)]
pub struct IssuesArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// `open`, `closed`, or `all`
    #[arg(short = 's', long, value_name = "STATE", value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
    /// Only issues carrying this label; repeatable
    #[arg(short = 'l', long = "label", value_name = "LABEL")]
    pub labels: Vec<String>,
    /// Only in repositories owned by this user or organization
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,
    /// Only issues assigned to you
    #[arg(long)]
    pub assigned: bool,
    /// Only issues you created
    #[arg(long)]
    pub created: bool,
    /// Only issues that mention you
    #[arg(long)]
    pub mentioned: bool,
    /// Only issues in this milestone; repeatable
    #[arg(short = 'm', long = "milestone", value_name = "TITLE")]
    pub milestones: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct CodeArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// Open the instance's code search in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // What works instead is the answer whatever output flag came with it.
    if let Cmd::Code(a) = &args.command
        && !a.web
        && globals.wants_machine_output()
    {
        return Err(no_code_api(&support::Reach::of(globals), &a.query));
    }
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::Repos(a) => repos(emit, globals, &api, a).await,
            Cmd::Issues(a) => issues(emit, globals, &api, a, false).await,
            Cmd::Prs(a) => issues(emit, globals, &api, a, true).await,
            Cmd::Users(a) => users(emit, globals, &api, a).await,
            Cmd::Topics(a) => topics(emit, globals, &api, a).await,
            Cmd::Code(a) => code(rt, globals, a),
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        // `repoSearch`'s own table is the `{ok, data}` envelope, and this command unwraps it — so
        // the field table is `Repository`'s, which is what the rows actually are.
        Cmd::Repos(_) => FieldTable::Op("repoGet"),
        Cmd::Issues(_) | Cmd::Prs(_) => FieldTable::Op("issueSearchIssues"),
        Cmd::Users(_) => FieldTable::Op("userGet"),
        Cmd::Topics(_) => FieldTable::Local(TOPIC_FIELDS),
        Cmd::Code(_) => FieldTable::Prose("Forgejo's code search is a web page, not a document"),
    }
}

/// The positional query words, joined.
///
/// Words rather than one string so `fjo search repos anvil factory` works without quoting, which
/// is how people type a search. An empty query is legal and means "everything", which is the
/// natural reading of `fjo search repos --owner acme`.
fn terms(words: &[String]) -> Option<String> {
    let joined = words.join(" ");
    (!joined.trim().is_empty()).then_some(joined)
}

async fn repos(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &ReposArgs) -> Result<()> {
    let window = support::Window::new(globals);
    let mut q = query::RepoSearchQuery {
        q: terms(&args.query),
        topic: args.topic.then_some(true),
        archived: args.archived,
        is_private: args.visibility.is_private(),
        mode: args.kind.search_mode().map(str::to_owned),
        sort: args.sort.as_ref().map(|s| s.as_str().to_owned()),
        order: args.order.map(|o| o.as_query().to_owned()),
        ..Default::default()
    };
    // `/repos/search` takes an owner *id*, not a name — so a name has to be resolved first. This
    // is the kind of thing a porcelain command exists to hide.
    if let Some(owner) = UserArg::resolve_opt(args.owner.as_ref(), api).await? {
        q.uid = Some(api.user().get(&owner).await?.id.get());
    }
    let fetch = async |page, limit| {
        let q = query::RepoSearchQuery { page: Some(page), limit, ..q.clone() };
        Ok((api.repo().search(&q).await?.data, None))
    };
    // The server's `mode` has no "not a fork, mirrors included" and no "not a mirror": those are
    // left out here, reading on until the window is full.
    let kind = args.kind;
    let repos: Vec<Repository> = if kind.given() && kind.search_mode().is_none() {
        window.pages_where(api.client(), fetch, &|repo| kind.matches(repo)).await?
    } else {
        window.pages(api.client(), fetch).await?.0
    };

    let shown = Shown::truncated("repositories").window(window);
    emit.list_value(support::to_value(&repos)?, repos.len(), shown, |t| {
        t.headers(["REPOSITORY", "VISIBILITY", "STARS", "DESCRIPTION", "UPDATED"]);
        for r in &repos {
            t.row([
                r.full_name.clone(),
                visibility(r),
                r.stars_count.to_string(),
                r.description.clone(),
                support::render::ago(r.updated_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}

async fn issues(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &IssuesArgs,
    pulls: bool,
) -> Result<()> {
    let window = support::Window::new(globals);
    let owner = UserArg::resolve_opt(args.owner.as_ref(), api).await?;
    let q = query::IssueSearchIssuesQuery {
        q: terms(&args.query),
        state: Some(args.state.as_query().to_owned()),
        // The API takes one comma-separated list, not a repeated parameter.
        labels: (!args.labels.is_empty()).then(|| args.labels.join(",")),
        milestones: (!args.milestones.is_empty()).then(|| args.milestones.join(",")),
        owner,
        assigned: args.assigned.then_some(true),
        created: args.created.then_some(true),
        mentioned: args.mentioned.then_some(true),
        // `prs` and `issues` are one endpoint with a `type` filter, which is why they share these
        // arguments rather than being two half-identical commands.
        r#type: Some(if pulls { "pulls".to_owned() } else { "issues".to_owned() }),
        ..Default::default()
    };
    let found: Vec<Issue> = window.drain(api.issue().search_issues(&q)).await?;

    let noun = if pulls { "pull requests" } else { "issues" };
    let drawn = *emit.term();
    let shown = Shown::truncated(noun).window(window);
    emit.list_value(support::to_value(&found)?, found.len(), shown, |t| {
        t.headers(["REPOSITORY", "#", "STATE", "TITLE", "LABELS", "UPDATED"]);
        for i in &found {
            t.row([
                i.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
                i.number.to_string(),
                support::render::state_cell(&drawn, i.state.as_str()),
                i.title.clone(),
                i.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>().join(", "),
                support::render::ago(i.updated_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}

async fn users(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &QueryArgs) -> Result<()> {
    let window = support::Window::new(globals);
    let (found, _): (Vec<User>, _) = window
        .pages(api.client(), async |page, limit| {
            let q = query::UserSearchQuery {
                q: terms(&args.query),
                page: Some(page),
                limit,
                ..Default::default()
            };
            Ok((api.user().search(&q).await?.data, None))
        })
        .await?;

    let shown = Shown::truncated("users").window(window);
    emit.list_value(support::to_value(&found)?, found.len(), shown, |t| {
        t.headers(["LOGIN", "NAME", "LOCATION", "FOLLOWERS"]);
        for u in &found {
            t.row([
                u.login.clone(),
                u.full_name.clone(),
                u.location.clone(),
                u.followers_count.to_string(),
            ]);
        }
    })
}

async fn topics(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &QueryArgs) -> Result<()> {
    let window = support::Window::new(globals);
    let (found, _): (Vec<TopicResponse>, _) = window
        .pages(api.client(), async |page, limit| {
            let q = query::TopicSearchQuery { q: terms(&args.query), page: Some(page), limit };
            Ok((api.topic().search(&q).await?.topics, None))
        })
        .await?;

    let shown = Shown::truncated("topics").window(window);
    emit.list_value(support::to_value(&found)?, found.len(), shown, |t| {
        t.headers(["TOPIC", "REPOSITORIES", "UPDATED"]);
        for topic in &found {
            t.row([
                topic.topic_name.clone(),
                topic.repo_count.to_string(),
                support::render::ago(topic.updated.as_ref(), Blank::Empty),
            ]);
        }
    })
}

/// Code search: explain the gap, and open the web UI if asked.
fn code(rt: &Runtime, globals: &GlobalOpts, args: &CodeArgs) -> Result<()> {
    if args.web {
        let query = terms(&args.query).unwrap_or_default();
        let url = support::WebUrl::root(rt).path("explore/code").query(&[("q", &query)]);
        return support::Interact::of(rt).open(&url);
    }
    Err(no_code_api(&support::Reach::of(globals), &args.query))
}

/// Why `search code` cannot search, with the two commands that can, for the same `words`: each
/// word one quoted operand, behind `--` when one starts with `-`.
fn no_code_api(reach: &support::Reach<'_>, words: &[String]) -> Error {
    let on = |verb| words.iter().fold(reach.command(verb), |cmd, word| cmd.operand(word));
    let web = on("search code").flag("--web");
    let repos = on("search repos");
    usage(format!(
        "Forgejo code search is only available in the web interface. Open it with:\n  {web}\nor search repository names and descriptions:\n  {repos}"
    ))
}

fn visibility(r: &Repository) -> String {
    if r.private {
        "private".to_owned()
    } else if r.internal {
        "internal".to_owned()
    } else {
        "public".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use futures::TryStreamExt;
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    #[test]
    fn query_words_are_joined_and_an_empty_query_is_legal() {
        assert_eq!(terms(&["anvil".into(), "factory".into()]).as_deref(), Some("anvil factory"));
        assert_eq!(terms(&[]), None);
        assert_eq!(terms(&["   ".into()]), None);
    }

    /// `--owner` is a *name* and `/repos/search` wants a numeric `uid`, so the name is resolved
    /// first. Bug this prevents: sending `uid=acme`, which Forgejo answers with an empty result set
    /// rather than an error — a filter that silently matches nothing.
    #[tokio::test]
    async fn an_owner_name_is_resolved_to_a_uid() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/users/acme",
                    Canned::json(200, r#"{"id":42,"login":"acme"}"#),
                )
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/search",
                    Canned::json(200, r#"{"ok":true,"data":[]}"#),
                ),
        );
        let api = api_for(fake.clone());
        let uid = api.user().get("acme").await.unwrap().id.get();
        let q = query::RepoSearchQuery { uid: Some(uid), ..Default::default() };
        api.repo().search(&q).await.unwrap();
        let search = fake.calls().last().unwrap().query.clone();
        assert!(search.contains("uid=42"), "{search}");
    }

    /// `issues` and `prs` are the same endpoint with `type=`. Bug this prevents: `search prs`
    /// returning issues, which is what happens when the filter is forgotten.
    #[tokio::test]
    async fn prs_and_issues_differ_only_by_the_type_filter() {
        let fake = Arc::new(FakeTransport::new().on(
            "GET".parse().unwrap(),
            "/api/v1/repos/issues/search",
            Canned::json(200, "[]"),
        ));
        let api = api_for(fake.clone());
        for kind in ["issues", "pulls"] {
            let q = query::IssueSearchIssuesQuery {
                r#type: Some(kind.to_owned()),
                state: Some("open".to_owned()),
                labels: Some("bug,ci".to_owned()),
                ..Default::default()
            };
            let _: Vec<Issue> = api.issue().search_issues(&q).try_collect().await.unwrap();
        }
        let queries: Vec<String> = fake
            .calls()
            .iter()
            .filter(|c| c.path.ends_with("/issues/search"))
            .map(|c| c.query.clone())
            .collect();
        assert!(queries[0].contains("type=issues"), "{queries:?}");
        assert!(queries[1].contains("type=pulls"), "{queries:?}");
        // Labels are one comma-separated parameter rather than a repeated one; percent-encoded
        // (`%2C`) is fine, since the server decodes before splitting.
        assert!(
            queries[0].contains("labels=bug,ci") || queries[0].contains("labels=bug%2Cci"),
            "{queries:?}"
        );
    }

    /// Bug this prevents: a limit above one page that stops at the first page. `-L 5` asks for no
    /// more than it needs; `-L 60` reads on until a page comes back empty or the limit is met.
    #[tokio::test]
    async fn a_limit_stops_the_walk_and_not_before() {
        use crate::cmd::support::testing;
        // Fifty users, all on page 1.
        let fifty = || {
            Arc::new(FakeTransport::new().on_fn(
                "GET".parse().unwrap(),
                "/api/v1/users/search",
                |call| {
                    let first = matches!(call.query_param("page"), None | Some("1"));
                    let users: Vec<String> = (1..=50)
                        .filter(|_| first)
                        .map(|n| format!(r#"{{"login":"u{n}"}}"#))
                        .collect();
                    Canned::json(200, format!(r#"{{"ok":true,"data":[{}]}}"#, users.join(",")))
                },
            ))
        };
        for (limit, rows, asked) in
            [(5, 5, &["page=1 limit=5"][..]), (60, 50, &["page=1 limit=60", "page=2 limit=60"][..])]
        {
            let fake = fifty();
            let globals = GlobalOpts { limit: Some(limit), ..GlobalOpts::default() };
            let out = testing::emitted(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                |e| {
                    futures::executor::block_on(users(
                        e,
                        &globals,
                        &api_for(fake.clone()),
                        &QueryArgs { query: vec!["u".into()] },
                    ))
                },
            );
            assert_eq!(out.lines().count(), rows, "-L {limit}: {out}");
            assert_eq!(testing::page_requests(&fake, "/api/v1/users/search"), asked, "-L {limit}");
        }
    }

    /// Bug this prevents: `search users --paginate` printing the first page and stopping, because
    /// the search routes answer an envelope the `Link`-following paginator never sees.
    #[tokio::test]
    async fn paginate_walks_a_search_route_page_by_page() {
        let fake = Arc::new(FakeTransport::new().on_fn(
            "GET".parse().unwrap(),
            "/api/v1/users/search",
            |call| {
                let page: u32 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let data =
                    if page <= 2 { format!(r#"[{{"login":"u{page}"}}]"#) } else { "[]".into() };
                Canned::json(200, format!(r#"{{"ok":true,"data":{data}}}"#))
            },
        ));
        let globals = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        let out = crate::cmd::support::testing::emitted(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            |e| {
                futures::executor::block_on(users(
                    e,
                    &globals,
                    &api_for(fake.clone()),
                    &QueryArgs { query: vec!["u".into()] },
                ))
            },
        );
        assert_eq!(
            out.lines().map(|l| l.split('\t').next().unwrap()).collect::<Vec<_>>(),
            ["u1", "u2"]
        );
        let pages: Vec<String> =
            fake.calls().iter().filter_map(|c| c.query_param("page").map(str::to_owned)).collect();
        assert_eq!(pages, ["1", "2", "3"]);
    }

    /// Code search has no endpoint, and the refusal has to name the two things that do work.
    #[test]
    fn code_search_explains_the_missing_api() {
        let e = no_code_api(&support::Reach::of(&GlobalOpts::default()), &["anvil".to_owned()]);
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("code search is only available in the web interface"), "{msg}");
        assert!(msg.contains("--web"), "{msg}");
        assert!(msg.contains("fjo search repos anvil"), "{msg}");
        let typed =
            no_code_api(&support::Reach::of(&GlobalOpts::default()), &["a && b".to_owned()])
                .to_string();
        assert!(typed.contains("fjo search code 'a && b' --web"), "{typed}");
    }

    /// Bug this prevents: `fjo search code -- -x 'a b'` advising `fjo search code -x a b --web`,
    /// where `-x` is read as a flag and `a b` as two words. Each suggestion, pasted, searches
    /// for exactly what was asked.
    #[test]
    fn code_search_suggestions_parse_back_to_the_same_query() {
        let words = vec!["-x".to_owned(), "a b".to_owned(), "it's".to_owned()];
        crate::session::ran_against(&"h.example".parse().unwrap());
        let msg = no_code_api(&support::Reach::of(&GlobalOpts::default()), &words).to_string();
        let suggested: Vec<&str> =
            msg.lines().map(str::trim).filter(|l| l.starts_with("fjo ")).collect();
        assert_eq!(suggested.len(), 2, "{msg}");
        for (line, leaf) in suggested.into_iter().zip(["code", "repos"]) {
            let m = crate::cmd::support::testing::parse_back(line)
                .unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(
                crate::cmd::support::testing::leaf_values(&m, &["search", leaf], "query"),
                words,
                "{line}"
            );
        }
    }

    #[test]
    fn search_repos_output_goldens() {
        let repos = vec![
            Repository {
                full_name: "acme/anvil".into(),
                description: "heavy things".into(),
                stars_count: 12,
                ..Default::default()
            },
            Repository { full_name: "acme/secret".into(), private: true, ..Default::default() },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(90), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("full_name,private".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("repoGet"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&repos).unwrap(),
                        repos.len(),
                        Shown::truncated("repositories"),
                        |t| {
                            t.headers([
                                "REPOSITORY",
                                "VISIBILITY",
                                "STARS",
                                "DESCRIPTION",
                                "UPDATED",
                            ]);
                            for r in &repos {
                                t.row([
                                    r.full_name.clone(),
                                    visibility(r),
                                    r.stars_count.to_string(),
                                    r.description.clone(),
                                    String::new(),
                                ]);
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const REPO: &str = r#"{"id":9,"full_name":"acme/anvil","private":false,"internal":false,"stars_count":3,"description":"Heavy"}"#;
    const ISSUE: &str = r#"[{"id":1,"number":4,"title":"Too heavy","state":"open","labels":[{"id":2,"name":"bug"}],"repository":{"id":9,"full_name":"acme/anvil"}}]"#;
    const USER: &str =
        r#"{"id":1,"login":"ada","full_name":"Ada L","location":"London","followers_count":2}"#;
    const TOPICS: &str = r#"{"topics":[{"id":1,"topic_name":"rust","repo_count":5}]}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaf
    /// that prints no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let repos = format!(r#"{{"ok":true,"data":[{REPO}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/search", move |c| {
            t::numbered(c, &repos, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on(fake, "GET", "/api/v1/repos/issues/search", t::one_page(ISSUE));
        let users = format!(r#"{{"ok":true,"data":[{USER}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/users/search", move |c| {
            t::numbered(c, &users, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on_fn(fake, "GET", "/api/v1/topics/search", |c| {
            t::numbered(c, TOPICS, r#"{"topics":[]}"#)
        });

        let runs: [&[&str]; 14] = [
            &["search", "repos", "anvil"],
            &["search", "repos", "anvil", "--json", "full_name,stars_count"],
            &["search", "repos", "--json"],
            &["search", "issues", "heavy"],
            &["search", "issues", "heavy", "--jq", ".[].title"],
            &["search", "prs", "heavy", "--json", "number"],
            &["search", "users", "ada"],
            &["search", "users", "ada", "--json", "login"],
            &["search", "topics", "rust"],
            &["search", "topics", "rust", "--json", "topic_name,repo_count"],
            &["search", "topics", "--json"],
            &["search", "code", "fn"],
            &["search", "code", "fn", "--json"],
            &["search", "code", "fn", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    /// Bug this prevents: `--source` or `--no-mirrors`, which the server's `mode` cannot say,
    /// leaving the page short of `-L`, or a mirror counted as "not a fork" being left out.
    #[test]
    fn a_kind_the_server_cannot_filter_is_filtered_here_until_the_window_is_full() {
        fn server() -> forgejo_core::http::transport::FakeTransport {
            let settings = Canned::json(200, r#"{"max_response_items":2}"#);
            let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
            t::on_fn(fake, "GET", "/api/v1/repos/search", |c| {
                let page =
                    |rows: &str| Canned::json(200, format!(r#"{{"ok":true,"data":[{rows}]}}"#));
                let row = |name: &str, fork: bool, mirror: bool| {
                    format!(r#"{{"full_name":"o/{name}","fork":{fork},"mirror":{mirror}}}"#)
                };
                match c.query.split('&').find_map(|p| p.strip_prefix("page=")) {
                    Some("1") => page(&[row("f1", true, false), row("m1", false, true)].join(",")),
                    Some("2") => page(&[row("f2", true, false), row("s1", false, false)].join(",")),
                    Some("3") => {
                        page(&[row("s2", false, false), row("s3", false, false)].join(","))
                    }
                    _ => page(""),
                }
            })
        }
        for (flags, names, pages, mode) in [
            (&["--source", "-L", "2"][..], "o/m1 o/s1", 2, None),
            (&["--no-mirrors", "-L", "2"], "o/f1 o/f2", 2, None),
            (&["--source", "-L", "9"], "o/m1 o/s1 o/s2 o/s3", 4, None),
            (&["--source", "-L", "2", "--page", "2"], "o/s2 o/s3", 3, None),
            (&["--fork", "-L", "2"], "o/f1 o/m1", 1, Some("mode=fork")),
            (&["--source", "--no-mirrors", "-L", "2"], "o/f1 o/m1", 1, Some("mode=source")),
        ] {
            let fake = Arc::new(server());
            let mut argv = vec!["search", "repos", "--jq", "map(.full_name) | join(\" \")"];
            argv.extend(flags);
            let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            result.expect("search");
            assert_eq!(printed.trim(), names, "{flags:?}");
            let calls = t::calls(&fake, "GET", "/api/v1/repos/search");
            assert_eq!(calls.len(), pages, "{flags:?}: {:?}", t::requests(&fake));
            let sent = calls[0].query.split('&').find(|p| p.starts_with("mode="));
            assert_eq!(sent, mode, "{flags:?}");
        }
    }

    /// `--public` and `--visibility public` ask for public repositories, as `--private` does for
    /// private ones: the parameter is a filter whichever way it points.
    #[test]
    fn a_visibility_is_asked_of_the_server() {
        for (flags, sent) in [
            (&["--private"][..], Some("is_private=true")),
            (&["--public"], Some("is_private=false")),
            (&["--visibility", "public"], Some("is_private=false")),
            (&[], None),
        ] {
            let empty = Canned::json(200, r#"{"ok":true,"data":[]}"#);
            let fake = Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/search", empty));
            let argv = [&["search", "repos", "x"][..], flags].concat();
            t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.expect("search");
            let calls = t::calls(&fake, "GET", "/api/v1/repos/search");
            let asked = calls[0].query.split('&').find(|p| p.starts_with("is_private="));
            assert_eq!(asked, sent, "{flags:?}");
        }
    }
}
