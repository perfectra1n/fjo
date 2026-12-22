//! `fjo repo list` — repositories for you, a user, or an organization.
//!
//! The context inference is the whole of it: no argument means *your* repositories, including the
//! private ones, which is `GET /user/repos` rather than `GET /users/{me}/repos` — the latter shows
//! only what a stranger could see, and a `repo list` that silently omitted your private work would
//! be worse than no command.
//!
//! Filtering is client-side. `GET /repos/search` has server-side `archived`, `is_private` and
//! `mode=fork|source` parameters, but answers a different question: what matches among everything
//! you can see, not what is yours. The filters run before `--limit` is counted, so `-L 20
//! --archived` is twenty archived repositories, at the cost of fetching rows we then discard.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::NotFound;
use forgejo_model::Repository;
use futures::TryStreamExt;

use crate::args::{RepoKindArgs, UserArg, Visibility, VisibilityArgs};
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::OwnerKind;
use crate::cmd::support::select::{self, Next, Picked, SelectArg, Selectable};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List repositories.

Without an owner, lists your repositories, including private ones. With a user
or organization, lists their repositories that you can access. --starred and
--watched list the repositories the owner (or you) starred or watch instead.
Columns: name, description, visibility, and last update. Piped output is TSV.
On a terminal, --select picks one, shows it, and offers to clone, fork or open it.

  fjo repo list
  fjo repo list forgejo --source -L 100
  fjo repo list --mirror --language go
  fjo repo list --starred
  fjo repo list acme --select
  fjo repo list | cut -f1")]
pub struct Args {
    /// User or organization. Defaults to you
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    #[command(flatten)]
    pub kind: RepoKindArgs,

    /// Only archived repositories
    #[arg(long, conflicts_with = "no_archived")]
    pub archived: bool,

    /// Skip archived repositories
    #[arg(long)]
    pub no_archived: bool,

    #[command(flatten)]
    pub visibility: VisibilityArgs,

    /// Only repositories carrying this topic
    #[arg(long, value_name = "TOPIC", value_parser = crate::args::topic_name)]
    pub topic: Option<String>,

    /// Only repositories whose main language is this (case-insensitive)
    #[arg(long, value_name = "LANGUAGE")]
    pub language: Option<String>,

    /// Repositories OWNER (or you) starred, instead of the ones they own
    #[arg(long, conflicts_with = "watched")]
    pub starred: bool,

    /// Repositories OWNER (or you) watch, instead of the ones they own
    #[arg(long)]
    pub watched: bool,

    /// Open the owner's repository list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,

    #[command(flatten)]
    pub select: SelectArg,
}

/// Which of an account's collections is walked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The repositories the account owns.
    Owned,
    /// The repositories it starred.
    Starred,
    /// The repositories it watches.
    Watched,
}

impl Source {
    /// The flag that asks for a list only a user has.
    fn flag(self) -> Option<&'static str> {
        match self {
            Self::Owned => None,
            Self::Starred => Some("--starred"),
            Self::Watched => Some("--watched"),
        }
    }

    /// The tab of a user's page that lists it.
    fn tab(self) -> &'static str {
        match self {
            Self::Owned => "repositories",
            Self::Starred => "stars",
            Self::Watched => "watching",
        }
    }
}

impl Args {
    fn source(&self) -> Source {
        match (self.starred, self.watched) {
            (true, _) => Source::Starred,
            (_, true) => Source::Watched,
            (false, false) => Source::Owned,
        }
    }
}

