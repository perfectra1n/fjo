//! `fjo admin user email`: the addresses of another account. The work is
//! [`crate::cmd::user::emails`]'s, which `fjo user email` does for your own.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;

use crate::args::UserArg;
use crate::cmd::support::{Emit, FieldTable, Reach};
use crate::cmd::user::emails::{self, Whose};
use crate::global::GlobalOpts;

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "List an account's email addresses")]
    List(ListArgs),
    #[command(about = "Delete email addresses of an account; the primary one stays")]
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List an account's email addresses. `fjo user email add EMAIL --sudo USERNAME` adds one.")]
pub struct ListArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete email addresses of an account. The primary one stays: `fjo admin user edit USERNAME --email
NEW-EMAIL` makes another one primary, adding it when the account does not have it, and keeps the
old one as a second address that can be deleted.

To add a second address, run `fjo user email add EMAIL --sudo USERNAME`.")]
pub struct DeleteArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,
    #[command(flatten)]
    pub what: emails::Unwanted,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => emails::FIELDS,
        Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::List(_) => false,
        Cmd::Delete(_) => true,
    }
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List(a) => {
            let login = a.username.resolve(api).await?;
            emails::list(api, globals, emit, Whose::Account(&login)).await
        }
        Cmd::Delete(a) => {
            let login = a.username.resolve(api).await?;
            emails::delete(api, emit, Whose::Account(&login), &a.what, Reach::of(globals)).await
        }
    }
}
