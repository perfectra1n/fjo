//! `fjo runner`: Actions runners at the scope they are registered at: this repository, an
//! organization (`--org`), your account (`--user`) or the instance (`--admin`).
//!
//! # A runner is named by its id or its name
//!
//! Forgejo does not require runner names to be unique, so a name two runners share is refused with
//! both ids, never guessed. A name may be all digits, so bare digits are an id: `delete 12` run
//! again after runner 12 is gone must not take the runner *named* 12. Only `view` falls back to the
//! name, and says so. `name:12` is always the name.
//!
//! # Seen from a scope, registered at another
//!
//! A repository can use the runners of its owner and of the instance, and Forgejo's listing and
//! `GET …/runners/{id}` show those too. Its `DELETE` removes only what is registered at the scope
//! itself and answers anything else with a bare 404 (`DeleteRunner` in
//! `routers/api/v1/shared/runners.go`), so `delete` looks at where a runner is registered first.
//!
//! # What Forgejo has no route for
//!
//! Renaming, enabling or disabling a runner. `create` registers one and prints the token its
//! process connects with; `token` prints the registration token `forgejo-runner register` takes,
//! which Forgejo 15 deprecated. Reading that token makes one when there is none, so `--dry-run`
//! withholds it.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, fields as f, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::{PageInfo, Paging};
use forgejo_model::{ActionRunner, ActionRunnerStatus, RegisterRunnerOptions};
use futures::TryStreamExt;

use crate::args::{OwnerScope, Refusal, YesArg, open_enum};
use crate::cmd::support::render::{YesNo, state_cell, yes_no};
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, Fetched, FieldTable, Prepared, Window, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(crate) const RUNNER_FIELDS: FieldTable = FieldTable::Model(f::FIELDS_ACTION_RUNNER);
pub(crate) const CREATED_FIELDS: FieldTable = FieldTable::Model(f::FIELDS_REGISTER_RUNNER_RESPONSE);

const RUNNER: Noun =
    Noun { one: "runner", many: "runners", called: "named", keys: "names", field: "name" };

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the runners a scope can use, with the labels each one offers
    List(ListArgs),
    /// Show one runner
    View(OneArgs),
    /// Register a runner and print the id and token its process connects with
    #[command(
        visible_alias = "register",
        long_about = "\
Register a runner and print the UUID and the token its process connects with. Forgejo shows the
token only this once.

Put both in the runner's configuration file:

  server:
    connections:
      forgejo:
        url: https://git.example.org/
        uuid: UUID
        token: TOKEN

or start it with `forgejo-runner daemon --url URL --uuid UUID --token-url file:///PATH`."
    )]
    Create(CreateArgs),
    /// Unregister runners; their processes keep running but get no new jobs, and what a job
    /// running on one still reports is refused
    Delete(DeleteArgs),
    /// Print the registration token that `forgejo-runner register --token` takes
    #[command(long_about = "\
Print the registration token of the scope, which `forgejo-runner register --token` takes. One is
made when there is none.

Anyone who has it can register runners. Forgejo 15 deprecated it in favour of
`fjo runner create`, whose token is good for one runner.")]
    Token(ScopeArgs),
}

/// Whose runners: a repository's (the default), an organization's, yours, or the instance's.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct ScopeArgs {
    /// Runners of an organization instead of this repository
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name, conflicts_with_all = ["user", "admin"])]
    pub org: Option<String>,
    /// Your own runners instead of this repository's
    #[arg(long, conflicts_with = "admin")]
    pub user: bool,
    /// Runners of the instance; a list has those of every scope (admin only)
    #[arg(long)]
    pub admin: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Only runners registered directly against the scope, excluding inherited ones
    #[arg(long = "owned-only")]
    pub owned_only: bool,
    /// Only runners whose status matches: offline, idle or active
    #[arg(long, value_name = "STATUS", value_parser = open_enum::<ActionRunnerStatus>(), hide_possible_values = true)]
    pub status: Option<ActionRunnerStatus>,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The runner: its id or its name (`name:12` for a name that is all digits)
    #[arg(value_name = "RUNNER")]
    pub runner: RunnerRef,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Its name
    #[arg(value_name = "NAME", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub name: String,
    /// What it is for
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Unregister it after one job
    #[arg(long)]
    pub ephemeral: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The runners: each an id or a name (`name:12` for a name that is all digits)
    #[arg(value_name = "RUNNER", required = true)]
    pub runners: Vec<RunnerRef>,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

