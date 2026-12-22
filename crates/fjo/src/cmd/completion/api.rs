//! Values from the selected instance: one page of at most [`LIMIT`] items, one attempt, inside
//! [`DEADLINE`], from the host a command on this line would use, and only when that host is
//! saved (or the environment names it, as in CI), a credential for it exists, and
//! `api_completion` is not `disabled` for it. Anything else — no repository here, a refusal, an
//! error, a slow server — is no candidates, silently: completion's stderr lands on the prompt.
//!
//! Where a route filters on the server, the value typed so far goes with the request: `q` for
//! repositories (`/repos/search`, kept to one owner's by its id for `owner/na`) and users
//! (`/users/search`), `name` for milestones. Everywhere else (branches, issue and pull request
//! numbers, labels, tags, releases, runs, secrets, variables) the first [`LIMIT`] the server
//! lists are filtered here, so one past them is not offered. Issue numbers are not searched for:
//! the issue `q` matches titles and bodies, not numbers.
//!
//! Two things Forgejo has no list route for. Workflows are read as `fjo workflow list` reads them,
//! from the first workflow directory the repository has. Boards are read from their web page, with
//! the web session as it is saved: one that has lapsed is not renewed, and offers nothing.
//!
//! Nothing is cached and nothing is written. The requests go through [`Runtime::inspect_if`] on
//! a worker thread, which decides from the configuration whether to ask at all before it reads a
//! credential, sends every request at once, and hands each answer back as it arrives; whatever
//! has not arrived at the deadline is left behind, and the process exits right after printing.
//!
//! In a checkout that is on one of several saved hosts for all fjo can tell, no host is asked: a
//! command there stops rather than guess which one its credential goes to.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use forgejo_client::Api;
use forgejo_core::config::{ApiCompletion, HostKey, Origin, SignerKey};
use forgejo_core::context::RepoContext;
use forgejo_core::http::{Client, Request, RetryPolicy, encode};
use forgejo_core::types::RepoSlug;
use futures::StreamExt;
use serde_json::Value;

use super::context::Context;
use super::sources::{Item, Listing, Source, Under};
use crate::cmd::project::ops;
use crate::cmd::project::parse::{ProjectRef, parse_index};
use crate::cmd::workflow;
use crate::global::GlobalOpts;
use crate::runtime::{CredentialState, Inspect, Runtime, Staged};

/// The most candidates one source offers, and the page size it asks for.
pub const LIMIT: usize = 50;

/// The longest a TAB waits, for git, the credential lookup and the instance together. A debug
/// build is slower, and its tests share a busy machine: it waits longer, to answer what is asked.
pub const DEADLINE: Duration =
    Duration::from_millis(if cfg!(debug_assertions) { 3000 } else { 1500 });

/// What the line asks for beyond the repository: the scope of an organization- or user-level
/// source (`--org ORG`, or a group's own `ORG` positional as in `team view ORG <TAB>`, or
/// `--user`), and the state of the issues, pull requests or milestones its command acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub org: Option<String>,
    pub user: bool,
    /// `--global`, of the instance's own webhooks.
    pub global: bool,
    pub state: State,
    /// The organization a bare team name is in, when the line names one: `--org` (or `ORG`),
    /// `--owner`, or the owner of the `OWNER/NAME` a repository is being created as.
    pub team_org: Option<String>,
    /// `--owner`: whose boards a `fjo project` command acts on.
    pub owner: Option<String>,
    /// The command, as typed after `fjo` (`"issue edit"`).
    pub leaf: String,
    /// Whether the argument names someone who can be assigned (`--assignee`, `--reviewer`),
    /// whom the repository's assignee list holds; any other user is searched for by name.
    pub assignable: bool,
}

impl Scope {
    fn of(ctx: &Context, id: &str) -> Self {
        let org = ctx.value("org").map(str::to_owned);
        let created = ctx.value("name").and_then(|n| n.split_once('/')).map(|(o, _)| o.to_owned());
        let team_org = org.clone().or_else(|| ctx.value("owner").map(str::to_owned)).or(created);
        Self {
            org,
            user: ctx.value("user").is_some(),
            global: ctx.value("global").is_some(),
            state: State::for_leaf(&ctx.leaf),
            team_org,
            owner: ctx.value("owner").map(str::to_owned),
            leaf: ctx.leaf.clone(),
            assignable: matches!(super::sources::normalise(id).as_str(), "assignee" | "reviewer"),
        }
    }
}

