//! `fjo admin` — instance administration.
//!
//! This group has **no equivalent in `gh` at all**, and `tea` covers only `tea admin users`. It is
//! the largest single capability gap between `fjo` and both of them, so it is written for the
//! person most likely to be reading it: an operator with a broken instance and a terminal.
//!
//! Three rules follow from that reader:
//!
//! 1. **Every help string says what the command does *to the instance*,** not which endpoint it
//!    calls. "Create an account and, optionally, make it a site administrator" is useful at 03:00;
//!    "POST /admin/users" is not.
//! 2. **Nothing destructive happens without a confirmation** on a terminal, or `--yes` off one.
//!    `admin adopt delete` erases a git directory that Forgejo does not have a record of, and
//!    there is nothing to undo it with.
//! 3. **A 403 names `write:admin`.** Forgejo refuses a non-admin token on `/admin/…` with
//!    `user must be site admin`, which mentions neither a scope nor a token, so the generic
//!    classifier reports it as a plain `Forbidden`. Every command here routes its errors through
//!    [`scope::admin_scope`] so the message says the one thing that fixes it: **a Forgejo token's
//!    scopes are fixed at creation, so this needs a new token.**
//!
//! # Everything here works outside a checkout
//!
//! No command in this group touches [`Runtime::repo`](crate::runtime::Runtime::repo), so
//! `fjo admin user create` works from `/tmp`. That is not incidental — an operator is usually not
//! standing in a clone of the repository they are fixing.
//!
//! # Where `admin` stops and `fjo quota` starts
//!
//! `fjo quota` (another group) is the **read** side: what a user's quota is, what they are using.
//! `fjo admin quota` is the **write** side: creating rules and groups, and putting users in them.
//! Both helps say so, because "why is there no `fjo quota rule create`?" is otherwise a fair
//! question.
//!
//! # Not implemented, for lack of an endpoint
//!
//! User **badges** have no route in Forgejo's API, so `fjo admin user badge` does not exist. When
//! a Forgejo release adds one, `fjo raw search badge` will find it before this group does.

pub mod adopt;
pub mod cron;
pub mod email;
pub mod org;
pub mod quota;
pub mod repo;
pub mod runner;
pub mod scope;
pub mod user;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_core::error::Result;

use crate::cmd::support::{self, Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Accounts on this instance: create, inspect, change, remove
    #[command(subcommand)]
    User(user::Cmd),

    /// Organizations on this instance
    #[command(subcommand)]
    Org(org::Cmd),

    /// Repositories on this instance, including private ones
    #[command(subcommand)]
    Repo(repo::Cmd),

    /// The instance's scheduled maintenance tasks, and how to run one now
    #[command(subcommand)]
    Cron(cron::Cmd),

    /// Git directories on disk that this instance has no record of
    #[command(subcommand)]
    Adopt(adopt::Cmd),

    /// Actions runners registered anywhere on this instance
    #[command(subcommand)]
    Runner(runner::Cmd),

    /// Find an account by email address
    #[command(subcommand)]
    Email(email::Cmd),

    /// Storage quota rules and groups (the write side; `fjo quota` reads)
    #[command(subcommand)]
    Quota(quota::Cmd),
}

impl Cmd {
    /// What this command's `--json` selects from.
    fn fields(&self) -> FieldTable {
        match self {
            Self::User(c) => user::fields(c),
            Self::Org(c) => org::fields(c),
            Self::Repo(c) => repo::fields(c),
            Self::Cron(c) => cron::fields(c),
            Self::Adopt(c) => adopt::fields(c),
            Self::Runner(c) => runner::fields(c),
            Self::Email(c) => email::fields(c),
            Self::Quota(c) => quota::fields(c),
        }
    }

    /// The token scope a 403 should name. Reads need `read:admin`; anything that changes the
    /// instance needs `write:admin`, and telling a user to create the read scope when they need
    /// the write one costs them a second token.
    fn scope(&self) -> &'static str {
        let writes = match self {
            Self::User(c) => user::writes(c),
            Self::Org(c) => org::writes(c),
            Self::Repo(c) => repo::writes(c),
            Self::Cron(c) => cron::writes(c),
            Self::Adopt(c) => adopt::writes(c),
            Self::Runner(c) => runner::writes(c),
            Self::Email(_) => false,
            Self::Quota(c) => quota::writes(c),
        };
        if writes { "write:admin" } else { "read:admin" }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    if let Cmd::User(c) = &args.command {
        user::check(c)?;
    }

