//! `fjo org` — organizations, and their membership.
//!
//! `gh org` has exactly one subcommand (`list`). Everything else about an organization is a raw
//! API call, which is why `create`, `edit`, `delete` and `member` are here: they are the commands
//! a self-hosted instance's admin actually runs, and Forgejo's API supports all of them.
//!
//! # Membership goes through teams
//!
//! There is **no** "add a member to an organization" route. Forgejo has
//! `PUT /orgs/{org}/public_members/{u}` (which only *publicises* an existing member) and
//! `PUT /teams/{id}/members/{u}` — team membership *is* organization membership. So
//! `fjo org member add` takes `--team`, resolves the team name to its id, and adds the user
//! there; omitting `--team` is an error that lists the organization's teams rather than a guess.
//! Guessing would mean picking `Owners`, and silently making someone an owner is not a default any
//! tool should have.
//!
//! `remove` is not symmetric with `add`, and that is the API's shape rather than an oversight:
//! `DELETE /orgs/{org}/members/{u}` removes the person from the organization and from every team
//! in it at once.
//!
//! # Works outside a checkout
//!
//! Nothing here resolves a repository, so `fjo org list` works anywhere — which is required by
//! `docs/porcelain-conventions.md` and asserted by a test in `tests/porcelain.rs`.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::{ErrorKind, Result};
use forgejo_model::{
    CreateOrgOption, EditOrgOption, Organization, RenameOrgOption, User, VisibilityMode,
};

use crate::args::{Switch, UserArg, YesArg, known_enum};
use crate::cmd::avatar;
use crate::cmd::renamed;
use crate::cmd::support;
use crate::cmd::support::render::YesNo;
use crate::cmd::support::usage;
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
    /// List organizations you belong to, another user's, or every one on the instance
    List(ListArgs),
    /// Show one organization
    View(ViewArgs),
    /// Create an organization
    Create(CreateArgs),
    /// Change an organization's details
    Edit(EditArgs),
    #[command(about = "Rename an organization; its repositories move with it")]
    Rename(RenameArgs),
    /// Delete an organization and everything in it
    Delete(DeleteArgs),
    /// Set or remove an organization's avatar
    #[command(subcommand)]
    Avatar(avatar::Cmd<OrgArg>),
    /// Members of an organization
    #[command(subcommand)]
    Member(MemberCmd),
}