/// A runner as typed. Only ASCII digits that fit an id are digits: `+7` is a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerRef {
    /// `id:12`: only the id.
    Id(i64),
    /// `name:12`, or anything that is not all digits: only the name.
    Name(String),
    /// `12`: the runner with that id; `view` alone falls back to the one named `typed`.
    Digits { id: i64, typed: String },
}

fn digits(s: &str) -> Option<i64> {
    s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse().ok()).flatten()
}

impl FromStr for RunnerRef {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if let Some(id) = s.strip_prefix("id:") {
            return digits(id)
                .map(Self::Id)
                .ok_or_else(|| Refusal::new(format!("{id:?} is not a runner's id, a number")));
        }
        let name = s.strip_prefix("name:");
        if name.unwrap_or(s).trim().is_empty() {
            return Err(Refusal::new("the runner is empty; pass its id or its name"));
        }
        Ok(match (name, digits(s)) {
            (Some(name), _) => Self::Name(name.to_owned()),
            (None, Some(id)) => Self::Digits { id, typed: s.to_owned() },
            (None, None) => Self::Name(s.to_owned()),
        })
    }
}

impl fmt::Display for RunnerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "id:{id}"),
            Self::Digits { typed: s, .. } | Self::Name(s) => f.write_str(s),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List(_) | Cmd::View(_) => RUNNER_FIELDS,
        Cmd::Create(_) => CREATED_FIELDS,
        Cmd::Delete(_) => FieldTable::REPORTS,
        Cmd::Token(_) => FieldTable::Prose("it prints the token alone"),
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = &support::api(rt);
        let at = |scope| Runners::at(rt, globals, api, scope);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, api, a).await,
            Cmd::View(a) => {
                let runner = at(&a.scope)?.view(&a.runner).await?;
                let rows = rows(emit, &runner);
                emit.detail(support::to_value(&runner)?, rows)
            }
            Cmd::Create(a) => create(&at(&a.scope)?, emit, a).await,
            Cmd::Delete(a) => at(&a.scope)?.delete(emit, &a.runners, a.yes).await,
            Cmd::Token(scope) => {
                let token = at(scope)?.registration_token().await?;
                emit.line(&token)
            }
        }
    })
}

/// The runner routes of one scope: the only place [`OwnerScope`] meets them.
pub(crate) struct Runners<'a> {
    pub api: &'a Api,
    pub scope: OwnerScope,
}

impl<'a> Runners<'a> {
    fn at(rt: &Runtime, globals: &GlobalOpts, api: &'a Api, scope: &ScopeArgs) -> Result<Self> {
        let scope = OwnerScope::from_flags(scope.org.as_deref(), scope.user, scope.admin, || {
            Ok(rt.repo(globals)?.slug.clone())
        })?;
        Ok(Self { api, scope })
    }

