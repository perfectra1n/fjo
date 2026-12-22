//! `fjo admin user token`: the access tokens of another account.
//!
//! `fjo user token` needs the account's password, because its routes take no token. These routes
//! are a site administrator's and take the administrator's own token, so an automation account
//! gets one without anybody signing in as it.
//!
//! Forgejo's delete route reads its one parameter as an id where it can, so a token *named* `42`
//! would delete the token whose id is 42. `delete` therefore looks a name up in the listing,
//! exactly as it is spelled, and always sends an id; an id is given with `--id`.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::{ErrorKind, Result};
use forgejo_model::{AccessToken, CreateAccessTokenOption};
use futures::TryStreamExt;

use crate::args::{UserArg, YesArg};
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::token::By;
use crate::cmd::support::{self, Emit, FieldTable, Reach, usage};
use crate::cmd::user::{new_token, token_table};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

const TOKEN: Noun = Noun {
    one: "access token",
    many: "access tokens",
    called: "named",
    keys: "names",
    field: "name",
};

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List an account's access tokens
    List(ListArgs),
    #[command(about = "Create an access token for an account and print it once")]
    Create(CreateArgs),
    /// Delete an account's access tokens, by name or with --id
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create an access token for an account and print it. Forgejo shows a token only this once.

  TOKEN=$(fjo admin user token create ci-bot deploy --scope write:repository --jq .sha1)")]
pub struct CreateArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
    /// A name for the token, which no other token of the account has
    #[arg(value_name = "NAME")]
    pub name: String,
    /// A scope, e.g. `read:repository`, `write:issue`, or `all`; repeatable
    #[arg(long = "scope", value_name = "SCOPE", required = true)]
    pub scopes: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
    /// The names of the tokens, exactly as `list` prints them
    #[arg(value_name = "NAME", required_unless_present = "ids")]
    pub names: Vec<String>,
    /// A token's id, as `list` prints it; repeatable
    #[arg(long = "id", value_name = "ID", value_parser = clap::value_parser!(i64).range(1..))]
    pub ids: Vec<i64>,
    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) | Cmd::Create(_) => {
            FieldTable::Model(forgejo_client::fields::FIELDS_ACCESS_TOKEN)
        }
        Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::List(_) => false,
        Cmd::Create(_) | Cmd::Delete(_) => true,
    }
}

pub async fn run(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    emit: &mut Emit,
    cmd: &Cmd,
) -> Result<()> {
    match cmd {
        Cmd::List(a) => list(api, globals, emit, a).await,
        Cmd::Create(a) => create(rt, api, emit, a, &Reach::of(globals)).await,
        Cmd::Delete(a) => delete(api, emit, a, &Reach::of(globals)).await,
    }
}

async fn list(api: &Api, globals: &GlobalOpts, emit: &mut Emit, args: &ListArgs) -> Result<()> {
    let login = args.username.resolve(api).await?;
    let q = query::AdminListUserAccessTokensQuery::default();
    let admin = api.admin();
    let window = support::Window::new(globals);
    let found = support::fetch(globals, window, admin.list_user_access_tokens(&login, &q), |p| {
        admin.list_user_access_tokens_page(&login, &q, p)
    })
    .await?;
    let shown = found.counted("access tokens");
    emit.list(&found.items, shown, |t| token_table(t, &found.items))
}

async fn create(
    rt: &Runtime,
    api: &Api,
    emit: &mut Emit,
    args: &CreateArgs,
    reach: &Reach<'_>,
) -> Result<()> {
    let login = current_login(api, &args.username).await?;
    let body = CreateAccessTokenOption {
        name: args.name.clone(),
        scopes: Some(args.scopes.clone()),
        // Omitted, as in `user token create`: an empty list is a token for no repository.
        repositories: None,
    };
    let delete = reach.command("admin user token delete").operand(&login).operand(&args.name);
    let by = By::Administrator { delete: &delete };
    let created = support::token::create(api.client(), by, &login, &body).await?;
    let delete = reach.command("admin user token delete").operand(&login);
    let delete = delete.flag_value("--id", &created.id.to_string());
    new_token(rt.term(), emit, &created, &delete)
}

/// The login the account has now. Forgejo answers a former one with a redirect, which leads a
/// read on and is no answer to what creates a token.
async fn current_login(api: &Api, username: &UserArg) -> Result<String> {
    let Some(login) = username.login() else { return username.resolve(api).await };
    match api.user().get(login).await {
        Ok(user) => Ok(user.login),
        // A token may be allowed to administer and not to read accounts.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Ok(login.to_owned())
        }
        Err(e) => Err(e),
    }
}

/// A token to delete, as it was named.
#[derive(Debug, Clone)]
enum Wanted<'a> {
    Name(&'a str),
    Id(i64),
}

impl std::fmt::Display for Wanted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => write!(f, "--id {id}"),
        }
    }
}

async fn delete(api: &Api, emit: &Emit, args: &DeleteArgs, reach: &Reach<'_>) -> Result<()> {
    let login = args.username.resolve(api).await?;
    let q = query::AdminListUserAccessTokensQuery::default();
    let all: Vec<AccessToken> =
        api.admin().list_user_access_tokens(&login, &q).try_collect().await?;
    let find = async |wanted: &Wanted<'_>| match wanted {
        Wanted::Name(name) => {
            let found = pick(&all, name, |t| &t.name, Matching::Exact);
            found.map_err(|miss: Miss<'_, AccessToken>| {
                miss.refusal(
                    TOKEN,
                    name,
                    &login,
                    |t| t.id.to_string(),
                    |id| {
                        let by_id = reach.command("admin user token delete").operand(&login);
                        format!("Give an id, as in `{}`", by_id.flag_value("--id", id))
                    },
                )
            })
        }
        Wanted::Id(id) => all.iter().find(|t| t.id == *id).ok_or_else(|| {
            usage(format!(
                "{login} has no access token with the id {id}; `{}` lists them",
                reach.command("admin user token list").operand(&login)
            ))
        }),
    };
    let names = args.names.iter().map(|name| Wanted::Name(name));
    let wanted: Vec<Wanted<'_>> = names.chain(args.ids.iter().copied().map(Wanted::Id)).collect();
    let plan = Plan::resolve(&wanted, find, |t| t.id).await?;
    let named = |t: &AccessToken| format!("the access token {} (id {}) of {login}", t.name, t.id);
    plan.confirm(args.yes, |t| format!("delete {}", named(t)))?;
    plan.run(async |t| {
        api.admin().delete_user_access_token(&login, &t.id.to_string()).await?;
        emit.done(&format!("deleted {}", named(t)));
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
