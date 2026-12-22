//! `fjo search` — instance-wide search for repositories, issues, pull requests, users and topics.
//!
//! # Everything here works outside a checkout
//!
//! No subcommand resolves a repository, so nothing shells out to `git` and nothing fails in `/tmp`.
//! That is a requirement from `docs/porcelain-conventions.md` (`fjo search` is named in it) and it
//! is asserted by a test that runs the binary with `--repo`-less arguments in an empty directory.
//!
//! `issues` and `prs` honour `-R owner/name` when it is **typed** (`globals.repo`), by searching
//! that one repository through its own issue route. Being inside a checkout never narrows a
//! search: the resolver is never asked, the same rule `notification list` follows. The filters
//! only the instance route has (`--team`, `--review-requested`, `--reviewed`) are refused with
//! `-R` rather than silently dropped.
//!
//! # A filter Forgejo does not know is one it ignores
//!
//! The two issue routes drop a label or milestone name that does not exist, and the instance
//! route has no parameter for an author: its query language does (`author:ada`), and skips a
//! login that does not exist. Each answers with everything the filter was meant to leave out. So
//! what comes back is checked against what was asked ([`Asked::honoured`]), and a name nobody has
//! is an error, not an unfiltered list.
//!
//! # `code` has no API
//!
//! Forgejo has no code-search endpoint at all: the instance's `/explore/code` page and a
//! repository's `/search` page are web UI only. `search code` therefore exists to say so and to
//! offer `-w/--web`, which opens that page with the query filled in. A subcommand that explains a
//! gap and then does the next best thing beats "unrecognized subcommand", which reads as a
//! spelling mistake.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::types::{RepoSlug, same_name_ci};
use forgejo_model::{Issue, Repository, TopicResponse, User};

use crate::args::{EndBound, RepoSort, TimeBound, UserArg, open_enum};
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
    Prs(PrsArgs),
    /// Search users
    Users(QueryArgs),
    /// Search repository topics
    Topics(QueryArgs),
    /// Search code — no API exists; use -w to open the web interface's code search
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
    /// Only private repositories you can see
    #[arg(long)]
    pub private: bool,
    /// Sort by `alpha`, `created`, `updated`, `size`, `id`, or `stars`
    #[arg(long, value_name = "FIELD", value_parser = open_enum::<RepoSort>(), hide_possible_values = true)]
    pub sort: Option<RepoSort>,
    /// `asc` or `desc`
    #[arg(long, value_name = "ORDER", value_enum)]
    pub order: Option<SortOrder>,
}

#[derive(Debug, ClapArgs)]
#[command(after_long_help = ISSUES_HELP)]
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
    #[arg(long, conflicts_with = "author")]
    pub created: bool,
    /// Only issues that mention you
    #[arg(long)]
    pub mentioned: bool,
    /// Only issues in this milestone; repeatable
    #[arg(short = 'm', long = "milestone", value_name = "TITLE")]
    pub milestones: Vec<String>,
    /// Only items opened by this user; `@me` for you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,
    /// Only in repositories this team of --owner can access
    #[arg(long, value_name = "TEAM", requires = "owner")]
    pub team: Option<String>,
    /// Only items updated at or after this time: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only items updated at or before this time: a date (through its end), an RFC 3339 instant,
    /// or a duration ago
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

#[derive(Debug, ClapArgs)]
#[command(after_long_help = ISSUES_HELP)]
pub struct PrsArgs {
    #[command(flatten)]
    pub common: IssuesArgs,
    /// Only pull requests waiting for your review
    #[arg(long)]
    pub review_requested: bool,
    /// Only pull requests you reviewed
    #[arg(long)]
    pub reviewed: bool,
}

const ISSUES_HELP: &str = "\
Instance-wide by default: every repository you can see. -R owner/name, typed, searches that one
repository instead (being inside a checkout never narrows a search). --team, --review-requested
and --reviewed only work instance-wide.

Several -l labels match items carrying any of them instance-wide, and all of them with -R.

The words are Forgejo's own search syntax: a quoted phrase, -word to leave one out, author:name,
assignee:name, is:closed, sort:updated:desc. Instance-wide, -A name is sent as author:name; a
server too old to know that syntax looks for the text instead.

  fjo search issues crash --since 7d
  fjo search issues -A @me -s all -L 100
  fjo search prs --review-requested --owner my-org --team backend
  fjo search issues -R owner/repo --until 2026-01-01 --json number,title";