/// Which issues, pull requests or milestones a command can act on, as the list routes' `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Only open ones: closing, merging, marking ready, reviewing, checking out.
    Open,
    /// Only closed ones: reopening.
    Closed,
    /// Either: viewing, editing, commenting, and everything else.
    All,
}

impl State {
    /// The state the command at `leaf` (`"issue reopen"`) acts on.
    pub fn for_leaf(leaf: &str) -> Self {
        match leaf.rsplit(' ').next().unwrap_or_default() {
            "reopen" => Self::Closed,
            "close" | "merge" | "ready" | "review" | "checkout" => Self::Open,
            _ => Self::All,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

/// `source`'s values from the instance, for the value typed so far, `current`: whatever has
/// arrived by [`Context::until`]. Each request's answer is sent back as it comes, so one slow request
/// loses only its own candidates.
pub fn fetch(ctx: &Context, source: Source, id: &str, current: &str) -> Vec<Item> {
    let globals = ctx.globals.clone();
    let typed = current.to_owned();
    let scope = Scope::of(ctx, id);
    let (tx, rx) = mpsc::channel::<Vec<Item>>();
    #[cfg(test)]
    let seam = crate::runtime::testing::Snapshot::take();
    let git_until = ctx.git_until();
    let worker = std::thread::Builder::new().name("fjo-complete".into()).spawn(move || {
        #[cfg(test)]
        seam.restore();
        // The session is the worker's own (it is per thread): `--cwd`, then only looking.
        crate::session::begin(&globals);
        crate::session::give_git_until(git_until);
        ask(&globals, source, &typed, &scope, &tx);
    });
    if worker.is_err() {
        return Vec::new();
    }
    let mut items = Vec::new();
    while let Some(left) = ctx.until.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(more) => items.extend(more),
            // Every request answered, or the deadline passed.
            Err(_) => break,
        }
    }
    items
}

/// The worker's whole job: decide from the configuration alone whether the instance may be
/// asked, and only then read the credential (the keyring, perhaps) and send the requests, all at
/// once, each one's candidates sent to `tx` as it answers.
fn ask(
    globals: &GlobalOpts,
    source: Source,
    current: &str,
    scope: &Scope,
    tx: &mpsc::Sender<Vec<Item>>,
) {
    let how = Inspect { request_timeout: DEADLINE, retry: RetryPolicy::none() };
    // Whether there is anything to ask — a repository for a repository's issues, an organization
    // for its teams — is settled in the gate too, so a line that names neither (`issue view` out
    // of a checkout) reads no credential.
    let mut planned: Option<Plan> = None;
    let gate = |staged: &mut Staged| {
        if !may_ask(staged, globals) {
            return false;
        }
        let repo = staged.repository(globals);
        planned = plan(source, current, repo.as_ref(), scope);
        // A git that said nothing says nothing of the host this checkout belongs to either.
        planned.is_some() && !forgejo_core::context::git::hung()
    };
    let Ok(Some(mut rt)) = Runtime::inspect_if(globals, how, gate) else { return };
    let Some(plan) = planned else { return };
    // Boards are asked for with the web session, which says itself whether there is one.
    if !matches!(plan, Plan::Boards(_)) && !may_send(rt.credential()) {
        return;
    }
    crate::runtime::block_on_value(async {
        match plan {
            Plan::Requests(asks) => gather(rt.client(), asks, tx).await,
            Plan::OwnedBy { owner, name } => {
                if let Ok(items) = owner_repos(rt.client(), &owner, &name).await {
                    let _ = tx.send(items);
                }
            }
            Plan::Listed(path, all) => {
                let req = Request::get(path).query("limit", LIMIT);
                if let Ok(v) = rt.client().value(req).await {
                    let _ = tx.send(listed(&v, all));
                }
            }
            Plan::Workflows(slug) => {
                if let Ok(files) =
                    workflow::discover(&Api::new(rt.client().clone()), &slug, None).await
                {
                    let _ = tx.send(files.into_iter().map(|f| Item::new(f.name, f.path)).collect());
                }
            }
            Plan::Boards(pages) => boards(&mut rt, &pages, tx).await,
        }
    });
}

/// Send every one of `asks` at once, and each answer's candidates to `tx` as it comes: a request
/// that never answers holds back no other's.
pub(super) async fn gather(client: &Client, asks: Vec<Ask>, tx: &mpsc::Sender<Vec<Item>>) {
    let answers = asks.into_iter().map(|(path, query, read)| {
        let mut req = Request::get(path).query("limit", LIMIT);
        for (k, v) in query {
            req = req.query(k, v);
        }
        async move { client.value(req).await.ok().map(|v| read(&v)) }
    });
    as_they_come(answers, tx).await;
}

/// The titles of the boards on `pages`, read with the web session as it is.
async fn boards(rt: &mut Runtime, pages: &[String], tx: &mpsc::Sender<Vec<Item>>) {
    let Ok(Some(session)) = crate::web::AsSaved::load(rt) else { return };
    let answers = pages.iter().map(|page| async {
        let found = parse_index(&session.page(page).await?.text()).ok()?;
        let item = |b: ProjectRef| Item::new(b.title, if b.closed { "closed" } else { "" });
        Some(found.into_iter().map(item).collect())
    });
    as_they_come(answers, tx).await;
}

async fn as_they_come<F>(answers: impl Iterator<Item = F>, tx: &mpsc::Sender<Vec<Item>>)
where
    F: Future<Output = Option<Vec<Item>>>,
{
    let mut pending: futures::stream::FuturesUnordered<F> = answers.collect();
    while let Some(answer) = pending.next().await {
        // Nobody listens any more once the deadline has passed.
        if answer.is_some_and(|items| tx.send(items).is_err()) {
            return;
        }
    }
}

/// Whether the instance may be asked, from `config.toml`, `hosts.toml` and the selection alone,
/// before any credential is read: a host the line did not invent, and `api_completion` not turned
/// off for it.
fn may_ask(staged: &Staged, globals: &GlobalOpts) -> bool {
    let Staged { chosen, hosts, config, .. } = staged;
    if chosen.tied.is_some() {
        return false;
    }
    let host = &chosen.host;
    let saved = |key: Option<&HostKey>| {
        key == Some(host) && hosts.get(host).is_some_and(|e| e.origin == Origin::File)
    };
    // A host typed on the line (`--host`, or inside `-R`) must be the selected one, and saved in
    // `hosts.toml`: a half-typed name is not an instance to send a token to. The environment's
    // host is adopted as every command adopts it.
    if let Some(typed) = globals.host.as_deref()
        && !saved(hosts.typed(typed).ok().flatten().map(|e| &e.name))
    {
        return false;
    }
    if let Some(repo) = globals.repo.as_ref().filter(|r| r.host.is_some())
        && !saved(hosts.resolve_repo(repo).ok().flatten().as_ref())
    {
        return false;
    }
    config.api_completion(Some(host.as_str())) != ApiCompletion::Disabled
}

/// Whether requests may be sent with what was found: there is a credential, and it can be used
/// without anybody noticing. A key in ssh-agent is not such a one: using it can ask for a touch, a
/// PIN or a click.
fn may_send(credential: &CredentialState) -> bool {
    match credential {
        CredentialState::None | CredentialState::Locked => false,
        CredentialState::Signed { signer, .. } => !matches!(signer.key, SignerKey::Agent),
        CredentialState::Token { .. } | CredentialState::Oauth { .. } => true,
    }
}

/// How one response becomes candidates.
pub(super) type Read = fn(&Value) -> Vec<Item>;

/// One request: its path, its query beyond `limit`, and how to read the answer.
pub(super) type Ask = (String, Vec<(&'static str, String)>, Read);

/// What to ask the instance for one source.
#[derive(Debug)]
enum Plan {
    Requests(Vec<Ask>),
    /// The repositories of `owner` whose names have `name` in them, which take its id first.
    OwnedBy {
        owner: String,
        name: String,
    },
    /// Everything at this path of the API.
    Listed(String, &'static Listing),
    /// The workflow files of this repository.
    Workflows(RepoSlug),
    /// The boards on these pages of the web root.
    Boards(Vec<String>),
}

/// The requests for `source`: each a path, its query beyond `limit`, and how to read it. `None`
/// when the line does not give what the source needs (a repository, an organization).
fn plan(source: Source, current: &str, repo: Option<&RepoContext>, scope: &Scope) -> Option<Plan> {
    match source {
        Source::Workflow => Some(Plan::Workflows(repo?.slug.clone())),
        Source::Project => board_pages(repo, scope).map(Plan::Boards),
        Source::Listed(all) => listed_at(all, repo, scope).map(|path| Plan::Listed(path, all)),
        // `owner/` or `owner/na`: that owner's own, newest first or searched for `na`.
        Source::Repo if let Some((owner, name)) = owner_and_name(current) => {
            Some(Plan::OwnedBy { owner: owner.to_owned(), name: name.to_owned() })
        }
        _ => requests(source, current, repo, scope).map(Plan::Requests),
    }
}

/// Where `all` is, for what the line names.
fn listed_at(all: &Listing, repo: Option<&RepoContext>, scope: &Scope) -> Option<String> {
    let path = all.path;
    match all.under {
        Under::Instance => Some(path.to_owned()),
        Under::Scope if scope.global => Some(format!("/admin{path}")),
        Under::Scope if scope.user => Some(format!("/user{path}")),
        Under::Scope if let Some(org) = &scope.org => {
            Some(format!("/orgs/{}{path}", encode::seg(org).ok()?))
        }
        Under::Repo | Under::Scope => in_repo(repo, path.trim_start_matches('/')),
    }
}

/// The elements of `v`, or of the list that is all it holds, as `all` says to read them.
fn listed(v: &Value, all: &Listing) -> Vec<Item> {
    let field = |i: &Value, at: &str| match i.pointer(at) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let v = v.as_object().and_then(|o| o.values().find(|v| v.is_array())).unwrap_or(v);
    list(v, |i| {
        let help = if all.help.is_empty() { String::new() } else { field(i, all.help) };
        Some(Item::new(field(i, all.value), help))
    })
}

/// `tail` below `/repos/o/r`.
fn in_repo(repo: Option<&RepoContext>, tail: &str) -> Option<String> {
    let slug = &repo?.slug;
    let (owner, name) = (encode::seg(&slug.owner).ok()?, encode::seg(&slug.name).ok()?);
    Some(format!("/repos/{owner}/{name}/{tail}"))
}

/// Where the boards a line can mean are listed: with `--owner X`, X's; for a `fjo project` command
/// without it, the repository's; and putting an issue on one takes the repository's and its
/// owner's.
fn board_pages(repo: Option<&RepoContext>, scope: &Scope) -> Option<Vec<String>> {
    let indexes = match (&scope.owner, repo) {
        (Some(owner), _) => vec![ops::index_of_owner(owner)],
        (None, None) => return None,
        (None, Some(r)) if scope.leaf.starts_with("project") => vec![ops::index_of_repo(&r.slug)],
        (None, Some(r)) => vec![ops::index_of_repo(&r.slug), ops::index_of_owner(&r.slug.owner)],
    };
    let states: &[&str] = match scope.state {
        State::Open => &["open"],
        State::Closed => &["closed"],
        State::All => &["open", "closed"],
    };
    let pages = |index: String| states.iter().map(move |s| format!("{index}?state={s}"));
    Some(indexes.into_iter().flat_map(pages).collect())
}

/// [`plan`], for a source each of whose requests stands alone.
fn requests(
    source: Source,
    current: &str,
    repo: Option<&RepoContext>,
    scope: &Scope,
) -> Option<Vec<Ask>> {
    let org = scope.org.as_deref().and_then(|o| encode::seg(o).ok());
    let state = scope.state.as_str();
    let in_repo = |tail: &str| in_repo(repo, tail);
    let none = Vec::new;
    let one = |path: Option<String>, query: Vec<(&'static str, String)>, read: Read| {
        path.map(|p| vec![(p, query, read)])
    };
    match source {
        Source::Issue => {
            one(in_repo("issues"), vec![("state", state.into()), ("type", "issues".into())], |v| {
                list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
            })
        }
        // A merged pull request is closed too, and cannot be reopened.
        Source::Pull => {
            let read: Read = if scope.leaf == "pr reopen" { unmerged_pulls } else { pulls };
            one(in_repo("pulls"), vec![("state", state.into())], read)
        }
        // An organization's labels with `--org` (`label edit NAME --org acme`), else the
        // repository's.
        Source::Label => match &org {
            Some(org) => one(Some(format!("/orgs/{org}/labels")), none(), labels),
            None => one(in_repo("labels"), none(), labels),
        },
        Source::Milestone => {
            let mut query = vec![("state", state.into())];
            query.extend(typed("name", current));
            one(in_repo("milestones"), query, |v| {
                list(v, |i| Some(Item::new(text(i, "title"), text(i, "description"))))
            })
        }
        Source::Branch => one(in_repo("branches"), none(), branches),
        Source::Tag => one(in_repo("tags"), none(), tags),
        Source::Revision => {
            let mut plan = one(in_repo("branches"), none(), branches)?;
            plan.extend(one(in_repo("tags"), none(), tags)?);
            Some(plan)
        }
        Source::Release => one(in_repo("releases"), none(), |v| {
            list(v, |i| Some(Item::new(text(i, "tag_name"), text(i, "name"))))
        }),
        Source::Run => one(in_repo("actions/runs"), none(), |v| {
            list(&v["workflow_runs"], |i| {
                let index = number_at(i, "index_in_repo").unwrap_or_default();
                let help = format!("#{index} {} · {}", text(i, "status"), text(i, "title"));
                Some(Item::new(number_at(i, "id")?, help))
            })
        }),
        // The scope the line gives, and never another: an organization's with `--org`, the
        // user's with `--user`, else the repository's.
        Source::Secret | Source::Variable => {
            let kind = if source == Source::Secret { "secrets" } else { "variables" };
            let path = match (&org, scope.user) {
                (Some(org), _) => Some(format!("/orgs/{org}/actions/{kind}")),
                (None, true) => Some(format!("/user/actions/{kind}")),
                (None, false) => in_repo(&format!("actions/{kind}")),
            };
            one(path, none(), named)
        }
        // Someone to assign or ask for review is one of the repository's assignees; any other
        // user (an author, a member to add, someone to block) is anyone on the instance, searched
        // for once something is typed. An assignee argument searches too, beside the list.
        Source::User => {
            let mut plan = match (scope.assignable, repo) {
                (true, Some(_)) => one(in_repo("assignees"), none(), users)?,
                _ => Vec::new(),
            };
            plan.extend(search_users(current));
            (!plan.is_empty()).then_some(plan)
        }
        Source::Org => Some(vec![("/user/orgs".to_owned(), none(), orgs)]),
        // An owner may be a user: the signed-in one, and once something is typed, the users
        // whose names match it, beside the user's organizations.
        Source::Owner => {
            let mut plan: Vec<Ask> =
                vec![("/user/orgs".to_owned(), none(), orgs), ("/user".to_owned(), none(), me)];
            if !current.is_empty() {
                plan.push((
                    "/users/search".to_owned(),
                    vec![("q", current.to_owned())],
                    found_users,
                ));
            }
            Some(plan)
        }
        // A bare team name, in the organization the line names, else the repository's owner;
        // with neither there is nothing to list.
        Source::Team => {
            let team_org = scope.team_org.as_deref().or(repo.map(|r| r.slug.owner.as_str()));
            let org = encode::seg(team_org?).ok()?;
            Some(vec![(format!("/orgs/{org}/teams"), none(), bare_teams)])
        }
        // `org/team`: once a `/` is typed, that organization's teams; before it, each
        // organization as `org/` to continue from (and for a principal, the users too).
        Source::TeamRef | Source::Principal => match current.split_once('/') {
            Some((org, _)) => {
                let org = encode::seg(org).ok()?;
                Some(vec![(format!("/orgs/{org}/teams"), none(), teams_of_org)])
            }
            None => {
                let mut plan = match source {
                    Source::Principal => search_users(current),
                    _ => Vec::new(),
                };
                plan.push(("/user/orgs".to_owned(), none(), orgs_to_continue));
                Some(plan)
            }
        },
        // Nothing typed: your own repositories. A name typed: the instance's search for it.
        Source::Repo if current.is_empty() => Some(vec![("/user/repos".to_owned(), none(), repos)]),
        Source::Repo => {
            Some(vec![("/repos/search".to_owned(), typed("q", current), searched_repos)])
        }
        Source::PushMirror => one(in_repo("push_mirrors"), none(), |v| {
            // The address without any credentials it carries.
            list(v, |i| {
                let address =
                    forgejo_core::http::redact::without_credentials(&text(i, "remote_address"));
                Some(Item::new(text(i, "remote_name"), address))
            })
        }),
        // [`plan`] has its own way for these.
        Source::Workflow | Source::Project | Source::Listed(_) => None,
        Source::Host
        | Source::Login
        | Source::Alias
        | Source::HelpTopic
        | Source::Fields
        | Source::Remote => None,
    }
}

/// Every element of the array `v`, read by `item`.
fn list(v: &Value, item: impl Fn(&Value) -> Option<Item>) -> Vec<Item> {
    v.as_array().map(|a| a.iter().filter_map(&item).collect()).unwrap_or_default()
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}

fn number(v: &Value) -> Option<String> {
    number_at(v, "number")
}

fn number_at(v: &Value, key: &str) -> Option<String> {
    v[key].as_u64().map(|n| n.to_string())
}

fn pulls(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(number(i)?, text(i, "title"))))
}

/// The pull requests in `v` that were closed without being merged.
fn unmerged_pulls(v: &Value) -> Vec<Item> {
    list(v, |i| match i["merged"].as_bool() {
        Some(true) => None,
        Some(false) | None => Some(Item::new(number(i)?, text(i, "title"))),
    })
}

fn named(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), "")))
}

