//! `fjo team` — organization teams, their members and their repositories.
//!
//! Neither `gh` nor `tea` has any team command at all, so today every team operation is a raw API
//! call. That is more painful than it sounds, because **the team API is addressed by numeric id**:
//! `PUT /teams/{id}/members/{username}`, `DELETE /teams/{id}/repos/{org}/{repo}`, and so on. To
//! add someone to the `Dev` team by hand you first list `/orgs/{org}/teams`, find the id, and then
//! use it — every single time.
//!
//! So the one thing this group really provides is [`resolve::team`]: a team *name* becomes its id, and a
//! name that does not exist becomes an error listing the ones that do. Everything else follows from
//! that.
//!
//! # `edit` is a read-modify-write, deliberately
//!
//! `PATCH /teams/{id}` takes `EditTeamOption`, whose `name` is required and whose other fields are
//! not `Option`s — so a naive `edit --description x` would rename the team to `""`, clear its unit
//! list, and drop its permission to the default. Every field is therefore read back from the team
//! first and only the named ones are changed, which is `docs/porcelain-conventions.md`'s
//! "edit commands mutate; they never replace a whole set" applied to a body that cannot express
//! absence.
//!
//! # Units travel as `units_map`, never `units`
//!
//! Forgejo 17 deprecated the flat `units` list in favour of `units_map` (unit → access level).
//! The two do not combine: when a body carries a map, Forgejo uses the map and ignores the list,
//! and it also recomputes a below-admin `permission` from the map (the lowest level in it), so the
//! level the caller asked for is ignored too. A team read back from the server always has a
//! populated map, so everything goes out as the map: a `--unit` that names no level gets the
//! `--permission` one, which is what the server itself does with `units`. `--permission` alone
//! re-levels the units the team can already reach; beside `--unit` it says nothing about a unit
//! that is not named, so `--unit repo.wiki --permission write` does not raise the others.
//!
//! `--unit` is typed ([`UnitGrant`]): `repo.code=write`, `code=read`, `wiki=none`, or a bare
//! `repo.code` at `--permission`'s level. On `edit` the named units are merged over the team's
//! current map, so `--unit repo.wiki=none` takes one unit away and leaves the rest alone.
//!
//! # The owners team cannot be narrowed, renamed or deleted
//!
//! Every organization has one team with permission `owner`. Forgejo ignores access changes to it,
//! finds it by name (so renaming it leaves the organization with no owners team), and it always
//! reaches every repository. So `edit` of anything but its description, `delete`, and
//! `repo remove` on it are refused before anything is changed.
//!
//! # A removal that has nothing to remove
//!
//! Forgejo answers 204 to `DELETE` of a member or a repository the team does not have. Each is
//! looked up first, so "removed" is only said of what was there. A team with every repository of
//! the organization cannot lose one: it is refused, since the way out is `--no-all-repositories`,
//! which itself takes none of them away.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{
    CreateTeamOption, EditTeamOption, PermissionLevel, Team, TeamPermission, User,
};
use std::collections::{BTreeMap, BTreeSet};

use crate::args::team_unit::{merge_units, relevel};
use crate::args::{
    DefaultOwner, RepoArg, Switch, UnitGrant, UnitLevel, UserArg, YesArg, known_enum,
};
use crate::cmd::support;
use crate::cmd::support::render::YesNo;
use crate::cmd::support::resolve;
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List an organization's teams
    List(ListArgs),
    /// Show one team, with its units and permission
    View(TeamArgs),
    /// Create a team
    Create(CreateArgs),
    /// Change a team
    Edit(EditArgs),
    /// Delete a team
    Delete(DeleteArgs),
    /// Team members
    #[command(subcommand)]
    Member(MemberCmd),
    /// Repositories a team can reach
    #[command(subcommand)]
    Repo(RepoCmd),
}

#[derive(Debug, Subcommand)]
pub enum MemberCmd {
    /// List a team's members
    List(TeamArgs),
    /// Add a user to a team (which also makes them an organization member)
    Add(MemberArgs),
    /// Remove a user from a team
    Remove(MemberArgs),
}