/// Issue or pull request: the `type` both routes take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Issues,
    Pulls,
}

impl Kind {
    fn as_query(self) -> &'static str {
        match self {
            Self::Issues => "issues",
            Self::Pulls => "pulls",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Issues => "issues",
            Self::Pulls => "pull requests",
        }
    }
}

/// The review filters `search prs` adds; both off for `search issues`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Review {
    requested: bool,
    reviewed: bool,
}

impl From<&PrsArgs> for Review {
    fn from(a: &PrsArgs) -> Self {
        Self { requested: a.review_requested, reviewed: a.reviewed }
    }
}

/// Where to search: the instance, or the one repository a typed `-R` named.
#[derive(Debug, Clone, Copy)]
enum Where<'a> {
    Instance,
    Repo(&'a RepoSlug),
}

impl<'a> Where<'a> {
    /// `-R` only when typed: `globals.repo` rather than the resolver, so a checkout never
    /// narrows a search (see the module docs).
    fn of(globals: &'a GlobalOpts) -> Self {
        globals.repo.as_ref().map_or(Self::Instance, |r| Self::Repo(&r.slug))
    }
}

#[derive(Debug, ClapArgs)]
#[command(after_long_help = CODE_HELP)]
pub struct CodeArgs {
    /// What to look for
    #[arg(value_name = "QUERY", num_args = 0..)]
    pub query: Vec<String>,
    /// Open the code search page in a browser: the instance's, or that of the -R repository
    #[arg(short = 'w', long)]
    pub web: bool,
}

const CODE_HELP: &str = "\
Forgejo searches code only in its web interface. An instance whose code search is turned off shows
its repository list instead of results; a repository's own search page works either way, so name
one with -R.

  fjo search code 'fn main' --web
  fjo search code 'fn main' --web -R owner/repo";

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
    match &args.command {
        Cmd::Issues(a) => check(a, Review::default(), Where::of(globals))?,
        Cmd::Prs(a) => check(&a.common, a.into(), Where::of(globals))?,
        Cmd::Repos(_) | Cmd::Users(_) | Cmd::Topics(_) | Cmd::Code(_) => {}
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::Repos(a) => repos(emit, globals, &api, a).await,
            Cmd::Issues(a) => issues(emit, globals, &api, a, Review::default(), Kind::Issues).await,
            Cmd::Prs(a) => issues(emit, globals, &api, &a.common, a.into(), Kind::Pulls).await,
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
        is_private: args.private.then_some(true),
        sort: args.sort.as_ref().map(|s| s.as_str().to_owned()),
        order: args.order.map(|o| o.as_query().to_owned()),
        ..Default::default()
    };
    // `/repos/search` takes an owner *id*, not a name — so a name has to be resolved first. This
    // is the kind of thing a porcelain command exists to hide.
    if let Some(owner) = UserArg::resolve_opt(args.owner.as_ref(), api).await? {
        q.uid = Some(api.user().get(&owner).await?.id.get());
    }
    let (repos, _): (Vec<Repository>, _) = window
        .pages(api.client(), async |page, limit| {
            let q = query::RepoSearchQuery { page: Some(page), limit, ..q.clone() };
            Ok((api.repo().search(&q).await?.data, None))
        })
        .await?;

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

/// Refusals that need no runtime: instance-only filters with `-R`, and a `--since` after `--until`.
fn check(args: &IssuesArgs, review: Review, place: Where<'_>) -> Result<()> {
    crate::args::check_window(args.since.as_ref(), args.until.as_ref())?;
    let by = [("--author", args.author.is_some()), ("--created", args.created)];
    if let Some((flag, _)) = by.iter().find(|(_, given)| *given)
        && names_an_author(&args.query)
    {
        return Err(usage(format!("the query names an author already; drop author: or {flag}")));
    }
    let Where::Repo(slug) = place else { return Ok(()) };
    let instance_only = [
        ("--team", args.team.is_some()),
        ("--review-requested", review.requested),
        ("--reviewed", review.reviewed),
    ];
    if let Some((flag, _)) = instance_only.iter().find(|(_, given)| *given) {
        return Err(usage(format!("{flag} only works instance-wide; drop -R {slug}")));
    }
    // `--owner @me` is checked once the login is known, in `issues`.
    match &args.owner {
        Some(UserArg::Login(owner)) => same_owner(owner, slug),
        Some(UserArg::Me) | None => Ok(()),
    }
}

