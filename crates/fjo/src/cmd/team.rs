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
//! populated map, and this command used to send it back beside the list on every edit, which
//! silently threw away both `--unit` and `--permission`. So `--unit` is translated here: each
//! named unit gets the `--permission` level, which is what the server itself does with `units`,
//! and `--permission` alone re-levels the units the team can already reach.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{
    CreateTeamOption, EditTeamOption, PermissionLevel, Team, TeamPermission, User,
};
use std::collections::BTreeMap;

use crate::args::{DefaultOwner, RepoArg, UserArg, YesArg, known_enum};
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
    /// A unit the team can reach, e.g. `repo.code`; repeatable
    #[arg(long = "unit", value_name = "UNIT", value_parser = UNITS)]
    pub units: Vec<String>,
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
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// What members may do in the team's repositories
    #[arg(long, value_name = "LEVEL", value_parser = known_enum::<PermissionLevel>())]
    pub permission: Option<PermissionLevel>,
    /// Replace the team's units, e.g. `--unit repo.code --unit repo.issues`
    #[arg(long = "unit", value_name = "UNIT", value_parser = UNITS)]
    pub units: Vec<String>,
    /// Give the team every repository in the organization
    #[arg(long = "all-repositories", conflicts_with = "no_all_repositories")]
    pub all_repositories: bool,
    /// Stop giving the team every repository in the organization
    #[arg(long = "no-all-repositories")]
    pub no_all_repositories: bool,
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
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = Api::new(rt.client().clone());
        match &args.command {
            Cmd::List(a) => list(emit, globals, &api, a).await,
            Cmd::View(a) => view(emit, &api, a).await,
            Cmd::Create(a) => create(rt, emit, &api, a).await,
            Cmd::Edit(a) => edit(emit, &api, a).await,
            Cmd::Delete(a) => delete(rt, &api, a).await,
            Cmd::Member(MemberCmd::List(a)) => member_list(emit, globals, &api, a).await,
            Cmd::Member(MemberCmd::Add(a)) => member_change(rt, &api, a, true).await,
            Cmd::Member(MemberCmd::Remove(a)) => member_change(rt, &api, a, false).await,
            Cmd::Repo(RepoCmd::List(a)) => repo_list(emit, globals, &api, a).await,
            Cmd::Repo(RepoCmd::Add(a)) => repo_change(rt, &api, a, true).await,
            Cmd::Repo(RepoCmd::Remove(a)) => repo_change(rt, &api, a, false).await,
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
        | Cmd::Repo(RepoCmd::Add(_) | RepoCmd::Remove(_)) => FieldTable::Prose(
            "this command reports what it changed on stderr and prints no document",
        ),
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

async fn create(rt: &Runtime, emit: &mut Emit, api: &Api, args: &CreateArgs) -> Result<()> {
    let units_map = if args.units.is_empty() {
        None
    } else {
        let level = args.permission.as_ref().map(PermissionLevel::as_str).ok_or_else(|| {
            forgejo_core::error::usage(
                "--unit needs --permission, to say what the team may do in those units",
            )
        })?;
        Some(units_at(&args.units, level))
    };
    let body = CreateTeamOption {
        name: args.name.clone(),
        description: args.description.clone(),
        permission: args.permission.clone(),
        includes_all_repositories: Some(args.all_repositories),
        can_create_org_repo: Some(args.can_create_repos),
        units_map,
        ..Default::default()
    };
    let team = api.org().create_team(&args.org, &body).await?;
    support::note(
        rt.term(),
        &format!("created the team {} (id {}) in {}", team.name, team.id, args.org),
    );
    detail(emit, &team)
}

async fn edit(emit: &mut Emit, api: &Api, args: &EditArgs) -> Result<()> {
    let current = resolve::team(api, &args.org, &args.team).await?;
    let team = api.org().edit_team(current.id.get(), &merge_edit(args, &current)?).await?;
    detail(emit, &team)
}

/// The named changes on top of the team as it is.
///
/// Note `units`: an empty `--unit` list means "leave them alone", not "remove them all". Removing
/// every unit from a team makes its repositories invisible to its members, which is not something
/// to do by omission.
///
/// The units go out as `units_map` only (see the module docs), and the server derives a
/// below-admin level from the map whenever one is present, so `--permission` without `--unit` is
/// applied by re-levelling the units the team can already reach. Units at `none` stay at `none`:
/// changing a level must not quietly grant access to a unit the team was kept out of.
fn merge_edit(args: &EditArgs, current: &Team) -> Result<EditTeamOption> {
    let team_level = Some(&current.permission)
        .filter(|p| **p != TeamPermission::None)
        .map(TeamPermission::as_str);
    let level = args.permission.as_ref().map(PermissionLevel::as_str).or(team_level);
    let units_map = if !args.units.is_empty() {
        let level = level.ok_or_else(|| {
            support::usage(format!(
                "the team {} sets its access per unit, so --unit needs --permission to say what \
                 the team may do in those units",
                current.name
            ))
        })?;
        Some(units_at(&args.units, level))
    } else if current.units_map.is_empty() {
        None
    } else if let Some(new) = args.permission.as_ref().map(PermissionLevel::as_str) {
        Some(
            current
                .units_map
                .iter()
                .map(|(unit, old)| {
                    let access = if old == "none" { old.as_str() } else { new };
                    (unit.clone(), access.to_owned())
                })
                .collect(),
        )
    } else {
        Some(current.units_map.clone())
    };
    Ok(EditTeamOption {
        name: args.name.clone().unwrap_or_else(|| current.name.clone()),
        description: Some(args.description.clone().unwrap_or_else(|| current.description.clone())),
        // Always sent, `none` included: Forgejo applies `includes_all_repositories` only when a
        // permission is in the body, so leaving it out made `--all-repositories` a silent no-op
        // on a team whose units are all `none`. With a map present, Forgejo recomputes a
        // below-admin level from the map anyway.
        permission: Some(PermissionLevel::from(level.unwrap_or("none"))),
        includes_all_repositories: if args.all_repositories {
            Some(true)
        } else if args.no_all_repositories {
            Some(false)
        } else {
            Some(current.includes_all_repositories)
        },
        can_create_org_repo: Some(current.can_create_org_repo),
        units_map,
        ..Default::default()
    })
}

/// The unit keys Forgejo knows (`models/unit` at v17.0.1). Checked by clap: Forgejo stores an
/// unknown key in `units_map` as an invalid unit rather than refusing it, so a typo would exit 0
/// and leave the team with a nameless unit.
const UNITS: [&str; 10] = [
    "repo.code",
    "repo.issues",
    "repo.ext_issues",
    "repo.pulls",
    "repo.releases",
    "repo.wiki",
    "repo.ext_wiki",
    "repo.projects",
    "repo.packages",
    "repo.actions",
];

/// Every named unit at one access level — what Forgejo itself makes of the deprecated `units`
/// list.
fn units_at(units: &[String], level: &str) -> BTreeMap<String, String> {
    units.iter().map(|u| (u.clone(), level.to_owned())).collect()
}

/// The units a team can reach, for display: those whose level in `units_map` is not `none`.
fn unit_names(team: &Team) -> String {
    let reachable = team.units_map.iter().filter(|(_, access)| *access != "none");
    reachable.map(|(unit, _)| unit.as_str()).collect::<Vec<_>>().join(", ")
}

async fn delete(rt: &Runtime, api: &Api, args: &DeleteArgs) -> Result<()> {
    let team = resolve::team(api, &args.org, &args.team).await?;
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

async fn repo_change(rt: &Runtime, api: &Api, args: &TeamRepoArgs, add: bool) -> Result<()> {
    // `PUT /teams/{id}/repos/{org}/{repo}` names the owner separately, and a team can only reach
    // repositories of its *own* organization — so a bare `name` is completed with the org, and an
    // `owner/name` that disagrees is a mistake worth catching here rather than as a 404. Checked
    // before the team is looked up, since it needs nothing but the command line.
    let slug = args.repo.complete(rt.host(), api, DefaultOwner::Owner(&args.org)).await?;
    in_org(&slug, &args.repo, &args.org)?;
    let (owner, name) = (slug.owner, slug.name);
    let team = resolve::team(api, &args.org, &args.team).await?;
    if add {
        api.org().add_team_repository(team.id.get(), &owner, &name).await?;
        support::note(rt.term(), &format!("gave {} access to {}/{}", team.name, owner, name));
    } else {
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
            units_map: units_at(&["repo.code".into(), "repo.issues".into()], "write"),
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
        };
        let body = merge_edit(&args, &current).unwrap();
        assert_eq!(body.name, "Dev", "an omitted --name must not rename the team to \"\"");
        assert_eq!(body.description.as_deref(), Some("new"));
        assert_eq!(body.permission, Some(PermissionLevel::Write));
        assert_eq!(body.units_map.as_ref(), Some(&current.units_map));
        assert_eq!(body.includes_all_repositories, Some(true), "an omitted flag is not `false`");
        // And the explicit negative form does change it.
        let args = EditArgs { no_all_repositories: true, ..args };
        assert_eq!(merge_edit(&args, &current).unwrap().includes_all_repositories, Some(false));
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
        };
        let wire = serde_json::to_value(merge_edit(&args, &current).unwrap()).unwrap();
        assert!(wire.get("units").is_none(), "the deprecated list rode along: {wire}");

        // --permission re-levels the reachable units and leaves the excluded one excluded.
        let relevel = EditArgs { permission: Some(PermissionLevel::Read), ..args };
        let body = merge_edit(&relevel, &current).unwrap();
        let map = body.units_map.unwrap();
        assert_eq!(map["repo.code"], "read", "the requested level did not reach the map");
        assert_eq!(map["repo.wiki"], "none", "a level change granted access");

        // --unit replaces the set at the requested level.
        let replace = EditArgs {
            permission: Some(PermissionLevel::Read),
            units: vec!["repo.issues".into()],
            ..relevel
        };
        let body = merge_edit(&replace, &current).unwrap();
        assert_eq!(body.units_map, Some(units_at(&["repo.issues".into()], "read")));
        assert_eq!(body.permission, Some(PermissionLevel::Read));
    }

    /// `--unit` takes the team's own level when no `--permission` is given, and is refused when
    /// there is no level to take: Forgejo reports `none` when every unit of a team is `none`.
    /// Such a team still gets a `permission` in the body, because Forgejo applies
    /// `includes_all_repositories` only when one is present.
    #[test]
    fn unit_without_a_level_anywhere_is_a_usage_error() {
        let current = Team { name: "Dev".into(), permission: "none".into(), ..Default::default() };
        let args = EditArgs {
            org: "acme".into(),
            team: "Dev".into(),
            name: None,
            description: None,
            permission: None,
            units: vec!["repo.issues".into()],
            all_repositories: false,
            no_all_repositories: false,
        };
        assert_eq!(merge_edit(&args, &current).unwrap_err().exit_code(), 2);
        let wire = serde_json::to_value(
            merge_edit(&EditArgs { units: vec![], all_repositories: true, ..args }, &current)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wire["permission"], "none", "{wire}");
        assert_eq!(wire["includes_all_repositories"], true, "{wire}");
    }

    /// Bug this prevents: `--unit issues` (for `repo.issues`) exiting 0 and leaving the team
    /// with a nameless unit, because Forgejo stores an unknown key instead of refusing it.
    #[test]
    fn an_unknown_unit_is_refused_before_any_request() {
        use clap::Parser;
        #[derive(Parser)]
        struct H {
            #[command(subcommand)]
            cmd: Cmd,
        }
        let parse = |argv: &[&str]| H::try_parse_from(argv.iter().copied());
        assert!(
            parse(&["t", "create", "acme", "Dev", "--permission", "read", "--unit", "issues"])
                .is_err()
        );
        assert!(parse(&["t", "edit", "acme", "Dev", "--unit", "repo.issue"]).is_err());
        assert!(
            parse(&["t", "create", "acme", "Dev", "--permission", "read", "--unit", "repo.issues"])
                .is_ok()
        );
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
                units_map: units_at(&["repo.code".into()], "owner"),
                includes_all_repositories: true,
                description: "the org's owners".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::new(7),
                name: "Dev".into(),
                permission: "write".into(),
                units_map: units_at(&["repo.code".into(), "repo.issues".into()], "write"),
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
            &["team", "create", "acme", "core", "--jq", ".id"],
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
