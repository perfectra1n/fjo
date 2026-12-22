//! `fjo admin user` — accounts on the instance.
//!
//! Creating an account is the single thing an instance operator does most often, and it is the one
//! `tea admin users create` already covers, so this is the one place in the group where there is
//! prior art to match rather than invent.
//!
//! # Why `edit` builds its own request body
//!
//! `PATCH /admin/users/{username}` is a partial update on the wire: Forgejo's own option struct
//! uses pointers, so a key that is *absent* means "leave it alone". The generated
//! `EditUserOption` cannot express absence — every field is a plain `bool`/`String`/`i64` with
//! `#[serde(default)]`, so all of them serialise on every request. Handing the typed method a
//! struct built from flags would therefore send, among other things:
//!
//! ```text
//! "max_repo_creation": 0            the account may now create no repositories
//! "hide_email": false              the account's email address is now public
//! "allow_create_organization": false
//! ```
//!
//! …for a command line that only said `--full-name "Ada Lovelace"`. That is silent, unrecoverable
//! damage to somebody else's account, so `edit` assembles a body containing **only** the keys the
//! operator named and sends it through [`forgejo_core::http::Client`] directly.
//!
//! Two guards keep that from rotting: `EDIT_KEYS` is checked against `EditUserOption`'s own
//! serialisation by a test, so a spec rename fails the build rather than silently sending a key
//! Forgejo ignores; and a second test asserts the hand-built path is byte-identical to the one the
//! generated method produces.
//!
//! **The emitter has since been fixed**: an optional PATCH body field is now `Option<T>` with
//! `skip_serializing_if`, so a default `EditUserOption` serialises to `{}` rather than to a full
//! set of zero values. The hand-built body stays because it is also how this command expresses
//! "the operator did not mention this key", and because the two guards above are what would
//! catch a regression — but it is no longer working around a missing feature.
//!
//! # Passwords never need to be typed on the command line
//!
//! `create` and `edit` take `--password-file FILE` (`-` reads the first line of stdin) beside
//! `--password`, which still works but lands in shell history and says so. `create` with neither
//! asks twice on a terminal, and otherwise refuses naming `--password-file` (stdin is read only
//! when `--password-file -` asks for it); `edit` never asks, because an
//! edit that did not name a password must not change it.
//!
//! # Keys
//!
//! `admin user key` manages the SSH keys of *another* account; `fjo user ssh-key` manages your
//! own. `admin user email` and `admin user token` are to `fjo user email` and `fjo user token` the
//! same.

mod email;
mod key;
mod token;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::forgejo_model::{CreateUserOption, RenameUserOption, User, VisibilityMode};
use forgejo_core::error::Result;
use forgejo_core::http::{Request, encode};
use serde_json::{Map, Value};

use crate::args::{Switch, UserArg, UserSort, YesArg, open_enum};
use crate::cmd::renamed;
use crate::cmd::support::interact::{Ask, InDryRun, Needed, SecretAsk, SecretSource};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, FieldTable, FileArg, Interact, Shape, WebUrl};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;

pub const OP_USER: &str = "adminSearchUsers";