#[derive(Debug, Subcommand)]
pub enum RepoCmd {
    /// List the repositories a team can reach
    List(TeamArgs),
    /// Give a team access to a repository
    Add(TeamRepoArgs),
    /// Take a team's access to a repository away
    Remove(TeamRepoArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// Only teams matching this text
    #[arg(value_name = "QUERY")]
    pub query: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct TeamArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's name
    #[arg(value_name = "TEAM")]
    pub team: String,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's name
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// What members may do in the team's repositories
    #[arg(long, value_name = "LEVEL", value_parser = known_enum::<PermissionLevel>())]
    pub permission: Option<PermissionLevel>,
    /// A unit and its level, e.g. `repo.code=write`, or a bare `repo.code` at --permission's
    /// level; repeatable. The units are repo.code, repo.issues, repo.ext_issues, repo.pulls,
    /// repo.releases, repo.wiki, repo.ext_wiki, repo.projects, repo.packages and repo.actions
    #[arg(long = "unit", value_name = "UNIT[=LEVEL]")]
    pub units: Vec<UnitGrant>,
    /// Give the team every repository in the organization, including future ones
    #[arg(long = "all-repositories")]
    pub all_repositories: bool,
    /// Let members create repositories in the organization
    #[arg(long = "can-create-repos")]
    pub can_create_repos: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's current name
    #[arg(value_name = "TEAM")]
    pub team: String,
    /// Rename the team
    // Forgejo keeps the old name when it is sent an empty one, and answers success.
    #[arg(long, value_name = "NAME", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub name: Option<String>,
    /// Description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// What members may do in the team's repositories: the new level of every unit the team
    /// reaches, or, beside --unit, only of the units named without a level
    #[arg(long, value_name = "LEVEL", value_parser = known_enum::<PermissionLevel>())]
    pub permission: Option<PermissionLevel>,
    /// Change one unit's level, e.g. `--unit repo.code=write` or `--unit repo.wiki=none`; the
    /// units you do not name keep theirs. A bare `--unit repo.code` takes --permission's level.
    /// The units are repo.code, repo.issues, repo.ext_issues, repo.pulls, repo.releases,
    /// repo.wiki, repo.ext_wiki, repo.projects, repo.packages and repo.actions
    #[arg(long = "unit", value_name = "UNIT[=LEVEL]")]
    pub units: Vec<UnitGrant>,
    /// Give the team every repository in the organization
    #[arg(long = "all-repositories", overrides_with = "no_all_repositories")]
    pub all_repositories: bool,
    /// Stop giving the team repositories created from now on. It keeps every one it has: take each
    /// away with `fjo team repo remove`
    #[arg(long = "no-all-repositories", overrides_with = "all_repositories")]
    pub no_all_repositories: bool,
    /// Let members create repositories in the organization
    #[arg(long = "can-create-repos", overrides_with = "no_can_create_repos")]
    pub can_create_repos: bool,
    /// Stop members creating repositories in the organization
    #[arg(long = "no-can-create-repos", overrides_with = "can_create_repos")]
    pub no_can_create_repos: bool,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's name
    #[arg(value_name = "TEAM")]
    pub team: String,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct MemberArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's name
    #[arg(value_name = "TEAM")]
    pub team: String,
    /// The user
    #[arg(value_name = "USER")]
    pub user: UserArg,
}

#[derive(Debug, ClapArgs)]
pub struct TeamRepoArgs {
    /// The organization
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The team's name
    #[arg(value_name = "TEAM")]
    pub team: String,
    /// The repository, as `name` or `owner/name`
    #[arg(value_name = "REPO")]
    pub repo: RepoArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    if let Cmd::Create(a) = &args.command {
        new_units(a)?;
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let reach = support::Reach::of(globals);
        match &args.command {
            Cmd::List(a) => list(emit, globals, &api, a).await,
            Cmd::View(a) => view(emit, &api, a).await,
            Cmd::Create(a) => create(rt, emit, &api, a).await,
            Cmd::Edit(a) => edit(emit, &api, a, &reach).await,
            Cmd::Delete(a) => delete(rt, &api, a, &reach).await,
            Cmd::Member(MemberCmd::List(a)) => member_list(emit, globals, &api, a).await,
            Cmd::Member(MemberCmd::Add(a)) => member_change(rt, &api, a, true).await,
            Cmd::Member(MemberCmd::Remove(a)) => member_change(rt, &api, a, false).await,
            Cmd::Repo(RepoCmd::List(a)) => repo_list(emit, globals, &api, a).await,
            Cmd::Repo(RepoCmd::Add(a)) => repo_change(rt, &api, a, true, &reach).await,
            Cmd::Repo(RepoCmd::Remove(a)) => repo_change(rt, &api, a, false, &reach).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("orgListTeams"),
        Cmd::View(_) | Cmd::Create(_) | Cmd::Edit(_) => FieldTable::Op("orgGetTeam"),
        Cmd::Member(MemberCmd::List(_)) => FieldTable::Op("orgListTeamMembers"),
        Cmd::Repo(RepoCmd::List(_)) => FieldTable::Op("orgListTeamRepos"),
        Cmd::Delete(_)
        | Cmd::Member(MemberCmd::Add(_) | MemberCmd::Remove(_))
        | Cmd::Repo(RepoCmd::Add(_) | RepoCmd::Remove(_)) => FieldTable::REPORTS,
    }
}

// -------------------------------------------------------------------------- name → id, once

// ------------------------------------------------------------------------------------- list

async fn list(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &ListArgs) -> Result<()> {
    let window = support::Window::new(globals);
    // `teamSearch` is the only way to filter server-side, and it wraps its results in an envelope;
    // the plain listing is used otherwise so that no query means no envelope to unwrap.
    let teams: Vec<Team> = match &args.query {
        Some(q) => {
            let search = async |page, limit| {
                let query = query::TeamSearchQuery {
                    q: Some(q.clone()),
                    include_desc: Some(true),
                    page: Some(page),
                    limit,
                };
                Ok((api.team().search(&args.org, &query).await?.data, None))
            };
            window.pages(api.client(), search).await?.0
        }
        None => {
            let q = query::OrgListTeamsQuery::default();
            window.drain(api.org().list_teams(&args.org, &q)).await?
        }
    };

    let shown = Shown::truncated("teams").window(window);
    emit.list_value(support::to_value(&teams)?, teams.len(), shown, |t| {
        t.headers(["ID", "NAME", "PERMISSION", "UNITS", "ALL REPOS", "DESCRIPTION"]);
        for team in &teams {
            t.row([
                team.id.to_string(),
                team.name.clone(),
                team.permission.as_str().to_owned(),
                unit_names(team),
                support::render::yes_no(team.includes_all_repositories, YesNo::YesBlank).to_owned(),
                team.description.clone(),
            ]);
        }
    })
}

async fn view(emit: &mut Emit, api: &Api, args: &TeamArgs) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
    detail(emit, &team)
}

fn detail(emit: &mut Emit, team: &Team) -> Result<()> {
    let mut rows = vec![
        ("name".to_owned(), team.name.clone()),
        ("id".to_owned(), team.id.to_string()),
        ("description".to_owned(), team.description.clone()),
        ("permission".to_owned(), team.permission.as_str().to_owned()),
        ("units".to_owned(), unit_names(team)),
        (
            "all repositories".to_owned(),
            support::render::yes_no(team.includes_all_repositories, YesNo::YesNo).to_owned(),
        ),
        (
            "can create repos".to_owned(),
            support::render::yes_no(team.can_create_org_repo, YesNo::YesNo).to_owned(),
        ),
    ];
    // The per-unit access map is the part people actually need when debugging permissions; the
    // `units` row above names only the units the team can reach.
    for (unit, access) in &team.units_map {
        rows.push((format!("unit {unit}"), access.clone()));
    }
    emit.detail(support::to_value(&team)?, rows)
}

// ----------------------------------------------------------------------------- create / edit

/// The units of a new team; `None` for one with admin access, which covers them all.
fn new_units(args: &CreateArgs) -> Result<Option<BTreeMap<String, String>>> {
    let admin = args.permission.as_ref().is_some_and(|p| p.as_str() == "admin");
    if !args.units.is_empty() {
        let default = unit_level(args.permission.as_ref())?;
        return merge_units(&BTreeMap::new(), &args.units, default).map(Some);
    }
    if admin {
        return Ok(None);
    }
    // Forgejo answers a team with neither with a 500.
    Err(support::usage(
        "a team needs a unit it can reach: name each with --unit, as in --unit code=write \
         --unit issues=read, or pass --permission admin for all of them",
    ))
}

async fn create(rt: &Runtime, emit: &mut Emit, api: &Api, args: &CreateArgs) -> Result<()> {
    let body = CreateTeamOption {
        name: args.name.clone(),
        description: args.description.clone(),
        permission: args.permission.clone(),
        includes_all_repositories: Some(args.all_repositories),
        can_create_org_repo: Some(args.can_create_repos),
        units_map: new_units(args)?,
        ..Default::default()
    };
    let team = api.org().create_team(&args.org, &body).await?;
    support::note(
        rt.term(),
        &format!("created the team {} (id {}) in {}", team.name, team.id, args.org),
    );
    detail(emit, &team)
}

async fn edit(
    emit: &mut Emit,
    api: &Api,
    args: &EditArgs,
    reach: &support::Reach<'_>,
) -> Result<()> {
    let current = resolve::team(api, &args.org, &args.team).await?;
    if is_owners(&current) && narrows(args, &current) {
        return Err(owners_refusal(reach, &args.org, &current));
    }
    let keeps = keeps_repositories(args, &current, reach);
    let before = current.units_map.clone();
    let team = api.org().edit_team(current.id.get(), &merge_edit(args, current)?).await?;
    for change in level_changes(&before, &team.units_map) {
        support::warn(&change);
    }
    if let Some(keeps) = keeps {
        support::warn(&keeps);
    }
    detail(emit, &team)
}

/// What an edit that ends a team's access to every repository leaves it with: Forgejo only stops
/// adding the new ones, and takes none away.
fn keeps_repositories(
    args: &EditArgs,
    current: &Team,
    reach: &support::Reach<'_>,
) -> Option<String> {
    let ends = args.no_all_repositories && current.includes_all_repositories;
    let name = args.name.as_ref().unwrap_or(&current.name);
    let on = |verb: &str| reach.command(verb).operand(&args.org).operand(name);
    ends.then(|| {
        format!(
            "{name} still reaches every repository it had: see them with `{}`, and take one away \
             with `{}`",
            on("team repo list"),
            on("team repo remove").operand("REPO"),
        )
    })
}

/// `repo.wiki: read -> write` for each unit whose level is not what it was, in name order: a level
/// is access, and an edit may change more units than were named.
fn level_changes(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<String> {
    let level = |map: &BTreeMap<String, String>, unit: &str| {
        map.get(unit).map_or_else(|| UnitLevel::None.as_str().to_owned(), Clone::clone)
    };
    let units: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    units
        .into_iter()
        .map(|unit| (unit, level(before, unit), level(after, unit)))
        .filter(|(_, old, new)| old != new)
        .map(|(unit, old, new)| format!("{unit}: {old} -> {new}"))
        .collect()
}

/// The named changes on top of the team as it is.
///
/// Note `units`: an empty `--unit` list means "leave them alone", not "remove them all". Removing
/// every unit from a team makes its repositories invisible to its members, which is not something
/// to do by omission; named units are merged over the current map ([`merge_units`]).
///
/// The units go out as `units_map` only (see the module docs), and the server derives a
/// below-admin level from the map whenever one is present, so `--permission` alone is applied by
/// re-levelling the units the team can already reach ([`relevel`]). Beside `--unit` it re-levels
/// none of them, except on a team that had admin access: its units are all at `admin`, which is no
/// level of a unit, so the ones not named go to the new one.
fn merge_edit(args: &EditArgs, current: Team) -> Result<EditTeamOption> {
    let team_level = Some(&current.permission)
        .filter(|p| **p != TeamPermission::None)
        .map(TeamPermission::as_str);
    let level = args.permission.as_ref().map(PermissionLevel::as_str).or(team_level);
    let was_admin = current.permission == TeamPermission::Admin;
    if args.permission.is_some()
        && !was_admin
        && !args.units.is_empty()
        && args.units.iter().all(|g| g.level.is_some())
        && level != Some("admin")
    {
        return Err(support::usage(
            "beside --unit, --permission is the level of the units named without one, and each \
             --unit here has its own; leave --permission out, or change every unit with \
             --permission alone",
        ));
    }
    let relevelled = match args.permission.as_ref().map(PermissionLevel::as_str) {
        Some(new) if !current.units_map.is_empty() && (args.units.is_empty() || was_admin) => {
            Some(relevel(&current.units_map, new))
        }
        Some(_) | None => None,
    };
    // Forgejo works the level out from the units, so with none to give it to it stays as it was.
    let reaches = |map: &BTreeMap<String, String>| map.values().any(|level| level != "none");
    if args.permission.as_ref().is_some_and(|p| p.as_str() != "admin")
        && args.units.is_empty()
        && !reaches(&current.units_map)
    {
        return Err(support::usage(format!(
            "team {} reaches no unit, so --permission changes nothing on its own; name the units \
             too, as in --unit code",
            current.name
        )));
    }
    let units_map = if !args.units.is_empty() {
        let default = edit_unit_default(args, level, &current.name)?;
        let base = relevelled.as_ref().unwrap_or(&current.units_map);
        Some(merge_units(base, &args.units, default)?)
    } else if current.units_map.is_empty() {
        None
    } else {
        Some(relevelled.unwrap_or(current.units_map))
    };
    Ok(EditTeamOption {
        name: args.name.clone().unwrap_or(current.name),
        description: Some(args.description.clone().unwrap_or(current.description)),
        // Always sent, `none` included: Forgejo applies `includes_all_repositories` only when a
        // permission is in the body, so leaving it out made `--all-repositories` a silent no-op
        // on a team whose units are all `none`. With a map present, Forgejo recomputes a
        // below-admin level from the map anyway.
        permission: Some(PermissionLevel::from(level.unwrap_or("none"))),
        includes_all_repositories: Some(
            Switch::from_flags(args.all_repositories, args.no_all_repositories)
                .get()
                .unwrap_or(current.includes_all_repositories),
        ),
        can_create_org_repo: Some(
            Switch::from_flags(args.can_create_repos, args.no_can_create_repos)
                .get()
                .unwrap_or(current.can_create_org_repo),
        ),
        units_map,
        ..Default::default()
    })
}

/// The level a bare `--unit` on `team edit` takes: the level being set (`level`, the new
/// `--permission` or else the team's own). Units beside admin access are refused, in the terms of
/// whichever set it: `--permission admin`, or the team (Forgejo ignores units on an admin team). The
/// level is read only when some grant names none, so explicit `UNIT=LEVEL` grants never depend
/// on it.
fn edit_unit_default(
    args: &EditArgs,
    level: Option<&str>,
    team: &str,
) -> Result<Option<UnitLevel>> {
    if args.permission.is_none() && level == Some("admin") {
        return Err(support::usage(format!(
            "team {} has admin access, which covers every unit; pass --permission read or \
             --permission write to set units one by one",
            team
        )));
    }
    if args.units.iter().all(|g| g.level.is_some()) && level != Some("admin") {
        return Ok(None);
    }
    unit_level(level.map(PermissionLevel::from).as_ref())
}

/// The level a bare `--unit` takes from `permission`: `read` or `write`, or none (which
/// [`merge_units`] refuses for a bare grant). `admin` covers every unit, so units beside it are
/// refused.
fn unit_level(permission: Option<&PermissionLevel>) -> Result<Option<UnitLevel>> {
    // The level's own word: `PermissionLevel` is an open enum that may grow.
    match permission.map(PermissionLevel::as_str) {
        None => Ok(None),
        Some("admin") => Err(support::usage(
            "admin access covers every unit, so it takes no --unit; give --permission read or \
             write to set units one by one",
        )),
        Some(word) => {
            word.parse().map(Some).map_err(|r: crate::args::Refusal| support::usage(r.to_string()))
        }
    }
}

/// The organization's owners team: Forgejo marks it, and only it, with permission `owner`.
fn is_owners(team: &Team) -> bool {
    team.permission == TeamPermission::Owner
}

/// Whether an edit changes anything on the owners team beyond its description.
fn narrows(args: &EditArgs, current: &Team) -> bool {
    args.name.as_deref().is_some_and(|n| n != current.name)
        || args.permission.is_some()
        || !args.units.is_empty()
        || args.all_repositories
        || args.no_all_repositories
        || args.can_create_repos
        || args.no_can_create_repos
}

/// The refusal for narrowing, renaming or deleting the owners team, before any write.
fn owners_refusal(reach: &support::Reach<'_>, org: &str, team: &Team) -> forgejo_core::Error {
    support::usage(format!(
        "{} is the owners team of {org}: it always has full access to every repository, and it \
         cannot be renamed or deleted (only its description can change). Create another team for \
         narrower access: `{}`",
        team.name,
        reach.command("team create").operand(org).operand("NAME").flag("--unit code=read"),
    ))
}

/// The units a team can reach, for display: those whose level in `units_map` is not `none`.
fn unit_names(team: &Team) -> String {
    let reachable = team.units_map.iter().filter(|(_, access)| *access != "none");
    reachable.map(|(unit, _)| unit.as_str()).collect::<Vec<_>>().join(", ")
}

async fn delete(
    rt: &Runtime,
    api: &Api,
    args: &DeleteArgs,
    reach: &support::Reach<'_>,
) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
    if is_owners(&team) {
        return Err(owners_refusal(reach, &args.org, &team));
    }
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!(
            "delete the team {} (id {}) from {}",
            team.name, team.id, args.org
        )),
    )?;
    api.org().delete_team(team.id.get()).await?;
    support::note(rt.term(), &format!("deleted the team {}", team.name));
    Ok(())
}