#[derive(Debug, Subcommand)]
pub enum MemberCmd {
    /// List members
    List(MemberListArgs),
    /// Add a user, by putting them in one of the organization's teams
    Add(MemberAddArgs),
    /// Remove a user from the organization and from every team in it
    Remove(MemberRemoveArgs),
    /// Make a membership visible to people outside the organization
    Publicize(VisibilityArgs),
    /// Hide a membership from people outside the organization
    Conceal(VisibilityArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Organizations this user belongs to, instead of your own
    #[arg(long, value_name = "USER")]
    pub user: Option<UserArg>,
    /// Every organization on the instance
    #[arg(long, conflicts_with = "user")]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
}

/// The organization, for the commands shared with other kinds of owner.
#[derive(Debug, Clone, ClapArgs)]
pub struct OrgArg {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// The organization's name, as it appears in URLs
    #[arg(value_name = "NAME", value_parser = crate::args::account_name)]
    pub name: String,
    /// Display name
    #[arg(long = "full-name", value_name = "TEXT")]
    pub full_name: Option<String>,
    /// Description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Who can see it
    #[arg(long, value_name = "WHEN", value_parser = known_enum::<VisibilityMode>())]
    pub visibility: Option<VisibilityMode>,
    /// Website
    #[arg(long, value_name = "URL")]
    pub website: Option<String>,
    /// Location
    #[arg(long, value_name = "TEXT")]
    pub location: Option<String>,
    /// Contact email
    #[arg(long, value_name = "EMAIL")]
    pub email: Option<String>,
    /// Let repository admins add and remove teams' access to their repositories
    #[arg(long)]
    pub repo_admins_change_team_access: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// Display name
    #[arg(long = "full-name", value_name = "TEXT")]
    pub full_name: Option<String>,
    /// Description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Who can see it
    #[arg(long, value_name = "WHEN", value_parser = known_enum::<VisibilityMode>())]
    pub visibility: Option<VisibilityMode>,
    /// Website
    #[arg(long, value_name = "URL")]
    pub website: Option<String>,
    /// Location
    #[arg(long, value_name = "TEXT")]
    pub location: Option<String>,
    /// Contact email
    #[arg(long, value_name = "EMAIL")]
    pub email: Option<String>,
    /// Let repository admins add and remove teams' access to their repositories
    #[arg(long, overrides_with = "no_repo_admins_change_team_access")]
    pub repo_admins_change_team_access: bool,
    /// Only organization owners change teams' access to repositories
    #[arg(long, overrides_with = "repo_admins_change_team_access")]
    pub no_repo_admins_change_team_access: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Rename an organization; its repositories move with it.

On the web and in the API the old name leads to the new one, for whoever may see the organization,
until somebody else takes it. Git may not follow it: never over SSH, and not over HTTPS where a
visitor who is not signed in may not see the organization. So change every remote that has it.
In a checkout, the remotes and the saved default repository that still name the organization as
it was are listed, with the command that changes each.")]
pub struct RenameArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The name it should have
    #[arg(value_name = "NEW-NAME", value_parser = crate::args::account_name)]
    pub new_name: String,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct MemberListArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// Only members whose membership is public
    #[arg(long)]
    pub public: bool,
}

#[derive(Debug, ClapArgs)]
pub struct MemberAddArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The user to add
    #[arg(value_name = "USER")]
    pub user: UserArg,
    /// Which team to put them in — organization membership *is* team membership in Forgejo
    #[arg(long, value_name = "TEAM")]
    pub team: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct VisibilityArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// Whose membership; you when omitted. Forgejo lets nobody but the member change it, so a
    /// site administrator adds `--sudo USER`
    #[arg(value_name = "USER")]
    pub user: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct MemberRemoveArgs {
    /// The organization's name
    #[arg(value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: String,
    /// The user to remove
    #[arg(value_name = "USER")]
    pub user: UserArg,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(emit, globals, &api, a).await,
            Cmd::View(a) => view(emit, &api, a).await,
            Cmd::Create(a) => create(rt, emit, &api, a).await,
            Cmd::Edit(a) => edit(emit, &api, a).await,
            Cmd::Rename(a) => rename(rt, emit, &api, a, support::Reach::of(globals)).await,
            Cmd::Delete(a) => delete(rt, &api, a).await,
            Cmd::Avatar(cmd) => {
                let image = cmd.image()?;
                avatar::run(&api, emit, &avatar::Of::Org(&cmd.whose().org), cmd, image).await
            }
            Cmd::Member(MemberCmd::List(a)) => member_list(emit, globals, &api, a).await,
            Cmd::Member(MemberCmd::Add(a)) => member_add(rt, &api, a).await,
            Cmd::Member(MemberCmd::Remove(a)) => member_remove(rt, &api, a).await,
            Cmd::Member(MemberCmd::Publicize(a)) => {
                member_visibility(rt, &api, a, true, support::Reach::of(globals)).await
            }
            Cmd::Member(MemberCmd::Conceal(a)) => {
                member_visibility(rt, &api, a, false, support::Reach::of(globals)).await
            }
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("orgGetAll"),
        Cmd::View(_) | Cmd::Create(_) | Cmd::Edit(_) => FieldTable::Op("orgGet"),
        Cmd::Member(MemberCmd::List(_)) => FieldTable::Op("orgListMembers"),
        Cmd::Rename(_)
        | Cmd::Delete(_)
        | Cmd::Avatar(_)
        | Cmd::Member(
            MemberCmd::Add(_)
            | MemberCmd::Remove(_)
            | MemberCmd::Publicize(_)
            | MemberCmd::Conceal(_),
        ) => FieldTable::REPORTS,
    }
}