/// Whether the query itself filters by author (`author:ada`), as Forgejo would read it.
fn names_an_author(words: &[String]) -> bool {
    words
        .iter()
        .flat_map(|w| w.split([' ', '\t']))
        .any(|w| w.trim_start_matches('+').strip_prefix("author:").is_some_and(|a| !a.is_empty()))
}

/// Refuse an `--owner` that is not the owner of the typed `-R`: nothing could match.
fn same_owner(owner: &str, slug: &RepoSlug) -> Result<()> {
    match same_name_ci(owner, &slug.owner) {
        true => Ok(()),
        false => Err(usage(format!(
            "--owner {owner} and -R {slug} name different owners; drop one of them"
        ))),
    }
}

/// Who `-A/--author` names: the user of the token, which both routes can filter by without its
/// login, or a login.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Author {
    Me,
    Login(String),
}

impl Author {
    fn of(args: &IssuesArgs) -> Option<Self> {
        match &args.author {
            Some(UserArg::Me) => Some(Self::Me),
            Some(UserArg::Login(login)) => Some(Self::Login(login.clone())),
            None => args.created.then_some(Self::Me),
        }
    }
}

/// The names a `-l` or `-m` list holds, as Forgejo reads it: the routes take one comma-separated
/// value, so `-l a,b` is two names, as `-l a -l b` is.
fn names(list: &[String]) -> Vec<String> {
    list.iter().flat_map(|names| names.split(',')).map(str::to_owned).collect()
}

/// The names the filters of a search gave, to hold its answer against.
#[derive(Debug, Default)]
struct Asked {
    author: Option<String>,
    labels: Vec<String>,
    milestones: Vec<String>,
}

impl Asked {
    fn of(args: &IssuesArgs) -> Self {
        Self {
            author: args.author.as_ref().and_then(UserArg::login).map(str::to_owned),
            labels: names(&args.labels),
            milestones: names(&args.milestones),
        }
    }

    /// Refuse an answer that a filter was left out of, because Forgejo knew no such name (see the
    /// module docs).
    ///
    /// Only when no item at all matches: nothing can carry a label that does not exist, while the
    /// server's search index may lag one issue whose label was just taken off.
    async fn honoured(&self, api: &Api, place: Where<'_>, found: &[Issue]) -> Result<()> {
        let none =
            |matches: &dyn Fn(&Issue) -> bool| !found.is_empty() && !found.iter().any(matches);
        if let Some(login) = &self.author
            && none(&|i| i.user.as_ref().is_some_and(|u| same_name_ci(&u.login, login)))
        {
            return Err(no_user(login));
        }
        let carries =
            |i: &Issue, name: &String| i.labels.iter().any(|l| same_name_ci(&l.name, name));
        let labelled = |i: &Issue| match place {
            Where::Instance => self.labels.iter().any(|name| carries(i, name)),
            Where::Repo(_) => self.labels.iter().all(|name| carries(i, name)),
        };
        if !self.labels.is_empty() && none(&labelled) {
            match place {
                // Names the one that is not there, and what is.
                Where::Repo(slug) => {
                    support::resolve::label_ids(api, slug, &self.labels).await?;
                }
                Where::Instance => return Err(unknown("label", &self.labels)),
            }
        }
        let in_one = |i: &Issue| {
            i.milestone.as_ref().is_some_and(|m| {
                self.milestones.iter().any(|name| {
                    // The repository route takes an id too.
                    same_name_ci(&m.title, name)
                        || matches!(place, Where::Repo(_)) && m.id.to_string() == *name
                })
            })
        };
        if !self.milestones.is_empty() && none(&in_one) {
            return Err(unknown("milestone", &self.milestones));
        }
        Ok(())
    }
}

/// No label or milestone has any of `names`, so the server searched without that filter.
fn unknown(noun: &str, names: &[String]) -> Error {
    let quoted: Vec<String> =
        names.iter().map(|n| format!("{:?}", forgejo_core::http::redact::name(n))).collect();
    usage(format!(
        "there is no {noun} called {}; the server ignores a name it does not know, so these \
         results would not be filtered by it",
        quoted.join(" or ")
    ))
}

fn no_user(login: &str) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::User,
        id: forgejo_core::http::redact::name(login).into_owned(),
        slug: None,
        org: None,
        server_message: None,
    })
}