// ----------------------------------------------------------------------------------- members

async fn member_list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &TeamArgs,
) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
    let window = support::Window::new(globals);
    let q = query::OrgListTeamMembersQuery::default();
    let members: Vec<User> = window.drain(api.org().list_team_members(team.id.get(), &q)).await?;

    let shown = Shown::truncated("members").window(window);
    emit.list_value(support::to_value(&members)?, members.len(), shown, |t| {
        t.headers(["LOGIN", "NAME", "EMAIL"]);
        for u in &members {
            t.row([u.login.clone(), u.full_name.clone(), u.email.clone()]);
        }
    })
}

async fn member_change(rt: &Runtime, api: &Api, args: &MemberArgs, add: bool) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
    let user = args.user.resolve(api).await?;
    if add {
        api.org().add_team_member(team.id.get(), &user).await?;
        support::note(rt.term(), &format!("added {user} to {}", team.name));
    } else {
        if let Err(e) = api.org().list_team_member(team.id.get(), &user).await {
            support::absent(e, async || api.user().get(&user).await.map(drop)).await?;
            support::warn(&format!("{user} is not in {}; nothing to remove", team.name));
            return Ok(());
        }
        api.org().remove_team_member(team.id.get(), &user).await?;
        support::note(rt.term(), &format!("removed {user} from {}", team.name));
    }
    Ok(())
}