// ------------------------------------------------------------------------------------- list

async fn list(emit: &mut Emit, globals: &GlobalOpts, api: &Api, args: &ListArgs) -> Result<()> {
    let window = support::Window::new(globals);
    let orgs: Vec<Organization> = if args.all {
        let q = query::OrgGetAllQuery::default();
        window.drain(api.org().get_all(&q)).await?
    } else if let Some(user) = &args.user {
        let user = user.resolve(api).await?;
        let q = query::OrgListUserOrgsQuery::default();
        window.drain(api.org().list_user_orgs(&user, &q)).await?
    } else {
        // `/user/orgs`: the ones *you* are in, which is what `gh org list` shows.
        let q = query::OrgListCurrentUserOrgsQuery::default();
        window.drain(api.org().list_current_user_orgs(&q)).await?
    };

    let shown = Shown::truncated("organizations").window(window);
    emit.list_value(support::to_value(&orgs)?, orgs.len(), shown, |t| {
        t.headers(["NAME", "FULL NAME", "VISIBILITY", "DESCRIPTION"]);
        for o in &orgs {
            t.row([
                o.username.clone(),
                o.full_name.clone(),
                o.visibility.clone(),
                o.description.clone(),
            ]);
        }
    })
}

async fn view(emit: &mut Emit, api: &Api, args: &ViewArgs) -> Result<()> {
    let org = api.org().get(&args.org).await?;
    detail(emit, &org)
}

fn detail(emit: &mut Emit, org: &Organization) -> Result<()> {
    emit.detail(
        support::to_value(&org)?,
        vec![
            ("name".to_owned(), org.username.clone()),
            ("full name".to_owned(), org.full_name.clone()),
            ("description".to_owned(), org.description.clone()),
            ("visibility".to_owned(), org.visibility.clone()),
            ("website".to_owned(), org.website.clone()),
            ("location".to_owned(), org.location.clone()),
            ("email".to_owned(), org.email.clone()),
            ("id".to_owned(), org.id.to_string()),
        ],
    )
}

// ------------------------------------------------------------------------------ create / edit

async fn create(rt: &Runtime, emit: &mut Emit, api: &Api, args: &CreateArgs) -> Result<()> {
    let body = CreateOrgOption {
        username: args.name.clone(),
        full_name: args.full_name.clone(),
        description: args.description.clone(),
        website: args.website.clone(),
        location: args.location.clone(),
        email: args.email.clone(),
        visibility: args.visibility.clone(),
        // Forgejo's own default unless the flag says otherwise, sent either way so the body says
        // what the organization will be.
        repo_admin_change_team_access: Some(args.repo_admins_change_team_access),
    };
    let org = api.org().create(&body).await?;
    support::note(rt.term(), &format!("created {}", org.username));
    detail(emit, &org)
}

/// `edit` mutates only what was named.
///
/// `EditOrgOption`'s fields are plain `String`s rather than `Option<String>`s, so an omitted flag
/// would serialise as `""` and *clear* the value. The current organization is therefore fetched
/// first and every unnamed field is sent back unchanged — the same reason
/// `docs/porcelain-conventions.md` insists edits never replace a whole set.
async fn edit(emit: &mut Emit, api: &Api, args: &EditArgs) -> Result<()> {
    let current = api.org().get(&args.org).await?;
    let org = api.org().edit(&args.org, &merge_edit(args, current)).await?;
    detail(emit, &org)
}