/// List, or with `--select` pick one: the [`Picked`] is run by the caller once the runtime has
/// ended.
pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    emit: &mut Emit,
) -> Result<Option<Picked>> {
    let api = support::api(rt);
    let owner = UserArg::resolve_opt(args.owner.as_ref(), &api).await?;

    if args.web {
        let who = match &owner {
            Some(o) => o.clone(),
            None => crate::args::user::me(&api).await?,
        };
        // Asked only when it matters, and never about you, who are a user.
        let matters = args.topic.is_some() || args.source() != Source::Owned;
        let named = args.owner.as_ref().and_then(UserArg::login).is_some();
        let org = matters && named && is_org(&api, args, &who).await?;
        if org && let Some(topic) = &args.topic {
            support::warn(&format!(
                "Forgejo's page of an organization's repositories cannot search topics alone; it \
                 opens on {topic} in names, descriptions and topics"
            ));
        }
        if args.language.is_some() {
            support::note(
                rt.term(),
                "the page takes --language in its exact case, as in Go or JavaScript",
            );
        }
        let url = support::WebUrl::root(rt).segment(&who)?.query(&page_query(args, org));
        support::Interact::of(rt).open(&url)?;
        return Ok(None);
    }
    if args.select.select {
        select::ensure_can_pick(rt)?;
    }

    let window = support::Window::new(globals);
    let repos = fetch(&api, owner.as_deref(), args, window).await?;
    if repos.is_empty()
        && let Some(named) = args.owner.as_ref().and_then(UserArg::login)
    {
        could_have_any(&api, args, named).await?;
    }

    if args.select.select {
        if repos.is_empty() {
            emit.empty(&window.empty_note(None, "no repositories".to_owned()))?;
            return Ok(None);
        }
        let me = whoami(rt, &api).await?;
        let rows: Vec<Row<'_>> = repos
            .iter()
            .map(|repo| Row { repo, mine: me.as_deref().is_some_and(|me| owned_by(repo, me)) })
            .collect();
        return select::pick(rt, &rows, "repository", window, select::carry_globals(rt, globals));
    }

    if emit.machine() {
        emit.json(&repos)?;
        return Ok(None);
    }
    if repos.is_empty() {
        let note = window.empty_note(None, "no repositories".to_owned());
        if window.skips() {
            emit.empty(&note)?;
            return Ok(None);
        }
        support::note(rt.term(), &note);
    }
    let drawn = *emit.term();
    emit.text(&table(&repos, &drawn))?;
    Ok(None)
}

/// Whether `who`'s page is an organization's. That page has no tabs: it answers `?tab=stars` with
/// the organization's own repositories, which look like the stars and are not, so `--starred` and
/// `--watched` are refused for one. An owner that cannot be read is taken for a user otherwise.
async fn is_org(api: &Api, args: &Args, who: &str) -> Result<bool> {
    let Some(flag) = args.source().flag() else { return Ok(api.org().get(who).await.is_ok()) };
    match support::resolve::owner_kind(api, who).await? {
        OwnerKind::User => Ok(false),
        OwnerKind::Org(org) => Err(stars_nothing(&org, flag)),
        OwnerKind::Unknown(e) => Err(e.with_hint(format!(
            "could not tell whether {who} is a user or an organization, whose page has no list \
             for {flag}: use a token that may read organizations (read:organization), or drop \
             --web to list them here"
        ))),
    }
}

/// The refusal of `--starred` or `--watched` for an organization, on its page and in the terminal.
fn stars_nothing(org: &str, flag: &str) -> forgejo_core::Error {
    support::usage(format!(
        "{org} is an organization, which stars and watches nothing; drop {flag} to list its own \
         repositories"
    ))
}

/// Refuse an empty list of what `owner` starred or watches when it is an organization: Forgejo
/// takes one for a user there and answers that there is none. Asked only once the list is empty.
async fn could_have_any(api: &Api, args: &Args, owner: &str) -> Result<()> {
    let Some(flag) = args.source().flag() else { return Ok(()) };
    match support::resolve::owner_kind(api, owner).await? {
        OwnerKind::User => Ok(()),
        OwnerKind::Org(org) => Err(stars_nothing(&org, flag)),
        // The list is a user's own answer unless this is one: said, not refused.
        OwnerKind::Unknown(_) => {
            support::warn(&format!(
                "warning: could not tell whether {owner} is an organization, for which this list \
                 is always empty: the token may not read organizations (read:organization)."
            ));
            Ok(())
        }
    }
}