// ------------------------------------------------------------------------------ repositories

async fn repo_list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &TeamArgs,
) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
    let window = support::Window::new(globals);
    let q = query::OrgListTeamReposQuery::default();
    let repos: Vec<forgejo_model::Repository> =
        window.drain(api.org().list_team_repos(team.id.get(), &q)).await?;

    let shown = Shown::truncated("repositories").window(window);
    emit.list_value(support::to_value(&repos)?, repos.len(), shown, |t| {
        t.headers(["NAME", "VISIBILITY", "DESCRIPTION"]);
        for r in &repos {
            t.row([
                r.full_name.clone(),
                if r.private { "private".to_owned() } else { "public".to_owned() },
                r.description.clone(),
            ]);
        }
    })
}

async fn repo_change(
    rt: &Runtime,
    api: &Api,
    args: &TeamRepoArgs,
    add: bool,
    reach: &support::Reach<'_>,
) -> Result<()> {
    // `PUT /teams/{id}/repos/{org}/{repo}` names the owner separately, and a team can only reach
    // repositories of its *own* organization — so a bare `name` is completed with the org, and an
    // `owner/name` that disagrees is a mistake worth catching here rather than as a 404. Checked
    // before the team is looked up, since it needs nothing but the command line.
    let slug = args.repo.complete(rt.host(), api, DefaultOwner::Owner(&args.org)).await?;
    in_org(&slug, &args.repo, &args.org)?;
    let (owner, name) = (slug.owner, slug.name);
    let team = resolve::team(api, &args.org, &args.team).await?;
    if !add && is_owners(&team) {
        return Err(owners_refusal(reach, &args.org, &team));
    }
    if add {
        api.org().add_team_repository(team.id.get(), &owner, &name).await?;
        support::note(rt.term(), &format!("gave {} access to {}/{}", team.name, owner, name));
    } else {
        if team.includes_all_repositories {
            return Err(support::usage(format!(
                "{} has every repository of {owner}, so {name} cannot be taken from it; end that \
                 with `{}`, then remove the repositories it is not to reach",
                team.name,
                reach
                    .command("team edit")
                    .operand(&args.org)
                    .operand(&team.name)
                    .flag("--no-all-repositories"),
            )));
        }
        if let Err(e) = api.org().list_team_repo(team.id.get(), &owner, &name).await {
            support::absent(e, async || api.repo().get(&owner, &name).await.map(drop)).await?;
            support::warn(&format!(
                "{} has no access to {owner}/{name}; nothing to remove",
                team.name
            ));
            return Ok(());
        }
        api.org().remove_team_repository(team.id.get(), &owner, &name).await?;
        support::note(rt.term(), &format!("removed {}'s access to {}/{}", team.name, owner, name));
    }
    Ok(())
}