/// The instance route's query (`GET /repos/issues/search`).
///
/// It has a switch for the user of the token (`created`) and none for anyone else, whom only the
/// query language names. `author:` goes first, because Forgejo drops the logins it does not know
/// and reads the rest as if they had been given in their place.
fn instance_query(
    args: &IssuesArgs,
    review: Review,
    kind: Kind,
    owner: Option<String>,
    author: Option<&Author>,
) -> query::IssueSearchIssuesQuery {
    let words = terms(&args.query);
    let q = match author {
        Some(Author::Login(login)) => Some(
            [Some(format!("author:{login}")), words]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" "),
        ),
        Some(Author::Me) | None => words,
    };
    query::IssueSearchIssuesQuery {
        q,
        state: Some(args.state.as_query().to_owned()),
        // The API takes one comma-separated list, not a repeated parameter.
        labels: (!args.labels.is_empty()).then(|| args.labels.join(",")),
        milestones: (!args.milestones.is_empty()).then(|| args.milestones.join(",")),
        owner,
        team: args.team.clone(),
        assigned: args.assigned.then_some(true),
        created: (author == Some(&Author::Me)).then_some(true),
        mentioned: args.mentioned.then_some(true),
        review_requested: review.requested.then_some(true),
        reviewed: review.reviewed.then_some(true),
        since: args.since.map(|TimeBound(t)| t),
        before: args.until.map(|EndBound(t)| t),
        // `prs` and `issues` are one endpoint with a `type` filter, which is why they share these
        // arguments rather than being two half-identical commands.
        r#type: Some(kind.as_query().to_owned()),
        ..Default::default()
    }
}

/// The repository route's query (`GET /repos/{owner}/{repo}/issues`). It has no `assigned`,
/// `created` or `mentioned` switches, so they become `*_by` the authenticated user, `me`.
fn repo_query(
    args: &IssuesArgs,
    kind: Kind,
    me: Option<&str>,
    author: Option<&Author>,
) -> query::IssueListIssuesQuery {
    let me = me.map(str::to_owned);
    let mine = |on: bool| me.clone().filter(|_| on);
    query::IssueListIssuesQuery {
        q: terms(&args.query),
        state: Some(args.state.as_query().to_owned()),
        labels: (!args.labels.is_empty()).then(|| args.labels.join(",")),
        milestones: (!args.milestones.is_empty()).then(|| args.milestones.join(",")),
        assigned_by: mine(args.assigned),
        created_by: match author {
            Some(Author::Login(login)) => Some(login.clone()),
            Some(Author::Me) => me.clone(),
            None => None,
        },
        mentioned_by: mine(args.mentioned),
        since: args.since.map(|TimeBound(t)| t),
        before: args.until.map(|EndBound(t)| t),
        r#type: Some(kind.as_query().to_owned()),
        ..Default::default()
    }
}