/// The signed-in user, from `GET /user`.
fn me(v: &Value) -> Vec<Item> {
    vec![Item::new(text(v, "login"), "you")]
}

/// The users whose names match `current`, once something is typed: an instance's whole user list
/// is no list to page through at a prompt.
fn search_users(current: &str) -> Vec<Ask> {
    match current.trim().is_empty() {
        true => Vec::new(),
        false => vec![("/users/search".to_owned(), vec![("q", current.to_owned())], found_users)],
    }
}

/// `GET /users/search`'s users, inside its `data`.
fn found_users(v: &Value) -> Vec<Item> {
    users(&v["data"])
}

fn labels(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), text(i, "description"))))
}

fn branches(v: &Value) -> Vec<Item> {
    list(v, |i| {
        let protected = i["protected"].as_bool().unwrap_or(false);
        Some(Item::new(text(i, "name"), if protected { "protected" } else { "branch" }))
    })
}

fn tags(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), "tag")))
}

fn users(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "login"), text(i, "full_name"))))
}

fn orgs(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "username"), text(i, "full_name"))))
}

/// Each organization as `org/`, to go on to one of its teams.
fn orgs_to_continue(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(format!("{}/", text(i, "username")), "organization")))
}

/// `org/team`, from `GET /orgs/{org}/teams`.
fn teams_of_org(v: &Value) -> Vec<Item> {
    list(v, |i| {
        let org = i["organization"]["username"]
            .as_str()
            .or_else(|| i["organization"]["name"].as_str())?;
        Some(Item::new(format!("{org}/{}", text(i, "name")), text(i, "description")))
    })
}