    /// The runners in `window`: those registered at the scope, and with `visible` those it can
    /// use besides. At [`OwnerScope::Global`] `visible` means every runner there is.
    ///
    /// No route takes a status, so one is filtered here, before the window counts; how many have
    /// it is then known only when the walk reached the end.
    pub(crate) async fn list(
        &self,
        globals: &GlobalOpts,
        window: Window,
        visible: bool,
        status: Option<&ActionRunnerStatus>,
    ) -> Result<Fetched<ActionRunner>> {
        let visible = Some(visible);
        let (admin, user, org, repo) =
            (self.api.admin(), self.api.user(), self.api.org(), self.api.repo());
        macro_rules! walk {
            ($q:expr, $list:expr, $page:expr) => {{
                let q = $q;
                match status {
                    None => support::fetch(globals, window, $list(&q), |p| $page(&q, p)).await,
                    Some(want) => {
                        let wanted = $list(&q).try_filter(|r: &ActionRunner| {
                            let is = r.status.as_str().eq_ignore_ascii_case(want.as_str());
                            std::future::ready(is)
                        });
                        Ok(Fetched { items: window.drain(wanted).await?, total: None, window })
                    }
                }
            }};
        }
        match &self.scope {
            OwnerScope::Global => walk!(
                query::GetAdminRunnersQuery { visible, ..Default::default() },
                |q| admin.get_admin_runners(q),
                |q, p| admin.get_admin_runners_page(q, p)
            ),
            OwnerScope::Me => walk!(
                query::GetUserRunnersQuery { visible, ..Default::default() },
                |q| user.get_user_runners(q),
                |q, p| user.get_user_runners_page(q, p)
            ),
            OwnerScope::Org(name) => walk!(
                query::GetOrgRunnersQuery { visible, ..Default::default() },
                |q| org.get_org_runners(name, q),
                |q, p| org.get_org_runners_page(name, q, p)
            ),
            OwnerScope::Repo(slug) => walk!(
                query::GetRepoRunnersQuery { visible, ..Default::default() },
                |q| repo.get_repo_runners(&slug.owner, &slug.name, q),
                |q, p| repo.get_repo_runners_page(&slug.owner, &slug.name, q, p)
            ),
        }
    }

    /// Every runner the scope can use, to look a name up in.
    ///
    /// Forgejo lists them by when each was last heard from, so with several pages the list moves
    /// while it is read: a runner can come twice and hide another of the same name. That shows, as
    /// a repeat or as fewer than the first page counted, and the list is read again.
    async fn all(&self) -> Result<All> {
        let mut read = self.read_all().await?;
        for _ in 1..LIST_READS {
            if read.settled {
                break;
            }
            read = self.read_all().await?;
        }
        Ok(read)
    }

    async fn read_all(&self) -> Result<All> {
        let (mut runners, first) = self.page(1).await?;
        let (mut seen, mut last, mut next) = (runners.len(), first.returned, 2);
        let more = |seen: usize, info: &PageInfo| match first.total_count {
            Some(total) => (seen as u64) < total,
            None => info.links.next.is_some(),
        };
        let mut info = first.clone();
        while last > 0 && more(seen, &info) {
            let (items, now) = self.page(next).await?;
            (last, next) = (items.len(), next + 1);
            seen += last;
            runners.extend(items);
            info = now;
        }
        let mut ids = BTreeSet::new();
        runners.retain(|r| ids.insert(r.id));
        let settled = runners.len() == seen && first.total_count.is_none_or(|n| n == seen as u64);
        Ok(All { runners, settled })
    }

    /// One page of every runner the scope can use.
    async fn page(&self, page: i32) -> Result<(Vec<ActionRunner>, PageInfo)> {
        macro_rules! q {
            ($query:ident) => {
                &query::$query { visible: Some(true), page: Some(page), limit: Some(LOOKUP_PAGE) }
            };
        }
        let paging = Paging::default();
        match &self.scope {
            OwnerScope::Global => {
                self.api.admin().get_admin_runners_page(q!(GetAdminRunnersQuery), paging).await
            }
            OwnerScope::Me => {
                self.api.user().get_user_runners_page(q!(GetUserRunnersQuery), paging).await
            }
            OwnerScope::Org(name) => {
                self.api.org().get_org_runners_page(name, q!(GetOrgRunnersQuery), paging).await
            }
            OwnerScope::Repo(s) => {
                let q = q!(GetRepoRunnersQuery);
                self.api.repo().get_repo_runners_page(&s.owner, &s.name, q, paging).await
            }
        }
    }

    async fn get(&self, id: i64) -> Result<ActionRunner> {
        let id = id.to_string();
        match &self.scope {
            OwnerScope::Repo(s) => self.api.repo().get_repo_runner(&s.owner, &s.name, &id).await,
            OwnerScope::Org(org) => self.api.org().get_org_runner(org, &id).await,
            OwnerScope::Me => self.api.user().get_user_runner(&id).await,
            OwnerScope::Global => self.api.admin().get_admin_runner(&id).await,
        }
    }