/// Every key `edit` is willing to send.
///
/// Exists for the test that checks it against `EditUserOption`'s serialised field names, in both
/// directions: a key that is not on the generated option is a key Forgejo will ignore, and a
/// silently ignored `--admin` reports success and changes nothing. `#[cfg(test)]` because the
/// production path builds its keys from the flags directly — this is the list that says what those
/// keys are *allowed* to be.
#[cfg(test)]
const EDIT_KEYS: &[&str] = &[
    "active",
    "admin",
    "allow_create_organization",
    "allow_git_hook",
    "allow_import_local",
    "description",
    "email",
    "full_name",
    "location",
    "login_name",
    "max_repo_creation",
    "must_change_password",
    "password",
    "prohibit_login",
    "restricted",
    "source_id",
    "visibility",
    "website",
];

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the accounts on this instance
    List(ListArgs),

    /// Show one account as an administrator sees it: email, role, sign-in state, last sign-in
    View(ViewArgs),

    /// Create an account, and optionally make it a site administrator
    ///
    /// The account can sign in immediately, unless --prohibit-login. Its password
    /// must be changed at first web sign-in unless --no-must-change-password is set.
    Create(CreateArgs),

    /// Change an account, touching only the settings you name
    ///
    /// Unspecified settings are unchanged.
    Edit(EditArgs),

    /// Rename an account; its repositories move with it
    ///
    /// The old login leads to the new one on the web and in the API, for whoever may see the
    /// account, until somebody else takes it. Git may not follow it, so change every remote that
    /// has it; those of a checkout this runs in are listed.
    Rename(RenameArgs),

    /// Remove an account from this instance
    ///
    /// Forgejo refuses by default if the account still owns repositories or packages. --purge
    /// deletes those too, and there is no undo.
    Delete(DeleteArgs),

    /// SSH keys of another account
    ///
    /// `fjo user ssh-key` manages your own.
    #[command(subcommand)]
    Key(key::Cmd),

    /// Email addresses of another account
    ///
    /// `fjo user email` manages your own, and `fjo admin email search` finds whose an address is.
    #[command(subcommand)]
    Email(email::Cmd),

    /// Access tokens of another account, without its password
    ///
    /// `fjo user token` manages the ones of an account whose password you have.
    #[command(subcommand)]
    Token(token::Cmd),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only accounts whose external authentication name matches
    #[arg(long, value_name = "NAME")]
    pub login_name: Option<String>,

    /// Only accounts from this authentication source id
    #[arg(long, value_name = "ID")]
    pub source_id: Option<i64>,

    /// Only accounts with two-factor authentication enabled
    #[arg(long = "2fa")]
    pub two_factor: bool,

    /// Ordering: oldest, newest, alphabetically, reversealphabetically, recentupdate, leastupdate
    #[arg(long, value_name = "ORDER", value_parser = open_enum::<UserSort>(), hide_possible_values = true)]
    pub sort: Option<UserSort>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The account's login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,

    /// Open the account's page in the site administration, in the browser, instead
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct RenameArgs {
    /// The account's current login, or `@me`
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,

    /// The login it should have
    #[arg(value_name = "NEW-USERNAME", value_parser = crate::args::account_name)]
    pub new_username: String,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// The account name people will type
    #[arg(value_name = "USERNAME", value_parser = crate::args::account_name)]
    pub username: String,

    /// The account's email address; Forgejo requires one and refuses duplicates
    #[arg(long, value_name = "EMAIL")]
    pub email: String,

    /// The initial password, inline (it lands in shell history; prefer --password-file).
    /// Without either, asked for twice on a terminal; off one, --password-file is required.
    #[arg(long, value_name = "PASSWORD")]
    pub password: Option<String>,

    /// Read the initial password from the first line of a file; `-` reads stdin
    #[arg(long = "password-file", value_name = "FILE", conflicts_with = "password")]
    pub password_file: Option<FileArg>,

    /// Display name
    #[arg(long, value_name = "NAME")]
    pub full_name: Option<String>,

    /// Make the account a site administrator
    #[arg(long)]
    pub admin: bool,

    /// Close the account's sign-in, by a request sent right after the one that creates it
    #[arg(long)]
    pub prohibit_login: bool,

    /// Restrict the account: it can only see repositories it is explicitly given access to
    #[arg(long)]
    pub restricted: bool,

    /// Let the account keep the password you set, rather than choosing its own at first sign-in
    #[arg(long)]
    pub no_must_change_password: bool,

    /// Accepted for clarity; this is already the default
    #[arg(long, conflicts_with = "no_must_change_password")]
    pub must_change_password: bool,

    /// Email the account about its creation
    #[arg(long)]
    pub send_notify: bool,

    /// Profile visibility: public, limited or private
    #[arg(long, value_name = "MODE", value_parser = open_enum::<VisibilityMode>(), hide_possible_values = true)]
    pub visibility: Option<VisibilityMode>,

    /// Authentication source id, for an externally authenticated account
    #[arg(long, value_name = "ID")]
    pub source_id: Option<i64>,

    /// The name to authenticate with against that source
    #[arg(long, value_name = "NAME")]
    pub login_name: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,

    /// Grant site administrator
    #[arg(long, overrides_with = "no_admin")]
    pub admin: bool,
    /// Revoke site administrator
    #[arg(long, overrides_with = "admin")]
    pub no_admin: bool,

    /// Allow the account to sign in
    #[arg(long, overrides_with = "deactivate")]
    pub activate: bool,
    /// Stop the account signing in, without deleting anything
    #[arg(long, overrides_with = "activate")]
    pub deactivate: bool,

    /// Refuse this account's sign-ins outright
    #[arg(long, overrides_with = "allow_login")]
    pub prohibit_login: bool,
    /// Undo --prohibit-login
    #[arg(long, overrides_with = "prohibit_login")]
    pub allow_login: bool,

    /// Restrict the account to repositories it is explicitly given access to
    #[arg(long, overrides_with = "unrestrict")]
    pub restrict: bool,
    /// Undo --restrict
    #[arg(long, overrides_with = "restrict")]
    pub unrestrict: bool,

    /// New email address
    #[arg(long, value_name = "EMAIL")]
    pub email: Option<String>,

    /// New display name
    #[arg(long, value_name = "NAME")]
    pub full_name: Option<String>,

    /// New password, inline (it lands in shell history; prefer --password-file). The account is
    /// not asked to change it again unless you say so.
    #[arg(long, value_name = "PASSWORD")]
    pub password: Option<String>,

    /// Read the new password from the first line of a file; `-` reads stdin
    #[arg(long = "password-file", value_name = "FILE", conflicts_with = "password")]
    pub password_file: Option<FileArg>,

    /// Require a password change at the next web sign-in
    #[arg(long)]
    pub must_change_password: bool,

    /// How many repositories the account may create; -1 means the instance default
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub max_repo_creation: Option<i64>,

    /// Profile visibility: public, limited or private
    #[arg(long, value_name = "MODE", value_parser = open_enum::<VisibilityMode>(), hide_possible_values = true)]
    pub visibility: Option<VisibilityMode>,

    /// Free-text description on the profile
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Profile location
    #[arg(long, value_name = "TEXT")]
    pub location: Option<String>,

    /// Profile website
    #[arg(long, value_name = "URL")]
    pub website: Option<String>,

    /// Let the account create Git hooks, which run on the server
    #[arg(long, overrides_with = "no_allow_git_hook")]
    pub allow_git_hook: bool,
    /// Undo --allow-git-hook
    #[arg(long, overrides_with = "allow_git_hook")]
    pub no_allow_git_hook: bool,

    /// Let the account import repositories from the server's own disk
    #[arg(long, overrides_with = "no_allow_import_local")]
    pub allow_import_local: bool,
    /// Undo --allow-import-local
    #[arg(long, overrides_with = "allow_import_local")]
    pub no_allow_import_local: bool,

    /// Let the account create organizations
    #[arg(long, overrides_with = "no_allow_create_organization")]
    pub allow_create_organization: bool,
    /// Stop the account creating organizations
    #[arg(long, overrides_with = "allow_create_organization")]
    pub no_allow_create_organization: bool,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[arg(value_name = "USERNAME")]
    pub username: UserArg,

    /// Also delete everything the account owns: repositories, packages, comments
    #[arg(long)]
    pub purge: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) | Cmd::View(_) | Cmd::Create(_) | Cmd::Edit(_) => FieldTable::Op(OP_USER),
        Cmd::Rename(_) | Cmd::Delete(_) => FieldTable::REPORTS,
        Cmd::Key(c) => key::fields(c),
        Cmd::Email(c) => email::fields(c),
        Cmd::Token(c) => token::fields(c),
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::List(_) | Cmd::View(_) => false,
        Cmd::Create(_) | Cmd::Edit(_) | Cmd::Rename(_) | Cmd::Delete(_) => true,
        Cmd::Key(c) => key::writes(c),
        Cmd::Email(c) => email::writes(c),
        Cmd::Token(c) => token::writes(c),
    }
}