    support::in_runtime(globals, emit, async |rt, emit| {
        // Deliberately never `rt.repo(globals)`: administering an instance is not something you
        // do from inside one of its clones.
        let api = support::api(rt);
        let host = rt.client().host().to_owned();
        let settings = rt.client().settings_url();

        let outcome = match &args.command {
            Cmd::User(c) => user::run(rt, &api, globals, emit, c).await,
            Cmd::Org(c) => org::run(&api, globals, emit, c).await,
            Cmd::Repo(c) => repo::run(&api, globals, emit, c).await,
            Cmd::Cron(c) => cron::run(&api, globals, emit, c).await,
            Cmd::Adopt(c) => adopt::run(rt.host(), &api, globals, emit, c).await,
            Cmd::Runner(c) => runner::run(&api, globals, emit, c).await,
            Cmd::Email(c) => email::run(&api, globals, emit, c).await,
            Cmd::Quota(c) => quota::run(&api, globals, emit, c).await,
        };
        outcome.map_err(|e| scope::admin_scope(args.command.scope(), &host, &settings, e))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a new subgroup shipping without a `--json` field table or with the
    /// wrong scope, both of which are invisible until someone hits them in anger. Walking the
    /// declared operations keeps `fields()` honest as the group grows.
    #[test]
    fn every_declared_operation_has_a_field_table() {
        for op in [
            user::OP_USER,
            org::OP_ORG,
            repo::OP_REPO,
            cron::OP_CRON,
            runner::OP_RUNNER,
            email::OP_EMAIL,
            quota::OP_GROUP,
            quota::OP_RULE,
        ] {
            assert!(
                !crate::cmd::support::fields::for_op(op).is_empty(),
                "{op} has no --json field table"
            );
        }
    }

    /// A read must not tell the operator to mint a `write:admin` token, and a write must not tell
    /// them `read:admin` will do — the second one costs them a second round trip through the
    /// token page, because Forgejo scopes cannot be widened after creation.
    #[test]
    fn reads_ask_for_read_admin_and_writes_for_write_admin() {
        let list = Cmd::Cron(cron::Cmd::List);
        assert_eq!(list.scope(), "read:admin");
        let run = Cmd::Cron(cron::Cmd::Run(cron::RunArgs {
            task: "update_mirrors".into(),
            yes: crate::args::YesArg { yes: true },
        }));
        assert_eq!(run.scope(), "write:admin");
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const USER: &str = r#"{"id":5,"login":"ada","full_name":"Ada L","email":"ada@forge.test","is_admin":false,"active":true,"visibility":"public"}"#;
    const ORG: &str =
        r#"{"id":6,"name":"acme","username":"acme","full_name":"Acme","visibility":"public"}"#;
    const REPO: &str = r#"{"id":7,"name":"widget","full_name":"acme/widget","private":false,"owner":{"id":6,"login":"acme"}}"#;
    const CRON: &str = r#"[{"name":"update_mirrors","schedule":"@every 10m","next":"2026-01-01T00:10:00Z","prev":"2026-01-01T00:00:00Z","exec_times":3}]"#;
    const RUNNERS: &str =
        r#"[{"id":2,"name":"r1","status":"online","labels":["ubuntu"],"version":"9.0.0"}]"#;
    const EMAILS: &str = r#"[{"email":"ada@forge.test","user_id":5,"username":"ada","primary":true,"verified":true}]"#;

    /// Human (piped), `--json <fields>`, `--jq` and bare `--json`, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let users = format!("[{USER}]");
        let fake = t::on(t::transport(), "GET", "/api/v1/admin/users", t::one_page(&users));
        let fake = t::on(fake, "POST", "/api/v1/admin/users", Canned::json(201, USER));
        let fake = t::on(fake, "PATCH", "/api/v1/admin/users/ada", Canned::json(200, USER));
        let fake = t::on(fake, "DELETE", "/api/v1/admin/users/ada", t::empty());
        let orgs = format!("[{ORG}]");
        let fake = t::on(fake, "GET", "/api/v1/admin/orgs", t::one_page(&orgs));
        let fake = t::on(fake, "POST", "/api/v1/admin/users/ada/orgs", Canned::json(201, ORG));
        let found = format!(r#"{{"ok":true,"data":[{REPO}]}}"#);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/search", move |c| {
            t::numbered(c, &found, r#"{"ok":true,"data":[]}"#)
        });
        let fake = t::on(fake, "POST", "/api/v1/admin/users/acme/repos", Canned::json(201, REPO));
        let fake = t::on(fake, "GET", "/api/v1/admin/cron", t::one_page(CRON));
        let fake = t::on(fake, "POST", "/api/v1/admin/cron/update_mirrors", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/admin/actions/runners", t::one_page(RUNNERS));
        let r1 = Canned::json(200, r#"{"id":2,"name":"r1","status":"idle"}"#);
        let fake = t::on(fake, "GET", "/api/v1/admin/actions/runners/2", r1);
        let fake = t::on(fake, "DELETE", "/api/v1/admin/actions/runners/2", t::empty());
        let fake = t::on(fake, "GET", "/api/v1/admin/emails", t::one_page(EMAILS));
        let fake = t::on(fake, "GET", "/api/v1/admin/emails/search", t::one_page(EMAILS));
        let unadopted = r#"["ada/restored","acme/leftover"]"#;
        let fake = t::on(fake, "GET", "/api/v1/admin/unadopted", t::one_page(unadopted));
        let fake = t::on(fake, "POST", "/api/v1/admin/unadopted/ada/restored", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/admin/unadopted/ada/restored", t::empty());

        let runs: [&[&str]; 34] = [
            &["admin", "user", "list"],
            &["admin", "user", "list", "--json", "login"],
            &["admin", "user", "list", "--jq", ".[].email"],
            &["admin", "user", "list", "--json"],
            &["admin", "user", "create", "ada", "--email", "ada@forge.test", "--password", "pw"],
            &[
                "admin",
                "user",
                "create",
                "ada",
                "--email",
                "a@f.test",
                "--password",
                "pw",
                "--json",
                "id",
            ],
            &["admin", "user", "edit", "ada", "--email", "ada@forge.test"],
            &["admin", "user", "edit", "ada", "--email", "ada@forge.test", "--jq", ".login"],
            &["admin", "user", "delete", "ada", "--yes"],
            &["admin", "user", "delete", "ada", "--yes", "--json", "id"],
            &["admin", "org", "list"],
            &["admin", "org", "list", "--json", "username"],
            &["admin", "org", "create", "acme", "--owner", "ada"],
            &["admin", "org", "create", "acme", "--owner", "ada", "--jq", ".id"],
            &["admin", "repo", "list"],
            &["admin", "repo", "list", "--json", "full_name"],
            &["admin", "repo", "create", "widget", "--owner", "acme"],
            &["admin", "repo", "create", "widget", "--owner", "acme", "--json", "id"],
            &["admin", "cron", "list"],
            &["admin", "cron", "list", "--jq", ".[].name"],
            &["admin", "cron", "run", "update_mirrors", "--yes"],
            &["admin", "cron", "run", "update_mirrors", "--yes", "--json", "x"],
            &["admin", "runner", "list"],
            &["admin", "runner", "list", "--json", "id,name"],
            &["admin", "runner", "delete", "2", "--yes"],
            &["admin", "email", "search"],
            &["admin", "email", "search", "--json", "email"],
            &["admin", "email", "search", "ada"],
            &["admin", "adopt", "list"],
            &["admin", "adopt", "list", "--jq", ".[0]"],
            &["admin", "adopt", "list", "--json", "x"],
            &["admin", "adopt", "list", "--json"],
            &["admin", "adopt", "adopt", "ada/restored", "--yes"],
            &["admin", "adopt", "delete", "ada/restored", "--yes"],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["admin", "user", "list"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
        let (printed, saved) = t::printed_and_saved(&["admin", "cron", "list"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
        let (printed, saved) =
            t::printed_and_saved(&["admin", "adopt", "list"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}