    async fn unregister(&self, id: i64) -> Result<()> {
        let id = id.to_string();
        match &self.scope {
            OwnerScope::Repo(s) => self.api.repo().delete_repo_runner(&s.owner, &s.name, &id).await,
            OwnerScope::Org(org) => self.api.org().delete_org_runner(org, &id).await,
            OwnerScope::Me => self.api.user().delete_user_runner(&id).await,
            OwnerScope::Global => self.api.admin().delete_admin_runner(&id).await,
        }
    }

    #[allow(deprecated, reason = "runners and instances from before `create` have only this")]
    async fn registration_token(&self) -> Result<String> {
        let answer = match &self.scope {
            OwnerScope::Repo(s) => {
                self.api.repo().get_runner_registration_token(&s.owner, &s.name).await
            }
            OwnerScope::Org(org) => self.api.org().get_runner_registration_token(org).await,
            OwnerScope::Me => self.api.user().get_runner_registration_token().await,
            OwnerScope::Global => self.api.admin().get_runner_registration_token().await,
        }?;
        if answer.token.is_empty() {
            return Err(usage(format!("{} answered without a registration token", self.scope)));
        }
        Ok(answer.token)
    }

    /// The runner to show. Digits no runner has as its id may be the name of one, which is said.
    async fn view(&self, wanted: &RunnerRef) -> Result<ActionRunner> {
        let (id, typed) = match wanted {
            RunnerRef::Id(id) => return self.get(*id).await,
            RunnerRef::Name(name) => {
                let all = self.all().await?;
                return named(&all.runners, name, Matching::IgnoreCase).cloned().map_err(|miss| {
                    match (miss, all.settled) {
                        (Miss::None { .. }, false) => self.moved(name),
                        (miss, _) => self.missed(name, miss),
                    }
                });
            }
            RunnerRef::Digits { id, typed } => (*id, typed),
        };
        let miss = match self.get(id).await {
            Err(e) if e.answered_not_found() => e,
            found => return found,
        };
        // The 404 is the answer to what was asked: a list that cannot be read does not replace it.
        let Ok(all) = self.all().await else { return Err(miss) };
        match named(&all.runners, typed, Matching::IgnoreCase) {
            Ok(r) => {
                support::warn(&format!(
                    "note: no runner of {} has id {id}; this is the one named {typed} (id {})",
                    self.scope, r.id
                ));
                Ok(r.clone())
            }
            Err(Miss::Ambiguous { hits }) => Err(self.missed(typed, Miss::Ambiguous { hits })),
            Err(Miss::None { .. }) => Err(miss),
        }
    }

    /// The runner to unregister. Digits are an id and nothing else, and a name is acted on only
    /// when the list it was found in held still.
    async fn to_change(&self, all: Option<&All>, wanted: &RunnerRef) -> Result<ActionRunner> {
        let (id, typed) = match (wanted, all) {
            (RunnerRef::Name(name), Some(all)) if all.settled => {
                return named(&all.runners, name, Matching::Exact)
                    .cloned()
                    .map_err(|miss| self.missed(name, miss));
            }
            (RunnerRef::Name(name), _) => return Err(self.moved(name)),
            (RunnerRef::Id(id), _) => return self.get(*id).await,
            (RunnerRef::Digits { id, typed }, _) => (*id, typed),
        };
        let miss = match self.get(id).await {
            Err(e) if e.answered_not_found() => e,
            found => return found,
        };
        // Said when it can be; the 404 is the answer either way.
        if let Ok(all) = self.all().await
            && !matches!(named(&all.runners, typed, Matching::Exact), Err(Miss::None { .. }))
        {
            support::warn(&format!(
                "note: {typed} is read as an id, and no runner of {} has it; one is named that: \
                 pass `name:{typed}` to mean it",
                self.scope
            ));
        }
        Err(miss)
    }

    /// A list that would not hold still, so that a name in it proves nothing.
    fn moved(&self, name: &str) -> Error {
        usage(format!(
            "the runners of {} changed each time fjo read the list, so it cannot tell which one is \
             named {name:?}, or whether two are. Name it by its id, as `{}` prints it",
            self.scope,
            self.command("runner list")
        ))
    }