/// Checks that need nothing but the command line, so a contradiction is a usage error before
/// any credential is looked up.
pub fn check(cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::Rename(a) if a.username.login() == Some(a.new_username.as_str()) => {
            Err(support::usage(format!(
                "{} is already called that; give the login it should have instead",
                a.username
            )))
        }
        Cmd::List(_)
        | Cmd::View(_)
        | Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Rename(_)
        | Cmd::Delete(_)
        | Cmd::Key(_)
        | Cmd::Email(_)
        | Cmd::Token(_) => Ok(()),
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
        Cmd::View(a) => view(rt, api, emit, a).await,
        Cmd::Create(a) => {
            create(api, emit, a, support::can_prompt(rt), support::Reach::of(globals)).await
        }
        Cmd::Edit(a) => edit(api, emit, a).await,
        Cmd::Rename(a) => rename(rt, api, emit, a, support::Reach::of(globals)).await,
        Cmd::Delete(a) => delete(api, emit, a).await,
        Cmd::Key(c) => key::run(api, globals, emit, c).await,
        Cmd::Email(c) => email::run(api, globals, emit, c).await,
        Cmd::Token(c) => token::run(rt, api, globals, emit, c).await,
    }
}

async fn list(api: &Api, globals: &GlobalOpts, emit: &mut Emit, args: &ListArgs) -> Result<()> {
    let mut q = forgejo_client::query::AdminSearchUsersQuery::default();
    if let Some(n) = &args.login_name {
        q = q.with_login_name(n);
    }
    if let Some(id) = args.source_id {
        q = q.with_source_id(id);
    }
    if args.two_factor {
        q = q.with_is_2_fa_enabled(true);
    }
    if let Some(s) = &args.sort {
        q = q.with_sort(s.as_str());
    }

    let ops = api.admin();
    let users = support::fetch(globals, support::Window::new(globals), ops.search_users(&q), |p| {
        ops.search_users_page(&q, p)
    })
    .await?;
    let shown = users.counted("accounts");
    let users = users.items;
    emit.list(&users, shown, |table| {
        table.headers(["LOGIN", "EMAIL", "ROLE", "STATE", "LAST LOGIN"]);
        for u in &users {
            table.row([
                u.login.clone(),
                u.email.clone(),
                if u.is_admin { "admin" } else { "user" }.to_owned(),
                state_of(u),
                support::render::rfc3339(u.last_login.as_ref()),
            ]);
        }
    })
}

async fn view(rt: &Runtime, api: &Api, emit: &mut Emit, args: &ViewArgs) -> Result<()> {
    let user = api.user().get(&args.username.resolve(api).await?).await?;
    if args.web {
        let page = WebUrl::root(rt).segment("admin")?.segment("users")?;
        return Interact::of(rt).open(&page.segment(&user.id.to_string())?);
    }
    emit.one(&user, |t| {
        detail(t, &user);
        t.row(["created".to_owned(), support::render::rfc3339(user.created.as_ref())]);
        t.row(["last_login".to_owned(), support::render::rfc3339(user.last_login.as_ref())]);
    })
}

/// Rename after saying what moves with the account.
///
/// Forgejo moves every repository with its owner, and redirects the old name only until another
/// account takes it, so the confirmation names how many repositories that is.
async fn rename(
    rt: &Runtime,
    api: &Api,
    emit: &mut Emit,
    args: &RenameArgs,
    reach: support::Reach<'_>,
) -> Result<()> {
    // The account as the server spells it: a former name leads to the account, not to a rename.
    let username = api.user().get(&args.username.resolve(api).await?).await?.login;
    if username == args.new_username {
        return Err(support::usage(format!(
            "{username} is already called that; give the login it should have instead"
        )));
    }
    if !args.yes.given() {
        let repos = renamed::repository_count(api, &username).await?;
        support::confirm(
            args.yes,
            support::Action::Fragment(&format!(
                "rename the account {username} to {}; {repos} move to {}/…",
                args.new_username, args.new_username
            )),
        )?;
    }
    let body = RenameUserOption { new_username: args.new_username.clone() };
    let new = &args.new_username;
    api.admin().rename_user(&username, &body).await?;
    emit.done(&renamed::done(&username, new));
    renamed::warn_of_old_name(rt, &username, new, reach);
    Ok(())
}

