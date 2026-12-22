//! `fjo runner`: Actions runners at the scope they are registered at: this repository, an
//! organization (`--org`), your account (`--user`) or the instance (`--admin`).
//!
//! # A runner is named by its id or its name
//!
//! Forgejo does not require runner names to be unique, so a name two runners share is refused with
//! both ids, never guessed. A name may be all digits: bare digits are read as an id and as a name,
//! and refused when they are one runner's id and another's name. `id:12` and `name:12` say which.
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

use std::fmt;
use std::str::FromStr;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, fields as f, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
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
    #[command(long_about = "\
Register a runner and print the UUID and the token its process connects with. Forgejo shows the
token only this once.

Put both in the runner's configuration file:

  server:
    connections:
      forgejo:
        url: https://git.example.org/
        uuid: UUID
        token: TOKEN

or start it with `forgejo-runner daemon --url URL --uuid UUID --token-url file:///PATH`.")]
    Create(CreateArgs),
    /// Unregister runners; their processes keep running but get no new jobs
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
    /// The runner: its id or its name (`id:12` or `name:12` when digits could be either)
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
    /// The runners: each an id or a name (`id:12` or `name:12` when digits could be either)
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
    /// `12`: the runner with that id or the one named `typed`, refused when they differ.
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

    /// Every runner the scope can use.
    async fn all(&self) -> Result<Vec<ActionRunner>> {
        let everything = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        Ok(self.list(&everything, Window::new(&everything), true, None).await?.items)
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

    #[expect(deprecated, reason = "runners and instances from before `create` have only this")]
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

    async fn view(&self, wanted: &RunnerRef) -> Result<ActionRunner> {
        match wanted {
            RunnerRef::Id(id) => self.get(*id).await,
            RunnerRef::Name(_) | RunnerRef::Digits { .. } => {
                self.find(&self.all().await?, wanted).await
            }
        }
    }

    /// The runner `wanted` names among `all` the scope can use.
    async fn find(&self, all: &[ActionRunner], wanted: &RunnerRef) -> Result<ActionRunner> {
        let named = |name| pick(all, name, |r| r.name.as_str(), Matching::IgnoreCase);
        let (id, typed) = match wanted {
            RunnerRef::Id(id) => return self.get(*id).await,
            RunnerRef::Name(name) => {
                return named(name).cloned().map_err(|miss| self.missed(name, miss));
            }
            RunnerRef::Digits { id, typed } => (*id, typed),
        };
        let by_id = all.iter().find(|r| r.id == id);
        match (by_id, named(typed)) {
            (Some(r), Err(Miss::None { .. })) => Ok(r.clone()),
            (Some(r), Ok(named)) if named.id == r.id => Ok(r.clone()),
            (None, Ok(named)) => Ok(named.clone()),
            (Some(_), Ok(_) | Err(Miss::Ambiguous { .. })) => Err(usage(format!(
                "{typed} is the id of one runner of {} and the name of another; pass `id:{typed}` \
                 or `name:{typed}` to say which",
                self.scope
            ))),
            (None, Err(miss @ Miss::Ambiguous { .. })) => Err(self.missed(typed, miss)),
            // Neither: the server's own 404 for the id.
            (None, Err(Miss::None { .. })) => self.get(id).await,
        }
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
        // One listing answers for every name; none is needed when each is an `id:`.
        let by_id = targets.iter().all(|t| matches!(t, RunnerRef::Id(_)));
        let all = if by_id { Vec::new() } else { self.all().await? };
        let check = async |wanted: &RunnerRef| {
            let runner = self.find(&all, wanted).await?;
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
        plan.confirm(yes, |r| {
            format!("unregister runner {} (id {}) from {}", r.name, r.id, self.scope)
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