    fn missed(&self, name: &str, miss: Miss<'_, ActionRunner>) -> Error {
        match miss {
            Miss::None { .. } => miss.into_error(RUNNER, name, &self.scope, "", |_| String::new()),
            // Not the shared answer, which offers a rename: Forgejo has no route for one.
            Miss::Ambiguous { hits } => {
                let ids: Vec<String> = hits.iter().map(|r| r.id.to_string()).collect();
                let first = ids.first().map_or("", String::as_str);
                usage(format!(
                    "{} has {} runners named {name:?} (ids {}), and fjo will not guess which you \
                     meant. Name one by its id, as in `{}`",
                    self.scope,
                    hits.len(),
                    ids.join(", "),
                    self.command("runner view").operand(&format!("id:{first}")),
                ))
            }
        }
    }

    /// `fjo <words>` at this scope.
    fn command(&self, words: &str) -> Command {
        let cmd = support::command(words);
        match &self.scope {
            OwnerScope::Repo(slug) => cmd.with_repo(slug),
            OwnerScope::Org(org) => cmd.flag_value("--org", org),
            OwnerScope::Me => cmd.flag("--user"),
            OwnerScope::Global => cmd.flag("--admin"),
        }
    }

    /// Whether `r` is registered at this scope rather than only usable from it.
    fn owns(&self, r: &ActionRunner) -> bool {
        match &self.scope {
            OwnerScope::Global => true,
            OwnerScope::Repo(_) => r.repo_id != 0,
            OwnerScope::Org(_) | OwnerScope::Me => r.owner_id != 0,
        }
    }

    /// Check every runner, confirm once, and unregister each. Shared with `admin runner delete`.
    pub(crate) async fn delete(
        &self,
        emit: &Emit,
        targets: &[RunnerRef],
        yes: YesArg,
    ) -> Result<()> {
        // One listing answers for every name; none is needed when each is an id.
        let by_name = targets.iter().any(|t| matches!(t, RunnerRef::Name(_)));
        let all = if by_name { Some(self.all().await?) } else { None };
        let check = async |wanted: &RunnerRef| {
            let runner = self.to_change(all.as_ref(), wanted).await?;
            if !self.owns(&runner) {
                let (at, flag) = match runner.owner_id {
                    0 => ("the instance", "--admin"),
                    _ => ("an account", "--org or --user"),
                };
                return Err(usage(format!(
                    "runner {} (id {}) is registered at {at}: {} can use it but not unregister \
                     it. Do that with {flag}",
                    runner.name, runner.id, self.scope
                )));
            }
            Ok(runner)
        };
        let plan = Plan::resolve(targets, check, |r| r.id).await?;
        // Said before the question, and with `--yes` too, which nobody is asked with.
        for r in plan.values().filter(|r| r.status == ActionRunnerStatus::Active) {
            support::warn(&at_work(r));
        }
        plan.confirm(yes, |r| {
            let (name, id, status) = (&r.name, r.id, &r.status);
            format!("unregister runner {name} (id {id}, {status}) from {}", self.scope)
        })?;
        plan.run(async |r| {
            self.unregister(r.id).await?;
            emit.done(&format!(
                "unregistered runner {} (id {}); its process is still running but will get no new \
                 jobs",
                r.name, r.id
            ));
            Ok(())
        })
        .await
    }
}

/// A list of runners, and whether it held still while it was read.
struct All {
    runners: Vec<ActionRunner>,
    settled: bool,
}

/// How many runners a lookup asks for at a time, and how often it reads a list that moves.
const LOOKUP_PAGE: i32 = 50;
const LIST_READS: usize = 3;

/// The one of `all` called `name`: by [`Matching::Exact`] to unregister it, since a second run would
/// otherwise take the one that differs only in case.
fn named<'a>(
    all: &'a [ActionRunner],
    name: &str,
    rule: Matching,
) -> std::result::Result<&'a ActionRunner, Miss<'a, ActionRunner>> {
    pick(all, name, |r| r.name.as_str(), rule)
}