async fn issues(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &IssuesArgs,
    review: Review,
    kind: Kind,
) -> Result<()> {
    let window = support::Window::new(globals);
    let place = Where::of(globals);
    let author = Author::of(args);
    // `@me` is asked for once, however many flags mean it. The instance route has a switch for
    // each of them but `--owner`; the repository route spells them as `*_by` the login.
    let flags_mean_me = matches!(place, Where::Repo(_))
        && (args.assigned || args.mentioned || author == Some(Author::Me));
    let me = match flags_mean_me || args.owner == Some(UserArg::Me) {
        true => Some(crate::args::user::me(api).await?),
        false => None,
    };
    let owner = match &args.owner {
        Some(UserArg::Me) => me.clone(),
        Some(UserArg::Login(login)) => Some(login.clone()),
        None => None,
    };
    if let (Where::Repo(slug), Some(owner)) = (place, &owner) {
        same_owner(owner, slug)?;
    }
    let found: Vec<Issue> = match place {
        Where::Instance => {
            // No login has one of these, and the query would read the name as something else.
            if let Some(Author::Login(login)) = &author
                && login.contains([' ', '\t', '"', '\\'])
            {
                return Err(no_user(login));
            }
            if names(&args.labels).len() > 1 {
                support::note(
                    emit.console(),
                    "instance-wide search matches any of these labels; pass -R to require all",
                );
            }
            let q = instance_query(args, review, kind, owner, author.as_ref());
            window.drain(api.issue().search_issues(&q)).await?
        }
        Where::Repo(slug) => {
            let q = repo_query(args, kind, me.as_deref(), author.as_ref());
            match window.drain(api.issue().list_issues(&slug.owner, &slug.name, &q)).await {
                Ok(listed) => listed,
                Err(e) => return Err(blame_the_author(api, e, author.as_ref()).await),
            }
        }
    };
    Asked::of(args).honoured(api, place, &found).await?;

    let shown = Shown::truncated(kind.noun()).window(window);
    let drawn = *emit.term();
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

/// The repository route answers 404 for a `created_by` nobody has, as it does for a repository
/// without issues. Asking for the user tells them apart, once it has.
async fn blame_the_author(api: &Api, e: Error, author: Option<&Author>) -> Error {
    match author {
        Some(Author::Login(login))
            if e.answered_not_found()
                && api.user().get(login).await.is_err_and(|e| e.answered_not_found()) =>
        {
            no_user(login)
        }
        _ => e,
    }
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

/// Code search: explain the gap, and open the web UI if asked: the instance's page, or the
/// repository's for a typed `-R`.
fn code(rt: &Runtime, globals: &GlobalOpts, args: &CodeArgs) -> Result<()> {
    if args.web {
        let query = terms(&args.query).unwrap_or_default();
        let root = support::WebUrl::root(rt);
        let page = match Where::of(globals) {
            Where::Instance => root.path("explore/code"),
            Where::Repo(slug) => root.repo(slug)?.path("search"),
        };
        return support::Interact::of(rt).open(&page.query(&[("q", &query)]));
    }
    Err(no_code_api(&support::Reach::of(globals), &args.query))
}

/// Why `search code` cannot search, with the two commands that can, for the same `words`: each
/// word one quoted operand, behind `--` when one starts with `-`. The page keeps a typed `-R`,
/// which `search repos` has no use for.
fn no_code_api(reach: &support::Reach<'_>, words: &[String]) -> Error {
    let on = |cmd: Command| words.iter().fold(cmd, |cmd, word| cmd.operand(word));
    let web = on(reach.typed("search code")).flag("--web");
    let repos = on(reach.command("search repos"));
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
    use crate::cmd::support::testing as t;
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

    /// A server for the issue routes: the search and the repository list answer one page each,
    /// and `/user` says who `@me` is.
    fn issue_server() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let page = |c: &forgejo_core::http::transport::RecordedCall| {
            t::paged(
                c,
                r#"[{"id":1,"number":4,"title":"Too heavy","state":"open","user":{"id":2,"login":"Bob"},"labels":[{"id":1,"name":"a"},{"id":2,"name":"b"}],"milestone":{"id":7,"title":"v1"},"repository":{"id":9,"full_name":"o/r"}},{"id":2,"number":5,"title":"Too light","state":"open","user":{"id":2,"login":"Bob"},"labels":[{"id":1,"name":"a"},{"id":2,"name":"b"}],"repository":{"id":9,"full_name":"o/r"}}]"#,
            )
        };
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", page);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", page);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            t::paged(c, r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#)
        });
        let missing = Canned::json(404, r#"{"message":"no such organization"}"#);
        let fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", missing);
        Arc::new(t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":1,"login":"ada"}"#)))
    }

    fn search(argv: &[&str]) -> (Result<()>, Arc<FakeTransport>) {
        let fake = issue_server();
        let (result, _) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
        (result, fake)
    }

    /// The one request to `path`, as its decoded query parameters.
    fn sent(fake: &FakeTransport, path: &str) -> Vec<(String, String)> {
        let calls = t::calls(fake, "GET", path);
        let call = calls
            .first()
            .unwrap_or_else(|| panic!("no request to {path}: {:?}", t::requests(fake)));
        call.query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), decode(v)))
            .collect()
    }

    /// `%XX` escapes undone, which is all a query value here carries.
    fn decode(v: &str) -> String {
        let mut out = Vec::new();
        let mut bytes = v.bytes();
        while let Some(b) = bytes.next() {
            match b {
                b'%' => {
                    let hex: String = bytes.by_ref().take(2).map(char::from).collect();
                    out.push(u8::from_str_radix(&hex, 16).expect("a percent escape"));
                }
                b'+' => out.push(b' '),
                other => out.push(other),
            }
        }
        String::from_utf8(out).expect("UTF-8")
    }

    fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
        q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Forgejo's instance route has no `created_by`: it would ignore one, and answer with
    /// everybody's issues. The token's own user has a switch, needing no lookup; anyone else goes
    /// in the query, first.
    #[test]
    fn an_author_reaches_the_instance_route_in_a_way_it_reads() {
        for mine in [&["-A", "@me"][..], &["--created"]] {
            let (result, fake) = search(&[&["search", "issues"], mine].concat());
            result.unwrap();
            assert!(t::calls(&fake, "GET", "/api/v1/user").is_empty());
            let q = sent(&fake, "/api/v1/repos/issues/search");
            assert_eq!(param(&q, "created"), Some("true"), "{q:?}");
            assert_eq!(param(&q, "q"), None, "{q:?}");
        }
        let (result, fake) =
            search(&["search", "issues", "heavy", "mentions:x", "--author", "bob"]);
        result.unwrap();
        let q = sent(&fake, "/api/v1/repos/issues/search");
        assert_eq!(param(&q, "q"), Some("author:bob heavy mentions:x"), "{q:?}");
        assert_eq!((param(&q, "created"), param(&q, "created_by")), (None, None), "{q:?}");
    }

    /// Bug this prevents: Forgejo skipping an `author:` nobody has, or a label or milestone name
    /// that does not exist, and everybody's issues printed as the ones asked for.
    #[test]
    fn a_filter_the_server_ignored_is_an_error() {
        let refused = |argv: &[&str], code: i32, says: &str| {
            let fake = issue_server();
            let (result, out) = t::run_captured(argv, fake, t::checkout);
            let e = result.expect_err(&argv.join(" "));
            assert_eq!(e.exit_code(), code, "{argv:?}: {e}");
            assert!(e.to_string().contains(says), "{argv:?}: {e}");
            assert_eq!(out, "", "{argv:?}");
        };
        refused(&["search", "issues", "-A", "ghost"], 5, "ghost");
        // Nobody can be called this, and sent as it is the query would mean something else.
        for name in ["bob heavy", "bo\"b", "bo\\b"] {
            let (result, fake) = search(&["search", "issues", "-A", name]);
            assert_eq!(result.expect_err(name).exit_code(), 5, "{name}");
            assert!(fake.calls().is_empty(), "{:?}", t::requests(&fake));
        }
        refused(&["search", "issues", "-l", "typo"], 2, "typo");
        refused(&["search", "issues", "-l", "typo", "-l", "tpyo"], 2, "tpyo");
        refused(&["search", "issues", "-m", "v9"], 2, "v9");
        // An id is a milestone's name only in one repository.
        refused(&["search", "issues", "-m", "7"], 2, "\"7\"");
        // One repository's labels can be named; one that is there does not excuse one that is not.
        let one = ["search", "issues", "-R", "o/r"];
        refused(&[&one[..], &["-l", "a", "-l", "typo"]].concat(), 2, "it has: a, b");
        refused(&[&one[..], &["-m", "v9"]].concat(), 2, "v9");
        // What the server did filter by is not refused, in any case, and nor is one known label
        // among several instance-wide, where any of them will do.
        for ok in [
            &["search", "issues", "-A", "BOB"][..],
            &["search", "issues", "-l", "A,typo"],
            &["search", "issues", "-m", "V1"],
            &["search", "issues", "-R", "o/r", "-l", "a,b", "-m", "7"],
        ] {
            search(ok).0.unwrap_or_else(|e| panic!("{ok:?}: {e}"));
        }
    }

    /// The query language has an `author:` of its own; with a flag too, Forgejo would take one
    /// of them without a word.
    #[test]
    fn an_author_named_twice_is_refused() {
        for argv in [
            &["search", "issues", "-A", "bob", "author:ada"][..],
            &["search", "issues", "--created", "x +author:ada"],
            &["search", "prs", "-R", "o/r", "-A", "@me", "author:ada"],
        ] {
            let (result, fake) = search(argv);
            assert_eq!(result.expect_err(&argv.join(" ")).exit_code(), 2);
            assert!(fake.calls().is_empty(), "{:?}", t::requests(&fake));
        }
        search(&["search", "issues", "author:bob"]).0.unwrap();
        search(&["search", "issues", "-A", "bob", "author:"]).0.unwrap();
    }

    /// The repository route answers 404 for an author nobody has. Bug this prevents: that read as
    /// the repository's issues being gone.
    #[test]
    fn an_unknown_author_in_a_repository_is_named() {
        let answer = |user: Canned| {
            let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            );
            let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues", gone());
            let fake = Arc::new(t::on(fake, "GET", "/api/v1/users/ghost", user));
            let argv = ["search", "issues", "-R", "o/r", "-A", "ghost"];
            let e = t::run_captured(&argv, fake, t::checkout).0.expect_err("a 404");
            assert_eq!(e.exit_code(), 5, "{e}");
            e.to_string()
        };
        let text = answer(Canned::json(404, r#"{"message":"no such user"}"#));
        assert!(text.contains("there is no user ghost"), "{text}");
        // Issues turned off is not the author's doing, nor is a user nobody could look up.
        for user in [Canned::json(200, r#"{"id":2,"login":"ghost"}"#), Canned::json(403, "{}")] {
            let text = answer(user);
            assert!(!text.contains("user ghost"), "{text}");
        }
    }

    fn parses(words: &[&str]) -> std::result::Result<(), String> {
        let argv: Vec<std::ffi::OsString> =
            std::iter::once("fjo").chain(words.iter().copied()).map(Into::into).collect();
        crate::cli::Parsed::from_argv(&argv).map(|_| ()).map_err(|e| format!("{e:?}"))
    }

    #[test]
    fn team_needs_owner() {
        assert!(parses(&["search", "issues", "--team", "core"]).is_err());
        assert!(parses(&["search", "issues", "--team", "core", "--owner", "acme"]).is_ok());
    }

    /// `--reviewed` means nothing for an issue, so `search issues` does not take it.
    #[test]
    fn review_flags_exist_only_on_prs() {
        assert!(parses(&["search", "issues", "--reviewed"]).is_err());
        assert!(parses(&["search", "issues", "--review-requested"]).is_err());
        assert!(parses(&["search", "prs", "--reviewed", "--review-requested"]).is_ok());
        // `--created` (you) and `--author` (anyone) are the same filter; both is a contradiction.
        assert!(parses(&["search", "issues", "--created", "-A", "bob"]).is_err());
    }

    #[test]
    fn since_until_reach_both_routes() {
        let window = ["--since", "2026-01-01T00:00:00Z", "--until", "2026-02-01T00:00:00Z"];
        for (route, path) in
            [(None, "/api/v1/repos/issues/search"), (Some("o/r"), "/api/v1/repos/o/r/issues")]
        {
            let mut argv = vec!["search", "issues"];
            argv.extend(window);
            if let Some(slug) = route {
                argv.extend(["-R", slug]);
            }
            let (result, fake) = search(&argv);
            result.unwrap();
            let q = sent(&fake, path);
            assert_eq!(param(&q, "since"), Some("2026-01-01T00:00:00Z"), "{path}: {q:?}");
            assert_eq!(param(&q, "before"), Some("2026-02-01T00:00:00Z"), "{path}: {q:?}");
        }
    }

    #[test]
    fn since_after_until_is_refused() {
        let (result, fake) =
            search(&["search", "issues", "--since", "2026-02-01", "--until", "2026-01-01"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--since"), "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    #[test]
    fn review_flags_reach_the_query() {
        let (result, fake) = search(&["search", "prs", "--review-requested", "--reviewed"]);
        result.unwrap();
        let q = sent(&fake, "/api/v1/repos/issues/search");
        assert_eq!(param(&q, "review_requested"), Some("true"), "{q:?}");
        assert_eq!(param(&q, "reviewed"), Some("true"), "{q:?}");
        assert_eq!(param(&q, "type"), Some("pulls"), "{q:?}");
    }

    #[test]
    fn a_typed_repo_switches_to_the_repository_route() {
        let (result, fake) = search(&["search", "prs", "heavy", "-R", "o/r", "-l", "a", "-l", "b"]);
        result.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/repos/issues/search").is_empty());
        let q = sent(&fake, "/api/v1/repos/o/r/issues");
        assert_eq!(param(&q, "type"), Some("pulls"), "{q:?}");
        assert_eq!(param(&q, "q"), Some("heavy"), "{q:?}");
        assert_eq!(param(&q, "labels"), Some("a,b"), "{q:?}");
    }

    /// Bug this prevents: `--team` (or a review filter) silently dropped because the repository
    /// route has no such parameter, so the results look filtered and are not.
    #[test]
    fn instance_only_filters_are_refused_with_repo() {
        let refused: [&[&str]; 4] = [
            &["search", "issues", "-R", "o/r", "--owner", "o", "--team", "core"],
            &["search", "prs", "-R", "o/r", "--review-requested"],
            &["search", "prs", "-R", "o/r", "--reviewed"],
            &["search", "issues", "-R", "o/r", "--owner", "someone-else"],
        ];
        for argv in refused {
            let (result, fake) = search(argv);
            let e = result.expect_err(&argv.join(" "));
            assert_eq!(e.exit_code(), 2, "{}: {e}", argv.join(" "));
            assert!(fake.calls().is_empty(), "{}: {:?}", argv.join(" "), t::requests(&fake));
        }
        // The same owner, in any case, is not a contradiction.
        search(&["search", "issues", "-R", "o/r", "--owner", "O"]).0.unwrap();
        // `--owner @me` is checked once the login is known: the fake's `@me` is `ada`.
        let (result, fake) = search(&["search", "issues", "-R", "o/r", "--owner", "@me"]);
        assert_eq!(result.expect_err("@me is not o").exit_code(), 2);
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/issues").is_empty());
        let (_, fake) = search(&["search", "issues", "-R", "ada/r", "--owner", "@me"]);
        assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/ada/r/issues").len(), 1, "not refused");
    }

    /// `--owner @me` on the instance route is sent as the login, not as `@me`.
    #[test]
    fn owner_me_is_sent_as_the_login() {
        let (result, fake) = search(&["search", "issues", "--owner", "@me"]);
        result.unwrap();
        assert_eq!(param(&sent(&fake, "/api/v1/repos/issues/search"), "owner"), Some("ada"));
    }

    #[test]
    fn assigned_with_repo_becomes_assigned_by_me() {
        let (result, fake) =
            search(&["search", "issues", "-R", "o/r", "--assigned", "--mentioned", "-A", "@me"]);
        result.unwrap();
        assert_eq!(t::calls(&fake, "GET", "/api/v1/user").len(), 1, "one lookup for every @me");
        let q = sent(&fake, "/api/v1/repos/o/r/issues");
        for key in ["assigned_by", "created_by", "mentioned_by"] {
            assert_eq!(param(&q, key), Some("ada"), "{key}: {q:?}");
        }
        // `--created` is `created_by` you, as `-A @me` is.
        let (result, fake) = search(&["search", "issues", "-R", "o/r", "--created"]);
        result.unwrap();
        assert_eq!(param(&sent(&fake, "/api/v1/repos/o/r/issues"), "created_by"), Some("ada"));
    }

    /// The module's promise: standing in a checkout does not narrow a search.
    #[test]
    fn a_checkout_does_not_narrow_search() {
        let (result, fake) = search(&["search", "issues", "heavy"]);
        result.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/issues").is_empty());
        assert!(!t::calls(&fake, "GET", "/api/v1/repos/issues/search").is_empty());
    }

    #[test]
    fn page_two_skips_the_first_window() {
        let fake = issue_server();
        let (result, out) = t::run_captured(
            &["search", "issues", "-L", "1", "--page", "2", "--json", "number"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        let got: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(got, serde_json::json!([{ "number": 5 }]));
        let (result, out) =
            t::run_captured(&["search", "prs", "-L", "1", "--json", "number"], fake, t::checkout);
        result.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            serde_json::json!([{ "number": 4 }])
        );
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

    /// Bug this prevents: `-R` dropped by `search code --web`, which opened a search of the whole
    /// instance; one repository's page also works where the instance's code search is off.
    #[test]
    fn code_search_opens_the_page_of_what_was_named() {
        let page = |argv: &[&str]| {
            let (result, out) = t::run_captured(argv, issue_server(), t::checkout);
            result.unwrap();
            out.trim().to_owned()
        };
        let whole = page(&["search", "code", "fn main", "--web"]);
        assert!(whole.ends_with("/explore/code?q=fn%20main"), "{whole}");
        let one = page(&["search", "code", "fn main", "--web", "-R", "o/r"]);
        assert!(one.ends_with("/o/r/search?q=fn%20main"), "{one}");
        // The refusal without `--web` advises the same page.
        let argv = ["search", "code", "x", "-R", "o/r"];
        let e = t::run_captured(&argv, issue_server(), t::checkout).0.unwrap_err().to_string();
        assert!(e.lines().any(|l| l.contains("search code") && l.contains("-R o/r")), "{e}");
        assert!(e.lines().any(|l| l.contains("search repos x") && !l.contains("-R")), "{e}");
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
}