/// Create, then — only if asked — follow up.
///
/// `CreateUserOption` has neither `admin` nor `prohibit_login`, so `--admin` and
/// `--prohibit-login` are genuinely a second request, sent together as one PATCH. Doing it here
/// rather than making the operator run two commands is the whole point of the porcelain layer, and
/// the ordering is the safe one: an account that exists but was not promoted is easy to fix, while
/// the reverse is not expressible.
/// `reach` is how the retry a half-done create prints reaches this instance.
async fn create(
    api: &Api,
    emit: &mut Emit,
    args: &CreateArgs,
    may_prompt: bool,
    reach: support::Reach<'_>,
) -> Result<()> {
    let password = password(
        emit.term(),
        args.password.as_deref(),
        args.password_file.as_ref(),
        Some(may_prompt),
    )?;

    let body = CreateUserOption {
        created_at: None,
        email: Some(args.email.clone()),
        full_name: args.full_name.clone(),
        login_name: args.login_name.clone(),
        // Defaulted the other way round from the API: the operator typed this password, so the
        // account should not keep it.
        must_change_password: Some(!args.no_must_change_password),
        password: Some(password),
        restricted: Some(args.restricted),
        send_notify: Some(args.send_notify),
        source_id: args.source_id,
        username: args.username.clone(),
        visibility: args.visibility.as_ref().map(ToString::to_string),
    };

    let mut user = api.admin().create_user(&body).await?;
    emit.done(&format!("created account {}", user.login));

    let after = AfterCreate { admin: args.admin, prohibit_login: args.prohibit_login };
    let mut ended = Ok(());
    if let Some(patch) = after.patch() {
        match send_patch(api, &args.username, patch).await {
            Ok(changed) => {
                user = changed;
                for done in after.done(&user.login) {
                    emit.done(&done);
                }
            }
            Err(e) => ended = Err(after.unfinished(e, &user.login, reach)),
        }
    }

    // The account is there whatever failed after it.
    support::print_and_end(ended, || emit.one(&user, |t| detail(t, &user)))
}

/// The follow-up PATCH a create needs, for what `CreateUserOption` cannot carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AfterCreate {
    admin: bool,
    prohibit_login: bool,
}

impl AfterCreate {
    /// The keys to send, or `None` when there is nothing to follow up.
    fn patch(self) -> Option<Map<String, Value>> {
        let mut p = Map::new();
        if self.admin {
            p.insert("admin".to_owned(), Value::Bool(true));
        }
        if self.prohibit_login {
            p.insert("prohibit_login".to_owned(), Value::Bool(true));
        }
        (!p.is_empty()).then_some(p)
    }

    /// A follow-up that failed, as what it is: the account exists, without the settings that
    /// were asked for. With `--prohibit-login` that means the account **can sign in**, which
    /// the error says in so many words, with the command that finishes the job.
    fn unfinished(
        self,
        e: forgejo_core::Error,
        login: &str,
        reach: support::Reach<'_>,
    ) -> forgejo_core::Error {
        let (step, flags): (String, &[&str]) = match (self.prohibit_login, self.admin) {
            (true, true) => (
                format!(
                    "prohibit sign-in ({login} CAN sign in now) and make {login} a site \
                         administrator"
                ),
                &["--prohibit-login", "--admin"],
            ),
            (true, false) => {
                (format!("prohibit sign-in ({login} CAN sign in now)"), &["--prohibit-login"])
            }
            (false, _) => ("make it a site administrator".to_owned(), &["--admin"]),
        };
        let mut steps = Steps::default();
        steps.done(format!("account {login} was created"));
        let retry = reach.command("admin user edit").operand(login).flags(flags.iter().copied());
        steps.failed(step, e, [retry.into()])
    }

    /// What the follow-up did, one note each.
    fn done(self, login: &str) -> Vec<String> {
        let mut notes = Vec::new();
        if self.admin {
            notes.push(format!("made {login} a site administrator"));
        }
        if self.prohibit_login {
            notes.push(format!("prohibited {login} from signing in"));
        }
        notes
    }
}

async fn edit(api: &Api, emit: &mut Emit, args: &EditArgs) -> Result<()> {
    let mut patch = patch_from(args);
    // Only a password the command line named, from the flag or its file; an edit never asks.
    if args.password.is_some() || args.password_file.is_some() {
        let password =
            password(emit.term(), args.password.as_deref(), args.password_file.as_ref(), None)?;
        patch.insert("password".to_owned(), Value::String(password));
    }
    if patch.is_empty() {
        return Err(support::usage(format!(
            "nothing to change on {}; name at least one setting, e.g. --full-name or --admin",
            args.username
        )));
    }
    let changed: Vec<&str> = patch.keys().map(String::as_str).collect();
    let username = args.username.resolve(api).await?;
    let user = send_patch(api, &username, patch.clone()).await?;
    emit.done(&format!("updated {} ({})", user.login, changed.join(", ")));
    emit.one(&user, |t| detail(t, &user))
}

async fn delete(api: &Api, emit: &mut Emit, args: &DeleteArgs) -> Result<()> {
    let username = args.username.resolve(api).await?;
    let what = if args.purge {
        format!("delete {username} and everything it owns — there is no undo")
    } else {
        format!("delete the account {username}")
    };
    support::confirm(args.yes, support::Action::Fragment(&what))?;

    let q = forgejo_client::query::AdminDeleteUserQuery::default().with_purge(args.purge);
    api.admin().delete_user(&username, &q).await?;
    emit.done(&format!("deleted {username}"));
    Ok(())
}

// ------------------------------------------------------------------------------- the PATCH

/// Only the keys the operator named, apart from the password, which [`edit`] reads and adds. See
/// the module comment for why this is not the typed option.
fn patch_from(args: &EditArgs) -> Map<String, Value> {
    let mut p = Map::new();
    for (key, on, off) in [
        ("admin", args.admin, args.no_admin),
        ("active", args.activate, args.deactivate),
        ("prohibit_login", args.prohibit_login, args.allow_login),
        ("restricted", args.restrict, args.unrestrict),
        ("allow_git_hook", args.allow_git_hook, args.no_allow_git_hook),
        ("allow_import_local", args.allow_import_local, args.no_allow_import_local),
        (
            "allow_create_organization",
            args.allow_create_organization,
            args.no_allow_create_organization,
        ),
    ] {
        if let Some(value) = Switch::from_flags(on, off).get() {
            p.insert(key.to_owned(), Value::Bool(value));
        }
    }
    if args.must_change_password {
        p.insert("must_change_password".to_owned(), Value::Bool(true));
    }
    for (key, value) in [
        ("email", args.email.as_deref()),
        ("full_name", args.full_name.as_deref()),
        ("visibility", args.visibility.as_ref().map(VisibilityMode::as_str)),
        ("description", args.description.as_deref()),
        ("location", args.location.as_deref()),
        ("website", args.website.as_deref()),
    ] {
        if let Some(v) = value {
            p.insert(key.to_owned(), Value::String(v.to_owned()));
        }
    }
    if let Some(n) = args.max_repo_creation {
        p.insert("max_repo_creation".to_owned(), Value::from(n));
    }
    p
}