/// What unregistering a runner does to the job it is running: Forgejo refuses every later report
/// of a runner it does not know (`routers/api/actions/runner/interceptor.go`).
fn at_work(r: &ActionRunner) -> String {
    format!(
        "warning: runner {} (id {}) is running a job; once it is unregistered, Forgejo takes no \
         more of that job's log and never learns its result",
        r.name, r.id
    )
}

/// `runner list`, which `run runners` prints as well.
pub(crate) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let runners = Runners::at(rt, globals, api, &args.scope)?;
    let window = Window::new(globals);
    // A repository's jobs are picked up by runners of its owner and of the instance too. A listing
    // without those would answer "no runners" where jobs run fine.
    let found = runners.list(globals, window, !args.owned_only, args.status.as_ref()).await?;
    let drawn = *emit.term();
    let shown = found.counted("runners");
    let items = found.items;
    emit.list_value(support::to_value(&items)?, items.len(), shown, |t| {
        t.headers(["ID", "NAME", "STATUS", "LABELS", "VERSION", "SCOPE"]);
        for r in &items {
            t.row([
                r.id.to_string(),
                r.name.clone(),
                state_cell(&drawn, r.status.as_str()),
                super::run::labels(&r.labels),
                r.version.clone(),
                registered_at(r),
            ]);
        }
    })?;
    // Only what the repository can use says anything about its jobs, and only a whole listing.
    let whole = !args.owned_only && args.status.is_none() && !window.skips();
    if items.is_empty() && whole && matches!(runners.scope, OwnerScope::Repo(_)) {
        support::note(
            rt.term(),
            &format!(
                "no runner is visible here, so any job this repository starts will wait forever. \
                 Register one with `{}`, and give it the labels your workflows' `runs-on:` values \
                 name.",
                runners.command("runner create").operand("NAME")
            ),
        );
    }
    Ok(())
}

/// Where a runner is registered, which decides which repositories can use it. Forgejo has `0` for
/// "not this kind".
pub(crate) fn registered_at(r: &ActionRunner) -> String {
    match (r.repo_id, r.owner_id) {
        (0, 0) => "instance".to_owned(),
        (0, owner) => format!("owner {owner}"),
        (repo, _) => format!("repo {repo}"),
    }
}

fn rows(emit: &Emit, r: &ActionRunner) -> Vec<(String, String)> {
    let mut rows = vec![
        ("id".to_owned(), r.id.to_string()),
        ("name".to_owned(), r.name.clone()),
        ("status".to_owned(), state_cell(emit.term(), r.status.as_str())),
        ("labels".to_owned(), super::run::labels(&r.labels)),
        ("version".to_owned(), r.version.clone()),
        ("scope".to_owned(), registered_at(r)),
        ("ephemeral".to_owned(), yes_no(r.ephemeral, YesNo::YesNo).to_owned()),
        ("uuid".to_owned(), r.uuid.clone()),
    ];
    if !r.description.is_empty() {
        rows.push(("description".to_owned(), r.description.clone()));
    }
    rows
}

async fn create(at: &Runners<'_>, emit: &mut Emit, args: &CreateArgs) -> Result<()> {
    let body = RegisterRunnerOptions {
        name: args.name.clone(),
        description: args.description.clone(),
        ephemeral: args.ephemeral.then_some(true),
    };
    let api = at.api;
    let made = match &at.scope {
        OwnerScope::Repo(s) => api.repo().register_repo_runner(&s.owner, &s.name, &body).await,
        OwnerScope::Org(org) => api.org().register_org_runner(org, &body).await,
        OwnerScope::Me => api.user().register_user_runner(&body).await,
        OwnerScope::Global => api.admin().register_admin_runner(&body).await,
    }?;
    let rows = vec![
        ("id".to_owned(), made.id.to_string()),
        ("uuid".to_owned(), made.uuid.clone()),
        ("token".to_owned(), made.token.clone()),
    ];
    emit.detail(support::to_value(&made)?, rows)?;
    emit.done(&format!(
        "registered runner {} at {}; the token is not shown again, and `fjo runner create --help` \
         says where it goes",
        args.name, at.scope
    ));
    Ok(())
}

#[cfg(test)]
mod tests;