/// The named changes on top of what the organization already is.
fn merge_edit(args: &EditArgs, current: Organization) -> EditOrgOption {
    EditOrgOption {
        full_name: Some(args.full_name.clone().unwrap_or(current.full_name)),
        description: Some(args.description.clone().unwrap_or(current.description)),
        website: Some(args.website.clone().unwrap_or(current.website)),
        location: Some(args.location.clone().unwrap_or(current.location)),
        email: Some(args.email.clone().unwrap_or(current.email)),
        visibility: Some(
            args.visibility
                .clone()
                .unwrap_or_else(|| VisibilityMode::from(current.visibility.as_str())),
        ),
        repo_admin_change_team_access: Some(
            Switch::from_flags(
                args.repo_admins_change_team_access,
                args.no_repo_admins_change_team_access,
            )
            .get()
            .unwrap_or(current.repo_admin_change_team_access),
        ),
    }
}

async fn rename(
    rt: &Runtime,
    emit: &Emit,
    api: &Api,
    args: &RenameArgs,
    reach: support::Reach<'_>,
) -> Result<()> {
    // The organization as the server spells it: a former name leads to it, and Forgejo answers a
    // rename to the name it has with a success that changes nothing.
    let old = api.org().get(&args.org).await?.username;
    let new = &args.new_name;
    if old == *new {
        return Err(usage(format!(
            "{old} is already called that; give the name it should have instead"
        )));
    }
    if !args.yes.given() {
        let repos = renamed::repository_count(api, &old).await?;
        support::confirm(
            args.yes,
            support::Action::Fragment(&format!(
                "rename the organization {old} to {new}; {repos} move to {new}/…"
            )),
        )?;
    }
    let body = RenameOrgOption { new_name: new.clone() };
    api.org().rename_org(&old, &body).await.map_err(|e| renamed::refused(e, new))?;
    emit.done(&renamed::done(&old, new));
    renamed::warn_of_old_name(rt, &old, new, reach);
    Ok(())
}

async fn delete(rt: &Runtime, api: &Api, args: &DeleteArgs) -> Result<()> {
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!(
            "delete the organization {} and every repository in it",
            args.org
        )),
    )?;
    api.org().delete(&args.org).await?;
    support::note(rt.term(), &format!("deleted {}", args.org));
    Ok(())
}

// ----------------------------------------------------------------------------------- members

async fn member_list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &MemberListArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    let members: Vec<User> = if args.public {
        let q = query::OrgListPublicMembersQuery::default();
        window.drain(api.org().list_public_members(&args.org, &q)).await?
    } else {
        let q = query::OrgListMembersQuery::default();
        window.drain(api.org().list_members(&args.org, &q)).await?
    };

    let shown = Shown::truncated("members").window(window);
    emit.list_value(support::to_value(&members)?, members.len(), shown, |t| {
        t.headers(["LOGIN", "NAME", "EMAIL", "ADMIN"]);
        for u in &members {
            t.row([
                u.login.clone(),
                u.full_name.clone(),
                u.email.clone(),
                support::render::yes_no(u.is_admin, YesNo::YesBlank).to_owned(),
            ]);
        }
    })
}

/// Add a member — which means adding them to a team.
async fn member_add(rt: &Runtime, api: &Api, args: &MemberAddArgs) -> Result<()> {
    let Some(team_name) = &args.team else {
        let teams: Vec<String> = support::resolve::teams(api, &args.org)
            .await
            .map(|teams| teams.into_iter().map(|t| t.name).collect())
            .unwrap_or_default();
        return Err(usage(format!(
            "organization membership requires joining a team. Select one with --team.{}",
            if teams.is_empty() {
                String::new()
            } else {
                format!(" {} has: {}", args.org, teams.join(", "))
            }
        )));
    };
    let team = support::resolve::team(api, &args.org, team_name).await?;
    let user = args.user.resolve(api).await?;
    api.org().add_team_member(team.id.get(), &user).await?;
    support::note(rt.term(), &format!("added {user} to the team {} in {}", team.name, args.org));
    Ok(())
}