/// The path the generated `Admin::edit_user` builds. Pinned by a test against the real method, so
/// a spec change that moves the route cannot leave this behind.
fn edit_path(username: &str) -> Result<String> {
    Ok(format!("/admin/users/{}", encode::seg(username)?))
}

async fn send_patch(api: &Api, username: &str, patch: Map<String, Value>) -> Result<User> {
    let req = Request::patch(edit_path(username)?).json_body(&Value::Object(patch))?;
    api.client().json(req).await
}

// -------------------------------------------------------------------------------- presentation

/// The password a create or edit sends: `--password` (with a note that it lands in shell
/// history), then `--password-file` (its first line), then — on a create only, `ask` being
/// `Some(may_prompt)` — asked for twice on a terminal. Stdin is read only when
/// `--password-file -` says so: with no terminal and no flag, the answer is a usage error naming
/// `--password-file`, never a read of whatever happens to be on stdin.
///
/// Under a dry run nothing is read or asked: the request it would travel in is withheld.
fn password(
    term: &Term,
    inline: Option<&str>,
    file: Option<&FileArg>,
    ask: Option<bool>,
) -> Result<String> {
    if inline.is_some() {
        support::note(
            term,
            "note: --password puts the password in your shell history; prefer --password-file",
        );
    }
    let given = inline.map(SecretSource::Value).or_else(|| {
        file.map(|file| SecretSource::File {
            flag: "--password-file",
            file,
            shape: Shape::FirstLine,
        })
    });
    let may_ask = ask.unwrap_or(false) && support::interact::prompting(None).allowed();
    if given.is_none() && !may_ask && !crate::session::previews_writes() {
        return Err(support::usage(MISSING_PASSWORD));
    }
    support::interact::read_secret(
        given,
        &SecretAsk {
            may_prompt: may_ask,
            needed: Needed::Flag("--password-file"),
            prompt: "Initial password:",
            missing: MISSING_PASSWORD,
            piped: Shape::FirstLine,
            ask: Ask::Confirmed,
            in_dry_run: InDryRun::Mask,
        },
    )
}

/// The refusal for a create with no password and nobody to ask.
const MISSING_PASSWORD: &str = "creating an account needs a password, and fjo cannot ask for one \
                                here; pass --password-file FILE (`-` reads one line of stdin)";

/// The words an operator scans for: whether the account can sign in at all.
fn state_of(u: &User) -> String {
    let mut flags: Vec<&str> = Vec::new();
    if !u.active {
        flags.push("inactive");
    }
    if u.prohibit_login {
        flags.push("login-prohibited");
    }
    if u.restricted {
        flags.push("restricted");
    }
    if flags.is_empty() { "ok".to_owned() } else { flags.join("+") }
}