/// A repository as `--select` offers it: whether it is yours decides whether forking is offered.
struct Row<'a> {
    repo: &'a Repository,
    mine: bool,
}

/// Who you are, to tell your own repositories (which cannot be forked into your account) from
/// the rest. Unknown when there is no credential (no request is made) or the server will not say
/// (401/403): then nothing counts as yours, and forking is offered, for the server to refuse if
/// it must.
async fn whoami(rt: &Runtime, api: &Api) -> Result<Option<String>> {
    me_or_none(api, rt.client().is_authenticated()).await
}

async fn me_or_none(api: &Api, authenticated: bool) -> Result<Option<String>> {
    if !authenticated {
        return Ok(None);
    }
    match crate::args::user::me(api).await {
        Ok(login) => Ok(Some(login)),
        Err(e) if e.exit_code() == 4 => Ok(None),
        Err(e) => Err(e),
    }
}

fn owned_by(repo: &Repository, login: &str) -> bool {
    repo.owner.as_ref().is_some_and(|o| o.login.eq_ignore_ascii_case(login))
}

impl Selectable for Row<'_> {
    fn label(&self) -> String {
        let about = self.repo.description.lines().next().unwrap_or_default().trim();
        if about.is_empty() {
            self.repo.full_name.clone()
        } else {
            format!("{}  {about}", self.repo.full_name)
        }
    }

    fn view(&self) -> Next {
        Next::new("View", ["repo", "view", self.repo.full_name.as_str()])
    }

    fn actions(&self) -> Vec<Next> {
        let name = self.repo.full_name.as_str();
        let mut next = vec![Next::new("Clone", ["repo", "clone", name])];
        if !self.mine {
            next.push(Next::new("Fork", ["repo", "fork", name]));
        }
        next.push(Next::new("Open in the browser", ["browse", "-R", name]));
        next
    }
}

/// The filters as the owner's page takes them, on each of its tabs. A user's page searches topics
/// only with `topic`; an organization's (`org`) does not know it, and searches names,
/// descriptions and topics for `q`.
fn page_query(args: &Args, org: bool) -> Vec<(&'static str, &str)> {
    let mut query = vec![("tab", args.source().tab())];
    let kind = args.kind;
    let private = args.visibility.is_private();
    for (name, yes, no) in [
        ("fork", kind.fork, kind.source),
        ("mirror", kind.mirror, kind.no_mirrors),
        ("archived", args.archived, args.no_archived),
        ("private", private == Some(true), private == Some(false)),
    ] {
        if yes || no {
            query.push((name, if yes { "true" } else { "false" }));
        }
    }
    if let Some(topic) = &args.topic {
        if !org {
            query.push(("topic", "true"));
        }
        query.push(("q", topic.as_str()));
    }
    if let Some(language) = &args.language {
        query.push(("language", language.as_str()));
    }
    query
}

/// Walk the right collection, filtering as we go, until the window is full.
async fn fetch(
    api: &Api,
    owner: Option<&str>,
    args: &Args,
    window: support::Window,
) -> Result<Vec<Repository>> {
    let wanted = |repos: forgejo_core::http::ItemStream<Repository>| {
        window.drain(repos.try_filter(|repo| std::future::ready(keep(repo, args))))
    };
    let owner = match (args.source(), owner) {
        (Source::Owned, Some(owner)) => owner,
        (Source::Owned, None) => {
            let query = forgejo_client::query::UserCurrentListReposQuery::default();
            return wanted(api.user().current_list_repos(&query)).await;
        }
        (Source::Starred, None) => {
            let query = forgejo_client::query::UserCurrentListStarredQuery::default();
            return wanted(api.user().current_list_starred(&query)).await;
        }
        (Source::Starred, Some(owner)) => {
            let query = forgejo_client::query::UserListStarredQuery::default();
            return wanted(api.user().list_starred(owner, &query)).await;
        }
        (Source::Watched, None) => {
            let query = forgejo_client::query::UserCurrentListSubscriptionsQuery::default();
            return wanted(api.user().current_list_subscriptions(&query)).await;
        }
        (Source::Watched, Some(owner)) => {
            let query = forgejo_client::query::UserListSubscriptionsQuery::default();
            return wanted(api.user().list_subscriptions(owner, &query)).await;
        }
    };
    // `/users/{name}/repos` answers for organizations too on most instances, because an
    // organization *is* a user row. Where it does not, the fallback is the org endpoint —
    // tried only after a 404, so the ordinary case still costs one request.
    let query = forgejo_client::query::UserListReposQuery::default();
    match wanted(api.user().list_repos(owner, &query)).await {
        Err(e)
            if matches!(
                e.not_found(),
                Some(NotFound::Object | NotFound::Unprobed | NotFound::Repository)
            ) =>
        {
            let query = forgejo_client::query::OrgListReposQuery::default();
            wanted(api.org().list_repos(owner, &query)).await
        }
        done => done,
    }
}