async fn member_remove(rt: &Runtime, api: &Api, args: &MemberRemoveArgs) -> Result<()> {
    let user = args.user.resolve(api).await?;
    support::confirm(
        args.yes,
        support::Action::Fragment(&format!(
            "remove {user} from {} (and from every team in it)",
            args.org
        )),
    )?;
    let before = api.org().is_member(&args.org, &user).await.map(drop);
    api.org().delete_member(&args.org, &user).await?;
    support::removal(
        rt.term(),
        before,
        &format!("removed {user} from {}", args.org),
        &format!("{user} is not in {}", args.org),
    );
    Ok(())
}

/// Publicize or conceal a membership: whether people outside the organization can see it.
///
/// Forgejo lets only the member change it: anyone else, an owner of the organization and a site
/// administrator included, gets `403 Cannot publicize another member`. For somebody who is not a
/// member at all it answers 204 and changes nothing, so a success is believed only once the
/// membership has been seen.
async fn member_visibility(
    rt: &Runtime,
    api: &Api,
    args: &VisibilityArgs,
    public: bool,
    reach: support::Reach<'_>,
) -> Result<()> {
    let user = UserArg::resolve_or_me(args.user.as_ref(), api).await?;
    let (verb, done, sent) = if public {
        ("publicize", "publicized", api.org().publicize_member(&args.org, &user).await)
    } else {
        ("conceal", "concealed", api.org().conceal_member(&args.org, &user).await)
    };
    sent.map_err(|e| only_the_member(e, &reach, &args.org, &user, verb))?;
    api.org().is_member(&args.org, &user).await.map_err(|e| {
        if e.is_not_found() {
            usage(format!("{user} is not a member of {}, so there is nothing to {verb}", args.org))
        } else {
            e
        }
    })?;
    support::note(rt.term(), &format!("{done} {user}'s membership of {}", args.org));
    Ok(())
}