/// Refuse a repository from outside the organization: a team can only be given its own.
fn in_org(slug: &RepoSlug, given: &RepoArg, org: &str) -> Result<()> {
    if same_name_ci(&slug.owner, org) {
        return Ok(());
    }
    Err(support::usage(format!(
        "{given} belongs to {}, but a team can only be given access to its own \
         organization's repositories ({org})",
        slug.owner
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::ids::TeamId;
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

    const TEAMS: &str = r#"[{"id":1,"name":"Owners","permission":"owner"},
                            {"id":7,"name":"Dev","permission":"write","units":["repo.code"]}]"#;

    /// A fake that answers page 1 with the two teams and every later page with `[]`.
    ///
    /// `on_fn` keyed on `?page`, not a canned reply: a canned reply ignores the query and
    /// re-serves a full page for ever. With no `Link` header, no `x-total-count`, no empty page
    /// and no short page, not one of the paginator's termination rules can fire, so
    /// [`resolve::teams`] walks until its cap of 1000 items — about 500 round trips through the fake,
    /// yielding 500 duplicate copies of every team. The name lookups below still found the right
    /// team, so the bug was invisible; it is the same shape as the one `admin cron` was fixed
    /// for.
    ///
    /// Answering off the **query** rather than off a call counter is the point. `on_sequence`
    /// would hand `[]` to the second request whatever it asked for, so a client that forgot to
    /// increment `page` — the bug that spins for ever against a real server — would still pass
    /// here. A real server decides from the request it was given, and so does this one.
    fn teams_fake() -> Arc<FakeTransport> {
        Arc::new(FakeTransport::new().on_fn(
            "GET".parse().unwrap(),
            "/api/v1/orgs/acme/teams",
            |call| testing::paged(call, TEAMS),
        ))
    }

    /// The reason this group exists: users type names, the API takes ids.
    #[tokio::test]
    async fn a_team_name_resolves_to_its_id() {
        let api = api_for(teams_fake());
        assert_eq!(resolve::team(&api, "acme", "Dev").await.unwrap().id, TeamId::new(7));
        // Forgejo's names are display-cased and people type lower case.
        assert_eq!(resolve::team(&api, "acme", "dev").await.unwrap().id, TeamId::new(7));
    }

    /// Bug this prevents: a mistyped team name producing a 404 from `/teams/0/members/x` — or
    /// worse, silently acting on whichever team happened to be first.
    #[tokio::test]
    async fn an_unknown_team_is_a_not_found_naming_the_org() {
        let e = resolve::team(&api_for(teams_fake()), "acme", "Ops").await.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(e.to_string().contains("Ops"), "{e}");
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(text.contains("Ops in acme"), "{text}");
        // An organization is not a repository, and must not be reported as one.
        assert!(!text.contains("repository:"), "{text}");
    }

    /// Bug this prevents — the expensive one: `team edit --description x` renaming the team to the
    /// empty string, clearing its units and dropping its permission, because `EditTeamOption` has
    /// no way to say "unchanged".
    #[test]
    fn edit_preserves_the_name_units_and_permission_it_was_not_given() {
        let current = Team {
            id: TeamId::new(7),
            name: "Dev".into(),
            description: "old".into(),
            permission: "write".into(),
            units_map: units_at(&["repo.code", "repo.issues"], "write"),
            includes_all_repositories: true,
            can_create_org_repo: true,
            ..Default::default()
        };
        let args = EditArgs {
            org: "acme".into(),
            team: "Dev".into(),
            name: None,
            description: Some("new".into()),
            permission: None,
            units: vec![],
            all_repositories: false,
            no_all_repositories: false,
            can_create_repos: false,
            no_can_create_repos: false,
        };
        let body = merge_edit(&args, current.clone()).unwrap();
        assert_eq!(body.name, "Dev", "an omitted --name must not rename the team to \"\"");
        assert_eq!(body.description.as_deref(), Some("new"));
        assert_eq!(body.permission, Some(PermissionLevel::Write));
        assert_eq!(body.units_map.as_ref(), Some(&current.units_map));
        assert_eq!(body.includes_all_repositories, Some(true), "an omitted flag is not `false`");
        // And the explicit negative form does change it.
        let args = EditArgs { no_all_repositories: true, ..args };
        assert_eq!(
            merge_edit(&args, current.clone()).unwrap().includes_all_repositories,
            Some(false)
        );
    }

    /// Bug this prevents: `team edit --unit` and `--permission` doing nothing on a non-admin
    /// team. Forgejo uses the map whenever a body carries one, ignoring the `units` list beside it,
    /// and derives a below-admin level from the map, ignoring the requested one. The command used
    /// to send the team's current map back on every edit, so both flags were thrown away.
    #[test]
    fn edit_sends_units_only_as_a_map_and_the_map_carries_the_change() {
        let current = Team {
            name: "Dev".into(),
            permission: "write".into(),
            units_map: BTreeMap::from([
                ("repo.code".to_owned(), "write".to_owned()),
                ("repo.wiki".to_owned(), "none".to_owned()),
            ]),
            ..Default::default()
        };
        let args = EditArgs {
            org: "acme".into(),
            team: "Dev".into(),
            name: None,
            description: None,
            permission: None,
            units: vec![],
            all_repositories: false,
            no_all_repositories: false,
            can_create_repos: false,
            no_can_create_repos: false,
        };
        let wire = serde_json::to_value(merge_edit(&args, current.clone()).unwrap()).unwrap();
        assert!(wire.get("units").is_none(), "the deprecated list rode along: {wire}");

        // --permission re-levels the reachable units and leaves the excluded one excluded.
        let relevel = EditArgs { permission: Some(PermissionLevel::Read), ..args };
        let body = merge_edit(&relevel, current.clone()).unwrap();
        let map = body.units_map.unwrap();
        assert_eq!(map["repo.code"], "read", "the requested level did not reach the map");
        assert_eq!(map["repo.wiki"], "none", "a level change granted access");

        // Beside --unit it is the level of the unit named without one, and of nothing else.
        let named = EditArgs {
            permission: Some(PermissionLevel::Read),
            units: vec![grant("repo.issues")],
            ..relevel
        };
        let body = merge_edit(&named, current.clone()).unwrap();
        let mut want = units_at(&["repo.issues"], "read");
        want.insert("repo.code".to_owned(), "write".to_owned());
        want.insert("repo.wiki".to_owned(), "none".to_owned());
        assert_eq!(body.units_map, Some(want));
        assert_eq!(body.permission, Some(PermissionLevel::Read));
    }

    /// Bug this prevents: `team edit --unit repo.wiki --permission write` raising every other unit
    /// of the team to `write` too.
    #[test]
    fn a_level_beside_a_unit_is_that_units_and_raises_no_other() {
        let args = edit_args(|a| {
            a.permission = Some(PermissionLevel::Write);
            a.units = vec![grant("wiki"), grant("issues=none")];
        });
        let units = merge_edit(&args, dev()).unwrap().units_map.unwrap();
        assert_eq!(units["repo.wiki"], "write");
        assert_eq!(units["repo.issues"], "none");
        assert_eq!(units["repo.code"], "read", "a unit nobody named was raised");

        // With a level on every unit it would say nothing, which is refused rather than ignored.
        let idle = edit_args(|a| {
            a.permission = Some(PermissionLevel::Write);
            a.units = vec![grant("wiki=read")];
        });
        let e = merge_edit(&idle, dev()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("leave --permission out"), "{e}");

        // An admin team's units are all at `admin`, so the ones not named need the new level.
        let all_admin = Team {
            permission: "admin".into(),
            units_map: units_at(&["repo.code", "repo.wiki"], "admin"),
            ..dev()
        };
        let down = edit_args(|a| {
            a.permission = Some(PermissionLevel::Read);
            a.units = vec![grant("wiki=write")];
        });
        let units = merge_edit(&down, all_admin).unwrap().units_map.unwrap();
        assert_eq!((&*units["repo.code"], &*units["repo.wiki"]), ("read", "write"));
    }

    /// Bug this prevents: `--no-all-repositories` read as taking the repositories away, on a team
    /// that still reaches all of them.
    #[test]
    fn ending_all_repositories_says_the_team_keeps_them() {
        let globals = GlobalOpts { host: Some("forge.test".into()), ..Default::default() };
        let reach = support::Reach::of(&globals);
        let all = || Team { includes_all_repositories: true, ..dev() };
        let ends = edit_args(|a| {
            a.no_all_repositories = true;
            a.name = Some("Core".into());
        });
        let said = keeps_repositories(&ends, &all(), &reach).unwrap();
        assert!(said.contains("Core still reaches every repository"), "{said}");
        assert!(said.contains("`fjo team repo remove acme Core REPO --host forge.test`"), "{said}");
        assert_eq!(keeps_repositories(&ends, &dev(), &reach), None, "it had no such access");
        assert_eq!(keeps_repositories(&edit_args(|_| {}), &all(), &reach), None);
    }

    #[test]
    fn each_unit_whose_level_changed_is_named_with_both_levels() {
        let mut after = units_at(&["repo.code", "repo.wiki"], "write");
        after.insert("repo.issues".to_owned(), "read".to_owned());
        assert_eq!(
            level_changes(&units_at(&["repo.code", "repo.issues", "repo.pulls"], "read"), &after),
            ["repo.code: read -> write", "repo.pulls: read -> none", "repo.wiki: none -> write"]
        );
        assert!(level_changes(&after, &after.clone()).is_empty());
    }

    /// `--unit` takes the team's own level when no `--permission` is given, and is refused when
    /// there is no level to take: Forgejo reports `none` when every unit of a team is `none`.
    /// Such a team still gets a `permission` in the body, because Forgejo applies
    /// `includes_all_repositories` only when one is present.
    #[test]
    fn unit_without_a_level_anywhere_is_a_usage_error() {
        let current = Team { name: "Dev".into(), permission: "none".into(), ..Default::default() };
        let bare = edit_args(|a| a.units = vec![grant("repo.issues")]);
        assert_eq!(merge_edit(&bare, current.clone()).unwrap_err().exit_code(), 2);
        let all = edit_args(|a| a.all_repositories = true);
        let wire = serde_json::to_value(merge_edit(&all, current).unwrap()).unwrap();
        assert_eq!(wire["permission"], "none", "{wire}");
        assert_eq!(wire["includes_all_repositories"], true, "{wire}");
    }

    /// Bug this prevents: `--unit issue` (for `repo.issues`) exiting 0 and leaving the team
    /// with a nameless unit, because Forgejo stores an unknown key instead of refusing it.
    #[test]
    fn an_unknown_unit_is_refused_before_any_request() {
        use clap::Parser;
        #[derive(Parser)]
        struct H {
            #[command(subcommand)]
            command: Cmd,
        }
        let parse = |argv: &[&str]| H::try_parse_from(argv.iter().copied());
        assert!(
            parse(&["t", "create", "acme", "Dev", "--permission", "read", "--unit", "issue"])
                .is_err()
        );
        assert!(parse(&["t", "edit", "acme", "Dev", "--unit", "repo.issue"]).is_err());
        assert!(parse(&["t", "edit", "acme", "Dev", "--name", ""]).is_err(), "an empty name");
        assert!(
            parse(&["t", "create", "acme", "Dev", "--permission", "read", "--unit", "repo.issues"])
                .is_ok()
        );
    }

    fn grant(s: &str) -> UnitGrant {
        s.parse().unwrap()
    }

    /// Every named unit at one access level, for fixtures.
    fn units_at(units: &[&str], level: &str) -> BTreeMap<String, String> {
        units.iter().map(|u| ((*u).to_owned(), level.to_owned())).collect()
    }

    fn edit_args(f: impl FnOnce(&mut EditArgs)) -> EditArgs {
        let mut args = EditArgs {
            org: "acme".into(),
            team: "Dev".into(),
            name: None,
            description: None,
            permission: None,
            units: vec![],
            all_repositories: false,
            no_all_repositories: false,
            can_create_repos: false,
            no_can_create_repos: false,
        };
        f(&mut args);
        args
    }

    fn dev() -> Team {
        Team {
            id: TeamId::new(7),
            name: "Dev".into(),
            permission: "none".into(),
            units_map: units_at(&["repo.code", "repo.issues"], "read"),
            can_create_org_repo: true,
            ..Default::default()
        }
    }

    /// `--unit` changes the units it names and leaves the others at their level, where it
    /// used to replace the whole set and silently take every other unit away.
    #[test]
    fn edit_merges_named_units_over_the_current_map() {
        let args = edit_args(|a| a.units = vec![grant("repo.code=write")]);
        let body = merge_edit(&args, dev()).unwrap();
        let wire = serde_json::to_value(&body).unwrap();
        assert!(wire.get("units").is_none(), "the deprecated list rode along: {wire}");
        let units = body.units_map.unwrap();
        assert_eq!(units["repo.code"], "write");
        assert_eq!(units["repo.issues"], "read", "an unnamed unit lost its level");
    }

    #[test]
    fn none_removes_a_unit() {
        let args = edit_args(|a| a.units = vec![grant("issues=none")]);
        let units = merge_edit(&args, dev()).unwrap().units_map.unwrap();
        assert_eq!(units["repo.issues"], "none");
        assert_eq!(units["repo.code"], "read");
    }

    #[test]
    fn can_create_repos_toggle_on_edit() {
        let off = edit_args(|a| a.no_can_create_repos = true);
        assert_eq!(merge_edit(&off, dev()).unwrap().can_create_org_repo, Some(false));
        let untouched = edit_args(|_| {});
        assert_eq!(merge_edit(&untouched, dev()).unwrap().can_create_org_repo, Some(true));
    }

    /// `admin` covers every unit; units beside it would be ignored by Forgejo, so they are refused.
    #[test]
    fn units_beside_admin_are_refused() {
        let args = edit_args(|a| {
            a.permission = Some(PermissionLevel::Admin);
            a.units = vec![grant("code")];
        });
        assert_eq!(merge_edit(&args, dev()).unwrap_err().exit_code(), 2);
    }

    /// A team that has admin access already: units named with no `--permission` are refused in
    /// the team's terms (it is the team's level, not a flag, that covers every unit), and with
    /// `--permission write` beside them they are taken, levels given explicitly needing no
    /// default from the team at all.
    #[test]
    fn units_on_an_admin_team_name_its_access_and_the_way_out() {
        let admin_team = || Team { permission: "admin".into(), ..dev() };
        let args = edit_args(|a| a.units = vec![grant("code=write")]);
        let e = merge_edit(&args, admin_team()).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("team Dev has admin access"), "{said}");
        assert!(said.contains("--permission read"), "{said}");

        let args = edit_args(|a| {
            a.permission = Some(PermissionLevel::Write);
            a.units = vec![grant("code=write"), grant("issues=read")];
        });
        let units = merge_edit(&args, admin_team()).unwrap().units_map.unwrap();
        assert_eq!(units["repo.code"], "write");
        assert_eq!(units["repo.issues"], "read");
    }

    /// Bug this prevents: `team edit --permission write` exiting 0 on a team whose every unit is
    /// `none`: the level comes from the units, so nothing changed.
    #[test]
    fn a_level_for_a_team_that_reaches_nothing_is_refused() {
        let nothing = || Team { units_map: units_at(&["repo.code"], "none"), ..dev() };
        let level = |units| {
            edit_args(|a| {
                a.permission = Some(PermissionLevel::Write);
                a.units = units;
            })
        };
        let e = merge_edit(&level(vec![]), nothing()).unwrap_err();
        assert!(e.to_string().contains("--unit code"), "{e}");
        let named = merge_edit(&level(vec![grant("code")]), nothing()).unwrap();
        assert_eq!(named.units_map, Some(units_at(&["repo.code"], "write")));
        // `none` goes out all the same: without a permission in the body, Forgejo ignores
        // `includes_all_repositories`.
        let args = edit_args(|a| a.all_repositories = true);
        let wire = serde_json::to_value(merge_edit(&args, nothing()).unwrap()).unwrap();
        assert_eq!(wire["permission"], "none", "{wire}");
        assert_eq!(wire["includes_all_repositories"], true, "{wire}");
    }

    /// Bug this prevents: `team create acme Dev --permission read` answered with a 500 (`units
    /// permission should not be empty`), and `--unit issue` (a typo Forgejo stores as a nameless
    /// unit) exiting 0.
    #[test]
    fn a_new_team_needs_units_that_exist_and_nothing_is_sent_without() {
        let fake = Arc::new(testing::transport());
        for more in [&["--permission", "read"][..], &[], &["--unit", "code"]] {
            let argv = [&["team", "create", "acme", "Dev"], more].concat();
            let (result, _) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
            assert_eq!(result.unwrap_err().exit_code(), 2, "{more:?}");
        }
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        for (unit, known) in [("repo.issue", false), ("repo.issues", true), ("issues", true)] {
            let argv = ["fjo", "team", "edit", "acme", "Dev", "--permission=read", "--unit", unit];
            let parsed = crate::cli::command().try_get_matches_from(argv);
            assert_eq!(parsed.is_ok(), known, "{unit}");
        }
    }

    const OWNERS: &str =
        r#"[{"id":1,"name":"Owners","permission":"owner","includes_all_repositories":true}]"#;

    /// A change to the owners team's access, name or existence is refused before any write.
    #[test]
    fn owners_team_edit_of_permission_sends_nothing() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme/teams",
            testing::one_page(OWNERS),
        ));
        for argv in [
            &["team", "edit", "acme", "Owners", "--permission", "read"][..],
            &["team", "edit", "acme", "Owners", "--name", "Bosses"],
            &["team", "edit", "acme", "Owners", "--unit", "code=read"],
        ] {
            let (result, _) = testing::run_captured(argv, Arc::clone(&fake), testing::checkout);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("owners team"), "{e}");
        }
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());
    }

    /// The command the refusal suggests reaches the instance this one ran against.
    #[test]
    fn the_owners_refusal_suggests_a_command_on_the_same_host() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme/teams",
            testing::one_page(OWNERS),
        ));
        let (result, _) = testing::run_captured(
            &["team", "delete", "acme", "Owners", "--yes", "--host", "forge.test"],
            fake,
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert!(
            e.to_string()
                .contains("`fjo team create acme NAME --host forge.test --unit code=read`"),
            "{e}"
        );
    }

    #[test]
    fn owners_team_delete_is_refused() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme/teams",
            testing::one_page(OWNERS),
        );
        let fake = Arc::new(testing::on(fake, "PATCH", "/api/v1/teams/1", Canned::json(200, "{}")));
        let (result, _) = testing::run_captured(
            &["team", "delete", "acme", "Owners", "--yes"],
            Arc::clone(&fake),
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        let (result, _) = testing::run_captured(
            &["team", "repo", "remove", "acme", "Owners", "anvil"],
            Arc::clone(&fake),
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());

        // Its description is still the owners' to change.
        let (result, _) = testing::run_captured(
            &["team", "edit", "acme", "Owners", "-d", "the people in charge"],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.unwrap();
    }

    /// Bug this prevents: `removed ada from Dev`, exit 0, for somebody who was never in it, and
    /// the same for a repository: Forgejo answers 204 to both.
    #[test]
    fn only_what_a_team_has_is_removed_and_a_typo_is_not_found() {
        const TEAM: &str = r#"[{"id":7,"name":"Dev","permission":"write"}]"#;
        let member = ["team", "member", "remove", "acme", "Dev", "ada"];
        let repo = ["team", "repo", "remove", "acme", "Dev", "anvil"];
        for (argv, held, itself) in [
            (member, "/api/v1/teams/7/members/ada", "/api/v1/users/ada"),
            (repo, "/api/v1/teams/7/repos/acme/anvil", "/api/v1/repos/acme/anvil"),
        ] {
            let run = |has: bool, exists: bool| {
                let answer = |yes| match yes {
                    true => Canned::json(200, "{}"),
                    false => Canned::json(404, r#"{"message":"Not Found"}"#),
                };
                let page = testing::one_page(TEAM);
                let fake =
                    testing::on(testing::transport(), "GET", "/api/v1/orgs/acme/teams", page);
                let fake = testing::on(fake, "GET", held, answer(has));
                let fake = testing::on(fake, "GET", itself, answer(exists));
                let fake = Arc::new(testing::on(fake, "DELETE", held, Canned::new(204)));
                let (result, _) =
                    testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
                (result, testing::calls(&fake, "DELETE", held).len())
            };
            let (result, sent) = run(true, true);
            result.unwrap();
            assert_eq!(sent, 1, "{argv:?}");
            let (result, sent) = run(false, true);
            result.unwrap();
            assert_eq!(sent, 0, "{argv:?}: a removal of nothing was sent");
            let (result, sent) = run(false, false);
            assert_eq!(result.unwrap_err().exit_code(), 5, "{argv:?}");
            assert_eq!(sent, 0, "{argv:?}");
        }
    }

    /// Bug this prevents: `team repo remove` reporting a repository taken from a team that has
    /// every one, by a setting the removal does not touch.
    #[test]
    fn a_team_with_every_repository_cannot_lose_one() {
        const ALL: &str =
            r#"[{"id":7,"name":"Dev","permission":"write","includes_all_repositories":true}]"#;
        let page = testing::one_page(ALL);
        let fake =
            Arc::new(testing::on(testing::transport(), "GET", "/api/v1/orgs/acme/teams", page));
        let argv = ["team", "repo", "remove", "acme", "Dev", "anvil"];
        let (result, _) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("`fjo team edit acme Dev"), "{e}");
        assert!(e.to_string().contains("--no-all-repositories`"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());
    }

    /// `team repo add` completes a bare name with the organization, and refuses a name from a
    /// different owner — which the API would answer with a bare 404.
    #[test]
    fn a_team_repository_must_belong_to_the_teams_organization() {
        let check = |given: &str| {
            let given: RepoArg = given.parse().expect("a repository");
            // An owner on the command line is used as given, and a bare name takes the org's.
            let owner = given.owner().unwrap_or("acme");
            in_org(&RepoSlug::new(owner, given.name()), &given, "acme")
        };
        assert!(check("anvil").is_ok());
        assert!(check("ACME/anvil").is_ok());
        let e = check("other/anvil").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("its own"), "{e}");
    }

    /// Adding a member goes to `/teams/{id}/members/{user}` — the id, not the name.
    #[tokio::test]
    async fn adding_a_member_uses_the_resolved_id() {
        let fake = Arc::new(
            FakeTransport::new()
                .on_fn("GET".parse().unwrap(), "/api/v1/orgs/acme/teams", |call| {
                    testing::paged(call, r#"[{"id":7,"name":"Dev"}]"#)
                })
                .on("PUT".parse().unwrap(), "/api/v1/teams/7/members/ada", Canned::new(204)),
        );
        let api = api_for(fake.clone());
        let team = resolve::team(&api, "acme", "Dev").await.unwrap();
        api.org().add_team_member(team.id.get(), "ada").await.unwrap();
        assert_eq!(fake.calls().last().unwrap().path, "/api/v1/teams/7/members/ada");

        // And the walk terminates on the empty second page rather than running to its cap.
        // Against the static fixture this used to be ~1000 round trips serving 1000 copies of the
        // same team; the lookups still found it, which is why the waste was invisible.
        let listings = fake.calls().iter().filter(|c| c.path == "/api/v1/orgs/acme/teams").count();
        assert_eq!(listings, 2, "page 1, then the empty page that ends the collection");
    }

    #[test]
    fn team_list_output_goldens() {
        let teams = vec![
            Team {
                id: TeamId::new(1),
                name: "Owners".into(),
                permission: "owner".into(),
                units_map: units_at(&["repo.code"], "owner"),
                includes_all_repositories: true,
                description: "the org's owners".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::new(7),
                name: "Dev".into(),
                permission: "write".into(),
                units_map: units_at(&["repo.code", "repo.issues"], "write"),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("id,name,permission".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("orgListTeams"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&teams).unwrap(),
                        teams.len(),
                        Shown::truncated("teams"),
                        |t| {
                            t.headers([
                                "ID",
                                "NAME",
                                "PERMISSION",
                                "UNITS",
                                "ALL REPOS",
                                "DESCRIPTION",
                            ]);
                            for team in &teams {
                                t.row([
                                    team.id.to_string(),
                                    team.name.clone(),
                                    team.permission.as_str().to_owned(),
                                    unit_names(team),
                                    if team.includes_all_repositories {
                                        "yes".to_owned()
                                    } else {
                                        String::new()
                                    },
                                    team.description.clone(),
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

    const CORE: &str = r#"{"id":3,"name":"core","description":"Maintainers","permission":"write","includes_all_repositories":false,"can_create_org_repo":true,"units_map":{"repo.code":"write","repo.wiki":"none"}}"#;
    const MEMBERS: &str = r#"[{"id":1,"login":"ada","full_name":"Ada L","email":"ada@acme.test"}]"#;
    const REPOS: &str =
        r#"[{"id":9,"full_name":"acme/anvil","private":true,"description":"Heavy"}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/teams", t::one_page(&format!("[{CORE}]")));
        let fake = t::on(fake, "GET", "/api/v1/orgs/empty/teams", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/teams", Canned::json(201, CORE));
        let fake = t::on(fake, "PATCH", "/api/v1/teams/3", Canned::json(200, CORE));
        let fake = t::on(fake, "DELETE", "/api/v1/teams/3", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/teams/3/members", t::one_page(MEMBERS));
        let fake = t::on(fake, "PUT", "/api/v1/teams/3/members/ada", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/teams/3/repos", t::one_page(REPOS));

        let runs: [&[&str]; 18] = [
            &["team", "list", "acme"],
            &["team", "list", "acme", "--json", "id,name"],
            &["team", "list", "acme", "--jq", ".[].name"],
            &["team", "list", "acme", "--json"],
            &["team", "list", "empty"],
            &["team", "list", "empty", "--json", "id"],
            &["team", "view", "acme", "core"],
            &["team", "view", "acme", "core", "--json", "name,permission"],
            &["team", "create", "acme", "core", "--unit", "code=write", "--jq", ".id"],
            &["team", "edit", "acme", "core", "-d", "Maintainers"],
            &["team", "delete", "acme", "core", "--yes"],
            &["team", "delete", "acme", "core", "--yes", "--json", "id"],
            &["team", "member", "list", "acme", "core"],
            &["team", "member", "list", "acme", "core", "--json", "login"],
            &["team", "member", "add", "acme", "core", "ada"],
            &["team", "member", "add", "acme", "core", "ada", "--jq", "."],
            &["team", "repo", "list", "acme", "core"],
            &["team", "repo", "list", "acme", "core", "--jq", ".[].full_name"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