/// The filter predicate, pure so the flag combinations can be tested without a server.
pub(crate) fn keep(repo: &Repository, args: &Args) -> bool {
    if !args.kind.matches(repo) || !args.visibility.matches(repo) {
        return false;
    }
    if args.archived && !repo.archived {
        return false;
    }
    if args.no_archived && repo.archived {
        return false;
    }
    if let Some(topic) = &args.topic
        && !repo.topics.iter().any(|t| crate::cmd::support::resolve::same_name_ci(t, topic))
    {
        return false;
    }
    if let Some(language) = &args.language
        && !repo.language.eq_ignore_ascii_case(language)
    {
        return false;
    }
    true
}

/// Table on a terminal, TSV when piped — the split is `Table`'s, not ours.
pub(crate) fn table(repos: &[Repository], term: &Term) -> String {
    let mut t = Table::new(term);
    t.headers(["NAME", "DESCRIPTION", "VISIBILITY", "UPDATED"]);
    for repo in repos {
        t.row([
            repo.full_name.clone(),
            repo.description.clone(),
            support::render::state_cell(term, visibility(repo)),
            support::render::ago(repo.updated_at.as_ref(), Blank::Empty),
        ]);
    }
    t.render_to_string()
}

/// The VISIBILITY cell, shared with `search repos` so both rank the facts the same way.
pub(crate) fn visibility(repo: &Repository) -> &'static str {
    if repo.archived {
        // Archived is the more important fact: it is why a push will be refused, and it outranks
        // "public" in every list a human scans.
        return "archived";
    }
    match Visibility::of(repo) {
        Visibility::Private => "private",
        Visibility::Public => "public",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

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

    fn repo(name: &str, fork: bool, private: bool, archived: bool) -> Repository {
        Repository {
            full_name: format!("me/{name}"),
            description: "a thing".to_owned(),
            fork,
            private,
            archived,
            topics: vec!["cli".to_owned()],
            ..Repository::default()
        }
    }

    /// `--page` counts the repositories that pass the filters: page 2 of `--fork -L 2` is the
    /// third and fourth fork, wherever they sit in the listing.
    #[tokio::test]
    async fn a_page_is_a_slice_of_the_matching_repositories() {
        use crate::cmd::support::testing;
        // r1..r10; the even ones are forks.
        let body: Vec<String> = (1..=10)
            .map(|n| format!(r#"{{"full_name":"me/r{n}","fork":{}}}"#, n % 2 == 0))
            .collect();
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user/repos",
            testing::one_page(&format!("[{}]", body.join(","))),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let names = async |words: &[&str], page: &str| {
            let args = args(words);
            let g = GlobalOpts { limit: Some(2), page: page.parse().ok(), ..GlobalOpts::default() };
            let window = support::Window::new(&g);
            let repos = fetch(&api, None, &args, window).await.unwrap();
            repos.into_iter().map(|r| r.full_name).collect::<Vec<_>>()
        };
        assert_eq!(names(&["x", "--fork"], "2").await, ["me/r6", "me/r8"]);
        assert_eq!(names(&["x"], "2").await, ["me/r3", "me/r4"]);
        assert!(names(&["x", "--fork"], "4").await.is_empty());
    }

    #[test]
    fn filters_are_independent_and_all_apply() {
        let plain = repo("a", false, false, false);
        let forked = repo("b", true, false, false);
        let hidden = repo("c", false, true, false);
        let old = repo("d", false, false, true);

        assert!(keep(&plain, &args(&["fjo"])));
        assert!(!keep(&plain, &args(&["fjo", "--fork"])));
        assert!(keep(&forked, &args(&["fjo", "--fork"])));
        assert!(!keep(&forked, &args(&["fjo", "--source"])));
        assert!(keep(&hidden, &args(&["fjo", "--private"])));
        assert!(!keep(&hidden, &args(&["fjo", "--public"])));
        assert!(!keep(&old, &args(&["fjo", "--no-archived"])));
        assert!(keep(&old, &args(&["fjo", "--archived"])));
        assert!(keep(&plain, &args(&["fjo", "--topic", "CLI"])), "topics match case-insensitively");
        assert!(!keep(&plain, &args(&["fjo", "--topic", "python"])));
    }

    /// Bug this prevents: an archived repository shown as merely `public`, so the reason a push
    /// will be refused is nowhere in the output.
    #[test]
    fn archived_outranks_visibility_in_the_column() {
        assert_eq!(visibility(&repo("a", false, true, true)), "archived");
        assert_eq!(visibility(&repo("a", false, true, false)), "private");
        assert_eq!(visibility(&repo("a", false, false, false)), "public");
    }

    #[test]
    fn keep_filters_mirror_visibility_and_language() {
        let mirror = Repository { mirror: true, language: "Go".into(), ..Repository::default() };
        let hidden = Repository { private: true, ..Repository::default() };
        let public = Repository { language: "rust".into(), ..Repository::default() };
        let table: &[(&[&str], &Repository, bool)] = &[
            (&["fjo", "--mirror"], &mirror, true),
            (&["fjo", "--mirror"], &public, false),
            (&["fjo", "--source"], &mirror, true),
            (&["fjo", "--source", "--no-mirrors"], &mirror, false),
            (&["fjo", "--visibility", "private"], &hidden, true),
            (&["fjo", "--visibility", "public"], &hidden, false),
            (&["fjo", "--visibility", "public"], &public, true),
            (&["fjo", "--language", "RUST"], &public, true),
            (&["fjo", "--language", "go"], &public, false),
            (&["fjo", "--mirror", "--language", "go"], &mirror, true),
        ];
        for (words, repo, kept) in table {
            assert_eq!(keep(repo, &args(words)), *kept, "{words:?}");
        }
    }

    /// The collection each of `--starred` and `--watched` walks, for you and for another owner.
    #[test]
    fn starred_and_watched_walk_their_own_collections() {
        use crate::cmd::support::testing as t;
        let repos = r#"[{"full_name":"x/starred","language":"Go"}]"#;
        let fake = Arc::new(
            [
                "/api/v1/user/starred",
                "/api/v1/users/ann/starred",
                "/api/v1/user/subscriptions",
                "/api/v1/users/ann/subscriptions",
            ]
            .into_iter()
            .fold(t::transport(), |fake, path| t::on(fake, "GET", path, t::one_page(repos))),
        );
        for (argv, path) in [
            (&["repo", "list", "--starred"][..], "/api/v1/user/starred"),
            (&["repo", "list", "ann", "--starred"], "/api/v1/users/ann/starred"),
            (&["repo", "list", "--watched"], "/api/v1/user/subscriptions"),
            (&["repo", "list", "ann", "--watched"], "/api/v1/users/ann/subscriptions"),
        ] {
            let before = t::calls(&fake, "GET", path).len();
            let (r, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(out.contains("x/starred"), "{argv:?}: {out}");
            assert_eq!(t::calls(&fake, "GET", path).len(), before + 1, "{argv:?}");
        }
    }

    /// Bug this prevents: an empty list and exit 0 for what an organization starred, which Forgejo
    /// answers as if it were a user who starred nothing.
    #[test]
    fn an_empty_list_of_stars_is_not_an_organizations_answer() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let lists = ["acme", "ann", "hidden"]
            .into_iter()
            .flat_map(|who| ["starred", "subscriptions"].map(|what| format!("{who}/{what}")))
            .fold(t::transport(), |fake, path| {
                t::on(fake, "GET", &format!("/api/v1/users/{path}"), t::one_page("[]"))
            });
        let fake = t::on(lists, "GET", "/api/v1/user/starred", t::one_page("[]"));
        let fake = [
            ("ann", 404, "{}"),
            ("acme", 200, r#"{"id":3,"name":"acme"}"#),
            ("hidden", 403, r#"{"message":"forbidden"}"#),
        ]
        .into_iter()
        .fold(fake, |fake, (who, status, body)| {
            t::on(fake, "GET", &format!("/api/v1/orgs/{who}"), Canned::json(status, body))
        });
        let fake = Arc::new(fake);
        let run =
            |argv: &[&str]| t::run_said(&[&["repo", "list"], argv].concat(), &fake, t::checkout);
        for argv in [
            &["acme", "--starred"][..],
            &["acme", "--watched", "--json", "name"],
            &["acme", "--starred", "--language", "Go"],
        ] {
            let said = run(argv);
            let e = said.result.expect_err("an organization");
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("acme is an organization"), "{argv:?}: {e}");
            assert_eq!(said.out, "", "{argv:?}");
        }
        for (argv, asked, warned) in [
            (&["ann", "--starred", "--json", "name"][..], 1, false),
            // Not known: the answer stands, with a word about it.
            (&["hidden", "--watched", "--json", "name"], 1, true),
            // Yours is nobody else's.
            (&["--starred", "--json", "name"], 0, false),
        ] {
            let before = t::requests(&fake).iter().filter(|r| r.contains("/orgs/")).count();
            let said = run(argv);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(said.out.trim(), "[]", "{argv:?}");
            assert_eq!(said.err.contains("could not tell whether hidden"), warned, "{}", said.err);
            let after = t::requests(&fake).iter().filter(|r| r.contains("/orgs/")).count();
            assert_eq!(after - before, asked, "{argv:?}");
        }
    }

    /// Forgejo's stars and watching tabs are on a user's page and take the filters its
    /// repositories tab takes. An organization's page has no tabs and would answer with its own
    /// repositories.
    #[test]
    fn web_opens_the_tab_asked_for_and_refuses_an_organization() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let fake = [
            ("orgs/ann", 404, "{}"),
            ("orgs/acme", 200, r#"{"id":3,"name":"acme"}"#),
            ("orgs/hidden", 403, r#"{"message":"forbidden"}"#),
            ("user", 200, r#"{"login":"me"}"#),
        ]
        .into_iter()
        .fold(t::transport(), |fake, (path, status, body)| {
            t::on(fake, "GET", &format!("/api/v1/{path}"), Canned::json(status, body))
        });
        let fake = Arc::new(fake);
        let run = |argv: &[&str]| {
            let argv = [&["repo", "list", "-w"], argv].concat();
            t::run_captured(&argv, Arc::clone(&fake), t::checkout)
        };
        for (argv, page) in [
            (&["ann", "--starred"][..], "ann?tab=stars"),
            (&["ann", "--watched"], "ann?tab=watching"),
            (&["--watched"], "me?tab=watching"),
            // You are a user: a token that may not read organizations still opens your stars.
            (&["@me", "--starred"], "me?tab=stars"),
            (
                &["ann", "--starred", "--source", "--no-mirrors", "--language", "Go"],
                "ann?tab=stars&fork=false&mirror=false&language=Go",
            ),
            (
                &["acme", "--mirror", "--visibility", "private"],
                "acme?tab=repositories&mirror=true&private=true",
            ),
        ] {
            let (r, out) = run(argv);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(out.trim(), format!("https://forge.test/{page}"), "{argv:?}");
        }
        // An organization's page has no search for topics alone: the word goes to its one search.
        for (who, page, warned) in [
            ("acme", "acme?tab=repositories&q=cli", true),
            ("ann", "ann?tab=repositories&topic=true&q=cli", false),
        ] {
            let argv = ["repo", "list", "-w", who, "--topic", "cli"];
            let said = t::run_said(&argv, &fake, t::checkout);
            said.result.unwrap_or_else(|e| panic!("{who}: {e}"));
            assert_eq!(said.out.trim(), format!("https://forge.test/{page}"));
            let warns = said.err.contains("it opens on cli in names, descriptions and topics");
            assert_eq!(warns, warned, "{who}: {}", said.err);
            assert!(!said.err.contains("cannot be given"), "{}", said.err);
        }
        for (argv, why) in [
            (&["acme", "--starred"][..], "acme is an organization"),
            (&["acme", "--watched"], "acme is an organization"),
            // Cannot tell: refused, not guessed.
            (&["hidden", "--starred"], "could not tell whether hidden"),
        ] {
            let (r, out) = run(argv);
            let e = r.expect_err("no such page");
            let color = forgejo_core::error::render::Color::Never;
            let said = forgejo_core::error::render::render(&e, color);
            assert!(said.contains(why), "{argv:?}: {said}");
            assert_eq!(out, "", "{argv:?}");
        }
    }

    fn row_repo(full_name: &str) -> Repository {
        Repository {
            full_name: full_name.into(),
            description: "Lib\nmore".into(),
            ..Repository::default()
        }
    }

    fn lines(next: &[Next]) -> Vec<String> {
        next.iter()
            .map(|n| {
                let words: Vec<_> =
                    n.argv.iter().map(|w| w.to_string_lossy().into_owned()).collect();
                format!("{}: {}", n.label, words.join(" "))
            })
            .collect()
    }

    #[test]
    fn repository_rows_offer_view_clone_fork_and_browse() {
        let repo = row_repo("acme/core");
        let row = Row { repo: &repo, mine: false };
        assert_eq!(row.label(), "acme/core  Lib");
        assert_eq!(lines(&[row.view()]), ["View: repo view acme/core"]);
        assert_eq!(
            lines(&row.actions()),
            [
                "Clone: repo clone acme/core",
                "Fork: repo fork acme/core",
                "Open in the browser: browse -R acme/core"
            ]
        );
    }

    /// Without a credential nobody is asked who you are; a server that will not say (401)
    /// leaves every row not yours, and the picker still runs.
    #[tokio::test]
    async fn who_you_are_is_unknown_without_a_login_or_on_a_401() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(401, r#"{"message":"token is required"}"#),
        ));
        let api = t::api(Arc::clone(&fake));
        assert_eq!(me_or_none(&api, true).await.unwrap(), None);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1);
        assert_eq!(me_or_none(&api, false).await.unwrap(), None);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1, "no login, no request");
        let broken =
            Arc::new(t::on(t::transport(), "GET", "/api/v1/user", Canned::json(500, "{}")));
        assert!(me_or_none(&t::api(broken), true).await.is_err(), "a server error still fails");
    }

    #[test]
    fn fork_is_not_offered_for_your_own_repository() {
        let mut repo = row_repo("me/core");
        repo.owner = Some(forgejo_model::User { login: "Me".into(), ..Default::default() });
        assert!(owned_by(&repo, "me"));
        let row = Row { repo: &repo, mine: owned_by(&repo, "me") };
        assert!(!lines(&row.actions()).iter().any(|l| l.starts_with("Fork")));
    }

    #[test]
    fn table_snapshots_for_a_terminal_and_a_pipe() {
        let repos = vec![repo("alpha", false, false, false), repo("beta", true, true, false)];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&repos, &Term::tty(80)));
        report.push_str("== piped\n");
        report.push_str(&table(&repos, &Term::piped()));
        insta::assert_snapshot!(report);
    }
}