fn detail(table: &mut Table, u: &User) {
    table.row(["login".to_owned(), u.login.clone()]);
    table.row(["id".to_owned(), u.id.to_string()]);
    table.row(["email".to_owned(), u.email.clone()]);
    table.row(["full_name".to_owned(), u.full_name.clone()]);
    table.row(["site_admin".to_owned(), u.is_admin.to_string()]);
    table.row(["state".to_owned(), state_of(u)]);
    table.row(["visibility".to_owned(), u.visibility.clone()]);
    if !u.login_name.is_empty() {
        table.row(["login_name".to_owned(), u.login_name.clone()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use forgejo_client::forgejo_model::EditUserOption;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    fn blank_edit(username: &str) -> EditArgs {
        EditArgs {
            username: username.parse::<UserArg>().unwrap(),
            admin: false,
            no_admin: false,
            activate: false,
            deactivate: false,
            prohibit_login: false,
            allow_login: false,
            restrict: false,
            unrestrict: false,
            email: None,
            full_name: None,
            password: None,
            password_file: None,
            must_change_password: false,
            max_repo_creation: None,
            visibility: None,
            description: None,
            location: None,
            website: None,
            allow_git_hook: false,
            no_allow_git_hook: false,
            allow_import_local: false,
            no_allow_import_local: false,
            allow_create_organization: false,
            no_allow_create_organization: false,
        }
    }

    /// **The bug this whole module is shaped around.** `EditUserOption` has no `Option` fields, so
    /// serialising one sends every key. A `PATCH` built that way from `--full-name` alone would
    /// also send `max_repo_creation: 0` (the account may now create no repositories) and
    /// `hide_email: false` (its address is now public) — silent damage to somebody else's account.
    #[test]
    fn a_patch_carries_only_the_settings_that_were_named() {
        let mut args = blank_edit("ada");
        args.full_name = Some("Ada Lovelace".to_owned());
        let patch = patch_from(&args);
        assert_eq!(patch.keys().collect::<Vec<_>>(), vec!["full_name"]);

        // The generated option now agrees, which it did not before the request-body `Presence`
        // policy landed: a field nobody named is omitted rather than sent as its zero value.
        let typed = serde_json::to_value(EditUserOption {
            full_name: Some("Ada Lovelace".to_owned()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(typed, serde_json::json!({"full_name": "Ada Lovelace"}));
    }

    /// `--admin`/`--no-admin` and friends have to reach the wire as `true` *and* `false`, not as
    /// "present or absent": revoking site administrator is exactly as important as granting it.
    #[test]
    fn paired_flags_send_both_polarities() {
        let mut on = blank_edit("ada");
        on.admin = true;
        on.deactivate = true;
        on.unrestrict = true;
        let p = patch_from(&on);
        assert_eq!(p["admin"], serde_json::json!(true));
        assert_eq!(p["active"], serde_json::json!(false));
        assert_eq!(p["restricted"], serde_json::json!(false));

        // `-1` means "the instance default" and must survive as a negative number, which is why
        // the flag allows a hyphen value.
        let mut n = blank_edit("ada");
        n.max_repo_creation = Some(-1);
        assert_eq!(patch_from(&n)["max_repo_creation"], serde_json::json!(-1));
    }

    /// Every `--x`/`--no-x` pair is read as a [`Switch`]: the last one typed wins, as `gh` reads
    /// them, rather than the pair being a conflict.
    #[test]
    fn the_last_of_a_flag_pair_wins() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: EditArgs,
        }
        let parse = |words: &[&str]| {
            let argv =
                std::iter::once("t").chain(std::iter::once("ada")).chain(words.iter().copied());
            patch_from(&<Harness as clap::Parser>::try_parse_from(argv).unwrap().args)
        };
        for (words, key, want) in [
            (&["--admin", "--no-admin"][..], "admin", false),
            (&["--deactivate", "--activate"][..], "active", true),
            (&["--allow-login", "--prohibit-login"][..], "prohibit_login", true),
            (&["--allow-git-hook", "--no-allow-git-hook"][..], "allow_git_hook", false),
            (&["--no-allow-import-local", "--allow-import-local"][..], "allow_import_local", true),
        ] {
            assert_eq!(parse(words)[key], serde_json::json!(want), "{words:?}");
        }
    }

    /// Bug this prevents: a spec rename leaving `EDIT_KEYS` pointing at a key Forgejo ignores, so
    /// `--admin` reports success and changes nothing.
    #[test]
    fn every_key_edit_can_send_exists_on_the_generated_option() {
        let mut everything = blank_edit("ada");
        everything.admin = true;
        everything.deactivate = true;
        everything.prohibit_login = true;
        everything.restrict = true;
        everything.must_change_password = true;
        everything.email = Some("a@b".into());
        everything.full_name = Some("A".into());
        everything.allow_git_hook = true;
        everything.no_allow_import_local = true;
        everything.allow_create_organization = true;
        everything.visibility = Some(VisibilityMode::Private);
        everything.description = Some("d".into());
        everything.location = Some("l".into());
        everything.website = Some("w".into());
        everything.max_repo_creation = Some(3);
        for key in patch_from(&everything).keys() {
            assert!(EDIT_KEYS.contains(&key.as_str()), "{key} is not declared in EDIT_KEYS");
        }

        // ...and every key in EDIT_KEYS survives a round trip through the generated option.
        //
        // Round-tripped rather than read off `EditUserOption::default()`, which is how this used
        // to work: an unset request-body field is no longer serialized, so the default is now
        // `{}`. The round trip is the better check anyway — models carry no
        // `deny_unknown_fields`, so a key the spec renamed away is silently dropped on the way
        // in and is therefore missing on the way back out.
        let every_key = serde_json::json!({
            "active": true,
            "admin": true,
            "allow_create_organization": true,
            "allow_git_hook": true,
            "allow_import_local": true,
            "description": "d",
            "email": "a@b",
            "full_name": "A",
            "location": "l",
            "login_name": "ada",
            "max_repo_creation": 3,
            "must_change_password": true,
            "password": "p",
            "prohibit_login": false,
            "restricted": false,
            "source_id": 1,
            "visibility": "private",
            "website": "w",
        });
        // The literal above cannot drift from EDIT_KEYS without failing here first.
        assert_eq!(
            every_key.as_object().unwrap().keys().map(String::as_str).collect::<Vec<_>>(),
            EDIT_KEYS
        );

        let model: EditUserOption = serde_json::from_value(every_key).unwrap();
        let round_tripped = serde_json::to_value(&model).unwrap();
        for key in EDIT_KEYS {
            assert!(
                round_tripped.get(*key).is_some(),
                "EditUserOption has no {key:?} field any more"
            );
        }
    }

    /// Bug this prevents: the hand-built PATCH path drifting from the generated route, which would
    /// 404 only for `edit` while every other admin command kept working.
    #[tokio::test]
    async fn the_hand_built_patch_path_matches_the_generated_one() {
        let fake = Arc::new(testing::on_fn(
            FakeTransport::new(),
            "PATCH",
            "/api/v1/admin/users/od%2Fd",
            |_| Canned::json(200, r#"{"login":"od/d"}"#),
        ));
        let api = testing::api(fake.clone());

        // The generated method, then ours. A name needing percent-encoding is the case where a
        // hand-built path is most likely to diverge.
        api.admin().edit_user("od/d", &EditUserOption::default()).await.unwrap();
        send_patch(&api, "od/d", Map::new()).await.unwrap();

        let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
        assert_eq!(paths[0], paths[1], "generated and hand-built paths must agree");
    }

    /// Bug this prevents: `edit` with no flags issuing an empty PATCH, which succeeds and reports
    /// a change that did not happen.
    #[tokio::test]
    async fn edit_with_nothing_to_change_is_a_usage_error() {
        let api = testing::api(Arc::new(FakeTransport::new()));
        let buf = crate::output::capture::Buffer::default();
        let globals = GlobalOpts::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        let e = edit(&api, &mut emit, &blank_edit("ada")).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--admin"), "{e}");
    }

    /// `--admin` on `create` is two requests, because `CreateUserOption` has no `admin` field.
    /// Both must happen, in that order, and the second must carry only `admin`.
    #[tokio::test]
    async fn create_with_admin_promotes_in_a_second_request() {
        let fake = testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/admin/users",
            Canned::json(201, r#"{"login":"ada","is_admin":false}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/admin/users/ada",
            Canned::json(200, r#"{"login":"ada","is_admin":true}"#),
        ));
        let api = testing::api(fake.clone());
        let args = CreateArgs {
            username: "ada".into(),
            email: "ada@example.invalid".into(),
            password: Some("hunter2hunter2".into()),
            password_file: None,
            full_name: None,
            admin: true,
            prohibit_login: false,
            restricted: false,
            no_must_change_password: false,
            must_change_password: false,
            send_notify: false,
            visibility: None,
            source_id: None,
            login_name: None,
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            create(&api, &mut emit, &args, false, support::Reach::of(&globals)).await.unwrap();
        }

        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        let created: Value = serde_json::from_str(&calls[0].body_str()).unwrap();
        assert_eq!(created["username"], serde_json::json!("ada"));
        // The operator typed this password, so the account must be made to change it.
        assert_eq!(created["must_change_password"], serde_json::json!(true));
        assert_eq!(
            serde_json::from_str::<Value>(&calls[1].body_str()).unwrap(),
            serde_json::json!({"admin": true}),
            "the promotion must not carry anything else"
        );
    }

    /// Bug this prevents: prompting for a password in CI and hanging the job, or reading
    /// whatever a CI step left on stdin as the password. Off a terminal, with no flag, the
    /// refusal names `--password-file` and nothing is read.
    #[test]
    fn a_missing_password_off_a_terminal_names_the_flag() {
        let e = password(&Term::piped(), None, None, Some(false)).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--password-file"), "{e}");
        crate::session::begin(&GlobalOpts { no_input: true, ..GlobalOpts::default() });
        let e = password(&Term::piped(), None, None, Some(true)).unwrap_err();
        crate::session::begin(&GlobalOpts::default());
        assert!(e.to_string().contains("--password-file"), "{e}");
    }

    /// Bug this prevents: `admin user create --dry-run` without `--password` telling the user to
    /// find a terminal, or reading a file, for a password the dry run would never send.
    #[test]
    fn a_dry_run_needs_no_password() {
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        let gone = FileArg::Path("/no/such/password".into());
        let masked = password(&Term::piped(), None, Some(&gone), Some(false));
        let asked = password(&Term::piped(), None, None, Some(false));
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(masked.unwrap(), forgejo_core::http::redact::MASK);
        assert_eq!(asked.unwrap(), forgejo_core::http::redact::MASK);
    }

    /// The file's first line is the password, so a file written by `echo` works; the value
    /// reaches the request body and nothing that is printed.
    #[test]
    fn password_file_is_read_and_never_echoed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "s3cret-pass\nsecond line\n").unwrap();
        let file = path.display().to_string();
        let fake = testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/admin/users",
            Canned::json(201, r#"{"login":"ada"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/admin/users/ada",
            Canned::json(200, r#"{"login":"ada"}"#),
        ));
        let argv = ["admin", "user", "create", "ada", "--email", "a@x", "--password-file", &file];
        let (result, out) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
        result.unwrap();
        assert_eq!(testing::body(&fake, "POST", "/api/v1/admin/users")["password"], "s3cret-pass");
        assert!(!out.contains("s3cret"), "{out}");

        let argv = ["admin", "user", "edit", "ada", "--password-file", &file];
        let (result, out) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "PATCH", "/api/v1/admin/users/ada"),
            serde_json::json!({"password": "s3cret-pass"})
        );
        assert!(!out.contains("s3cret"), "{out}");
        // The masking that keeps it out of `--debug` and a dry-run report keys on the name.
        assert!(forgejo_core::http::redact::is_sensitive_body_key("password", Some("x")));
    }

    /// `CreateUserOption` carries neither setting, so both ride one follow-up PATCH.
    #[test]
    fn create_with_prohibit_login_and_admin_sends_one_follow_up_patch() {
        let both = AfterCreate { admin: true, prohibit_login: true };
        assert_eq!(
            both.patch().map(Value::Object),
            Some(serde_json::json!({"admin": true, "prohibit_login": true}))
        );
        assert_eq!(AfterCreate { admin: false, prohibit_login: false }.patch(), None);
        let fake = testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/admin/users",
            Canned::json(201, r#"{"login":"ada"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/admin/users/ada",
            Canned::json(200, r#"{"login":"ada","prohibit_login":true}"#),
        ));
        let argv = [
            "admin",
            "user",
            "create",
            "ada",
            "--email",
            "a@x",
            "--password",
            "pw",
            "--admin",
            "--prohibit-login",
        ];
        let (result, _) = testing::run_captured(&argv, Arc::clone(&fake), testing::checkout);
        result.unwrap();
        assert_eq!(testing::calls(&fake, "PATCH", "/api/v1/admin/users/ada").len(), 1);
    }

    /// **Security.** `--prohibit-login` is a second request; when it fails, the account exists
    /// and can sign in. The error must say so, exit 1, and give the command that closes it.
    #[test]
    fn a_failed_prohibit_login_says_the_account_can_sign_in() {
        let fake = testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/admin/users",
            Canned::json(201, r#"{"login":"ada"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/admin/users/ada",
            Canned::json(500, r#"{"message":"database is locked"}"#),
        ));
        let argv = [
            "admin",
            "user",
            "create",
            "ada",
            "--email",
            "a@x",
            "--password",
            "pw",
            "--prohibit-login",
        ];
        let json = [&argv[..], &["--jq", ".login"]].concat();
        let (result, printed) = testing::run_captured(&json, Arc::clone(&fake), testing::checkout);
        result.unwrap_err();
        assert_eq!(printed, "ada\n", "the account is there");
        // A filter that fails on the account does not take the place of what the PATCH met.
        let bad = [&argv[..], &["--jq", "error(\"bad\")"]].concat();
        let said = testing::run_both(&bad, &fake, testing::checkout);
        let e = said.result.unwrap_err();
        assert_eq!(e.exit_code(), 7, "{e}");
        assert!(format!("{e:?}").contains("ada CAN sign in now"), "{e:?}");
        assert!(said.err.contains("could not print what was done: "), "{}", said.err);
        assert!(!said.err.contains("succeeded"), "{}", said.err);
        let (result, printed) = testing::run_captured(&argv, fake, testing::checkout);
        assert!(printed.contains("ada"), "{printed:?}");
        let e = result.unwrap_err();
        // The exit class of what stopped it: a server error's.
        assert_eq!(e.exit_code(), 7, "{e}");
        let shown =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(shown.contains("ada CAN sign in now"), "{shown}");
        assert!(
            shown.contains("fjo admin user edit ada --host forge.test --prohibit-login"),
            "{shown}"
        );
        assert!(shown.contains("database is locked"), "{shown}");
        // The failed request is kept, as the error alone would have shown it.
        assert!(shown.contains("request: PATCH /api/v1/admin/users/ada"), "{shown}");
    }

    #[test]
    fn allow_toggles_map_to_their_fields() {
        let mut args = blank_edit("ada");
        args.allow_git_hook = true;
        args.no_allow_import_local = true;
        args.no_allow_create_organization = true;
        assert_eq!(
            Value::Object(patch_from(&args)),
            serde_json::json!({
                "allow_git_hook": true,
                "allow_import_local": false,
                "allow_create_organization": false,
            })
        );
    }

    #[test]
    fn view_reads_the_account_by_name() {
        let user = r#"{"id":5,"login":"ada","email":"ada@x","is_admin":true,"active":true,"last_login":"2026-01-02T03:04:05Z"}"#;
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/users/ada",
            Canned::json(200, user),
        ));
        let (result, out) = testing::run_captured(
            &["admin", "user", "view", "ada"],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.contains("ada@x") && out.contains("2026-01-02"), "{out}");
        let (result, out) = testing::run_captured(
            &["admin", "user", "view", "ada", "--json", "login,is_admin"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            serde_json::json!({"login": "ada", "is_admin": true})
        );
    }

    /// Bug this prevents: a rename to the same name being sent, which Forgejo answers as
    /// a success, and being reported as a rename.
    #[test]
    fn rename_refuses_the_same_name_without_a_request() {
        let fake = Arc::new(FakeTransport::new());
        let (result, _) = testing::run_captured(
            &["admin", "user", "rename", "ada", "ada", "--yes"],
            Arc::clone(&fake),
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// Bug this prevents: an account's former name, which still leads to it, "renamed" to the name
    /// the account has.
    #[test]
    fn rename_of_a_former_name_to_the_present_one_is_refused() {
        let ada = Canned::json(200, r#"{"id":5,"login":"ada"}"#);
        let fake = Arc::new(testing::on(FakeTransport::new(), "GET", "/api/v1/users/augusta", ada));
        let (result, _) = testing::run_captured(
            &["admin", "user", "rename", "augusta", "ada", "--yes"],
            Arc::clone(&fake),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("already called that"), "{e}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());
    }

    /// The confirmation says how many repositories move, from the listing's total.
    #[tokio::test]
    async fn rename_confirms_naming_the_repository_count() {
        let fake = testing::on_fn(FakeTransport::new(), "GET", "/api/v1/users/ada/repos", |_| {
            Canned::json(200, r#"[{"id":1}]"#).with_header("x-total-count", "3")
        });
        let api = testing::api(Arc::new(fake));
        assert_eq!(renamed::repository_count(&api, "ada").await.unwrap(), "its 3 repositories");
    }

    /// The rename is one request naming the new login, and the repositories are counted only for
    /// the question `--yes` answers.
    #[test]
    fn rename_sends_the_new_login() {
        let ada = Canned::json(200, r#"{"id":5,"login":"ada"}"#);
        let fake = testing::on(FakeTransport::new(), "GET", "/api/v1/users/ada", ada);
        let fake =
            Arc::new(testing::on(fake, "POST", "/api/v1/admin/users/ada/rename", testing::empty()));
        let (result, _) = testing::run_captured(
            &["admin", "user", "rename", "ada", "lovelace", "--yes"],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "POST", "/api/v1/admin/users/ada/rename"),
            serde_json::json!({"new_username": "lovelace"})
        );
    }

    #[test]
    fn the_list_view_says_whether_an_account_can_sign_in() {
        let users: Vec<User> = serde_json::from_str(
            r#"[{"login":"root","email":"root@x","is_admin":true,"active":true},
                {"login":"ada","email":"ada@x","active":false},
                {"login":"eve","email":"eve@x","active":true,"prohibit_login":true,
                 "restricted":true}]"#,
        )
        .unwrap();
        let out = testing::emitted(
            &GlobalOpts::default(),
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::tty(90),
            |e| {
                e.list(
                    &users,
                    crate::cmd::support::Shown::counted("accounts").total(Some(3)),
                    |table| {
                        table.headers(["LOGIN", "EMAIL", "ROLE", "STATE", "LAST LOGIN"]);
                        for u in &users {
                            table.row([
                                u.login.clone(),
                                u.email.clone(),
                                if u.is_admin { "admin" } else { "user" }.to_owned(),
                                state_of(u),
                                String::new(),
                            ]);
                        }
                    },
                )
            },
        );
        insta::assert_snapshot!(out);
    }
}