/// A team's bare name, for a command whose organization is its own argument.
fn bare_teams(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "name"), text(i, "description"))))
}

/// The owner and the start of a name of a repository typed as `owner/na`.
fn owner_and_name(current: &str) -> Option<(&str, &str)> {
    let (owner, name) = current.split_once('/')?;
    (!owner.is_empty() && !name.contains('/')).then_some((owner, name))
}

/// The repositories `owner` (a user or an organization) owns: its id from `GET /users/{owner}`
/// (which answers for an organization too), then `/repos/search` with that id, owned ones only,
/// searched for `name` once one is typed, newest first.
async fn owner_repos(
    client: &forgejo_core::http::Client,
    owner: &str,
    name: &str,
) -> forgejo_core::Result<Vec<Item>> {
    let user = client.value(Request::get(format!("/users/{}", encode::seg(owner)?))).await?;
    let Some(uid) = user["id"].as_i64() else { return Ok(Vec::new()) };
    let mut req = Request::get("/repos/search")
        .query("uid", uid)
        .query("exclusive", true)
        .query("sort", "created")
        .query("order", "desc")
        .query("limit", LIMIT);
    if !name.is_empty() {
        req = req.query("q", name);
    }
    Ok(searched_repos(&client.value(req).await?))
}

/// `GET /repos/search`'s repositories, inside its `data`.
fn searched_repos(v: &Value) -> Vec<Item> {
    repos(&v["data"])
}

/// `key=current` as a query, for a route that filters on the server; nothing when nothing is
/// typed.
fn typed(key: &'static str, current: &str) -> Vec<(&'static str, String)> {
    match current.is_empty() {
        true => Vec::new(),
        false => vec![(key, current.to_owned())],
    }
}

fn repos(v: &Value) -> Vec<Item> {
    list(v, |i| Some(Item::new(text(i, "full_name"), text(i, "description"))))
}