/// The refusal of a change to somebody else's membership, with who can make it and how. Any other
/// error, a withheld dry-run write included, passes through unchanged.
fn only_the_member(
    e: forgejo_core::Error,
    reach: &support::Reach<'_>,
    org: &str,
    user: &str,
    verb: &str,
) -> forgejo_core::Error {
    match e.kind() {
        ErrorKind::Forbidden { server_message } if server_message.contains("another member") => {
            let words = format!("org member {verb}");
            let hint = format!(
                "only {user} can {verb} their own membership: ask them to run `{}`, or as a site \
                 administrator run `{}`",
                reach.for_another(&words).operand(org),
                reach.without_sudo(&words).operand(org).flag_value("--sudo", user),
            );
            e.with_hint(hint)
        }
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt;

    use super::*;
    use crate::output::Term;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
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

    /// Three different questions, three different routes. Bug this prevents: `--all` quietly
    /// listing only your own organizations, which on an instance you administer looks like the
    /// instance has almost no organizations.
    #[tokio::test]
    async fn each_listing_uses_its_own_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on("GET".parse().unwrap(), "/api/v1/user/orgs", Canned::json(200, "[]"))
                .on("GET".parse().unwrap(), "/api/v1/orgs", Canned::json(200, "[]"))
                .on("GET".parse().unwrap(), "/api/v1/users/ada/orgs", Canned::json(200, "[]")),
        );
        let api = api_for(fake.clone());
        let _: Vec<Organization> = api
            .org()
            .list_current_user_orgs(&query::OrgListCurrentUserOrgsQuery::default())
            .try_collect()
            .await
            .unwrap();
        let _: Vec<Organization> =
            api.org().get_all(&query::OrgGetAllQuery::default()).try_collect().await.unwrap();
        let _: Vec<Organization> = api
            .org()
            .list_user_orgs("ada", &query::OrgListUserOrgsQuery::default())
            .try_collect()
            .await
            .unwrap();
        // `/settings/api` and `/nodeinfo` are the paginator's own capability probe, not part of
        // what this test is about.
        let paths: Vec<String> =
            fake.calls().iter().map(|c| c.path.clone()).filter(|p| p.contains("orgs")).collect();
        assert_eq!(paths, vec!["/api/v1/user/orgs", "/api/v1/orgs", "/api/v1/users/ada/orgs"]);
    }

    /// `create` sends the name as `username`, which is the field the API wants — it is not
    /// `name`, and getting it wrong is a 422 with no useful message.
    #[tokio::test]
    async fn create_posts_username_and_visibility() {
        let fake = Arc::new(FakeTransport::new().on(
            "POST".parse().unwrap(),
            "/api/v1/orgs",
            Canned::json(201, r#"{"username":"acme","visibility":"limited"}"#),
        ));
        let api = api_for(fake.clone());
        let body = CreateOrgOption {
            username: "acme".to_owned(),
            visibility: Some(VisibilityMode::from("limited")),
            ..Default::default()
        };
        let org = api.org().create(&body).await.unwrap();
        assert_eq!(org.username, "acme");
        let sent: serde_json::Value =
            serde_json::from_slice(&fake.calls()[0].body.clone().unwrap()).unwrap();
        assert_eq!(sent["username"], "acme");
        assert_eq!(sent["visibility"], "limited");
    }

    /// Bug this prevents — the expensive one: `org edit --description x` blanking the website,
    /// full name and email, because `EditOrgOption`'s fields are `String` and an omitted flag
    /// serialises as `""`.
    #[test]
    fn edit_preserves_every_field_it_was_not_asked_to_change() {
        let current = Organization {
            username: "acme".into(),
            full_name: "Acme Corp".into(),
            description: "old".into(),
            website: "https://acme.example".into(),
            location: "Toontown".into(),
            email: "hi@acme.example".into(),
            visibility: "limited".into(),
            repo_admin_change_team_access: true,
            ..Default::default()
        };
        let args = EditArgs {
            org: "acme".into(),
            full_name: None,
            description: Some("new".into()),
            visibility: None,
            website: None,
            location: None,
            email: None,
            repo_admins_change_team_access: false,
            no_repo_admins_change_team_access: false,
        };
        let body = merge_edit(&args, current.clone());
        assert_eq!(body.description.as_deref(), Some("new"));
        assert_eq!(body.website.as_deref(), Some("https://acme.example"));
        assert_eq!(body.full_name.as_deref(), Some("Acme Corp"));
        assert_eq!(body.email.as_deref(), Some("hi@acme.example"));
        assert_eq!(body.visibility, Some(VisibilityMode::Limited));
        assert_eq!(body.repo_admin_change_team_access, Some(true));

        // A toggle overrides the current value; its absence (above) keeps it.
        let args = EditArgs { no_repo_admins_change_team_access: true, ..args };
        assert_eq!(merge_edit(&args, current).repo_admin_change_team_access, Some(false));
    }

    /// No user means you: one `GET /user`, then the membership route under your login.
    #[test]
    fn publicize_defaults_to_me() {
        use crate::cmd::support::testing as t;
        let fake =
            t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"ada"}"#));
        let fake = t::on(fake, "PUT", "/api/v1/orgs/acme/public_members/ada", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/orgs/acme/public_members/bob", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/members/ada", t::empty());
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/orgs/acme/members/bob", t::empty()));
        let (result, _) = t::run_captured(
            &["org", "member", "publicize", "acme"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::calls(&fake, "PUT", "/api/v1/orgs/acme/public_members/ada").len(), 1);
        let (result, _) = t::run_captured(
            &["org", "member", "conceal", "acme", "bob"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::calls(&fake, "DELETE", "/api/v1/orgs/acme/public_members/bob").len(), 1);
    }

    /// Bug this prevents: somebody else's membership refused with a bare 403, or with the advice to
    /// ask an owner or an administrator, whom Forgejo refuses as well.
    #[test]
    fn another_members_visibility_is_refused_naming_who_can_change_it() {
        use crate::cmd::support::testing as t;
        let fake = Arc::new(t::on(
            t::transport(),
            "PUT",
            "/api/v1/orgs/acme/public_members/bob",
            Canned::json(403, r#"{"message":"Cannot publicize another member"}"#),
        ));
        let argv = ["org", "member", "publicize", "acme", "bob", "--sudo", "eve"];
        let (result, _) = t::run_captured(&argv, fake, t::checkout);
        let e = result.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }), "{e}");
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("only bob can publicize their own membership"), "{hint}");
        assert!(hint.contains("`fjo org member publicize acme --host forge.test`"), "{hint}");
        assert!(
            hint.contains("`fjo org member publicize acme --host forge.test --sudo bob`"),
            "{hint}"
        );
        t::assert_pasteable(hint);
    }

    /// A 403 for another reason is not about who may change it: the server's words stand.
    #[test]
    fn another_refusal_keeps_the_servers_words_alone() {
        use crate::cmd::support::testing as t;
        let fake = t::on(
            t::transport(),
            "DELETE",
            "/api/v1/orgs/acme/public_members/ada",
            Canned::json(
                403,
                r#"{"message":"token does not have at least one of required scope"}"#,
            ),
        );
        let argv = ["org", "member", "conceal", "acme", "ada"];
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.unwrap_err();
        assert!(e.ctx.hint.as_deref().is_none_or(|h| !h.contains("ask them")), "{e:?}");
    }

    /// Bug this prevents: `publicized ada's membership of acme` when ada is in no team there.
    /// Forgejo answers 204 for that and changes nothing.
    #[test]
    fn a_membership_that_is_not_there_is_not_reported_changed() {
        use crate::cmd::support::testing as t;
        let fake = t::on(t::transport(), "PUT", "/api/v1/orgs/acme/public_members/ada", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/members/ada", Canned::json(404, r#"{}"#));
        let argv = ["org", "member", "publicize", "acme", "ada"];
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("ada is not a member of acme"), "{e}");
    }

    /// Bug this prevents: "nothing to remove", exit 0, for a member whose membership is not public,
    /// told to somebody who may not see it: the lookup is a 404 for them, and only the removal
    /// itself says that they may not make it.
    #[test]
    fn a_removal_is_judged_by_its_own_answer() {
        use crate::cmd::support::testing as t;
        let path = "/api/v1/orgs/acme/members/ada";
        let gone = || Canned::json(404, r#"{"message":"Not Found"}"#);
        let refused = || Canned::json(403, r#"{"message":"Must be an organization owner"}"#);
        let broken = || Canned::json(500, r#"{"message":"boom"}"#);
        for (lookup, answer, code) in [
            (t::empty(), t::empty(), 0),
            (gone(), t::empty(), 0),
            (broken(), t::empty(), 0),
            (gone(), refused(), 1),
            (gone(), gone(), 5),
        ] {
            let fake = t::on(t::transport(), "GET", path, lookup);
            let fake = Arc::new(t::on(fake, "DELETE", path, answer));
            let argv = ["org", "member", "remove", "acme", "ada", "--yes"];
            let (result, _) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            assert_eq!(result.map_or_else(|e| e.exit_code(), |()| 0), code);
            assert_eq!(t::calls(&fake, "DELETE", path).len(), 1);
        }
    }

    #[test]
    fn create_sends_the_team_access_flag() {
        use crate::cmd::support::testing as t;
        let fake = Arc::new(t::on(
            t::transport(),
            "POST",
            "/api/v1/orgs",
            Canned::json(201, r#"{"username":"acme"}"#),
        ));
        let (result, _) = t::run_captured(
            &["org", "create", "acme", "--repo-admins-change-team-access"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(t::body(&fake, "POST", "/api/v1/orgs")["repo_admin_change_team_access"], true);
    }

    /// `member add` without `--team` must explain the API's shape and list the teams, not guess.
    /// Guessing means `Owners`, and silently making someone an owner is a security bug.
    #[tokio::test]
    async fn member_add_without_a_team_lists_the_teams() {
        // A second, empty page: without it the paginator cannot know the collection ended, since
        // Forgejo sends no `Link` header here and a repeated full page looks like more data.
        let fake = Arc::new(FakeTransport::new().on_sequence(
            "GET".parse().unwrap(),
            "/api/v1/orgs/acme/teams",
            vec![
                Canned::json(200, r#"[{"id":1,"name":"Owners"},{"id":2,"name":"Dev"}]"#),
                Canned::json(200, "[]"),
            ],
        ));
        let teams = support::resolve::teams(&api_for(fake), "acme").await.unwrap();
        let names: Vec<&str> = teams.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Owners", "Dev"]);
    }

    #[test]
    fn org_list_output_goldens() {
        let orgs = vec![
            Organization {
                username: "acme".into(),
                full_name: "Acme Corp".into(),
                visibility: "public".into(),
                description: "makes anvils".into(),
                ..Default::default()
            },
            Organization {
                username: "skunkworks".into(),
                visibility: "private".into(),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(80), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("username,visibility".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("orgGetAll"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&orgs).unwrap(),
                        orgs.len(),
                        Shown::truncated("organizations"),
                        |t| {
                            t.headers(["NAME", "FULL NAME", "VISIBILITY", "DESCRIPTION"]);
                            for o in &orgs {
                                t.row([
                                    o.username.clone(),
                                    o.full_name.clone(),
                                    o.visibility.clone(),
                                    o.description.clone(),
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

    const ACME: &str = r#"{"id":7,"username":"acme","full_name":"Acme Inc","description":"Anvils","visibility":"public","website":"https://acme.test","location":"Desert","email":"ops@acme.test","repo_admin_change_team_access":false}"#;
    const MEMBERS: &str =
        r#"[{"id":1,"login":"ada","full_name":"Ada L","email":"ada@acme.test","is_admin":true}]"#;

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
        let fake = t::on(fake, "GET", "/api/v1/user/orgs", t::one_page(&format!("[{ACME}]")));
        let fake = t::on(fake, "GET", "/api/v1/users/nobody/orgs", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme", Canned::json(200, ACME));
        let fake = t::on(fake, "POST", "/api/v1/orgs", Canned::json(201, ACME));
        let fake = t::on(fake, "PATCH", "/api/v1/orgs/acme", Canned::json(200, ACME));
        let fake = t::on(fake, "DELETE", "/api/v1/orgs/acme", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/members", t::one_page(MEMBERS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/public_members", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/members/ada", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/orgs/acme/members/ada", t::empty());

        let runs: [&[&str]; 18] = [
            &["org", "list"],
            &["org", "list", "--json", "username,visibility"],
            &["org", "list", "--jq", ".[].username"],
            &["org", "list", "--json"],
            &["org", "list", "--user", "nobody"],
            &["org", "list", "--user", "nobody", "--json", "id"],
            &["org", "view", "acme"],
            &["org", "view", "acme", "--json", "username,email"],
            &["org", "view", "acme", "--jq", ".website"],
            &["org", "create", "acme"],
            &["org", "create", "acme", "--json", "id"],
            &["org", "edit", "acme", "-d", "Anvils"],
            &["org", "delete", "acme", "--yes"],
            &["org", "delete", "acme", "--yes", "--json", "id"],
            &["org", "member", "list", "acme"],
            &["org", "member", "list", "acme", "--json", "login"],
            &["org", "member", "list", "acme", "--public"],
            &["org", "member", "remove", "acme", "ada", "--yes", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    /// Bug this prevents: `--page` past the end leaving an earlier run's organizations or
    /// members in `--output`'s file, read by a script as this page's.
    #[test]
    fn a_page_past_the_end_replaces_an_old_output_file() {
        let fake = t::on(t::transport(), "GET", "/api/v1/user/orgs", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/members", t::one_page("[]"));
        let fake = Arc::new(fake);
        for argv in
            [&["org", "list", "--page", "3"][..], &["org", "member", "list", "acme", "--page", "2"]]
        {
            assert_eq!(t::saved_over_stale(argv, &fake, t::checkout), "", "{argv:?}");
        }
    }
}
