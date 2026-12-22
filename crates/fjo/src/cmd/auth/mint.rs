//! `fjo auth login --with-password --create-token`: an API token made with the account's
//! password, stored as a pasted one is.
//!
//! Forgejo makes a token for a login and password alone (`/users/{user}/tokens`), with the code
//! of an account that has two factors. Both go to the instance being logged in to, in the one
//! client made here, and are dropped with it. Nothing prints the token: it goes from the
//! server's answer to the credential store.

use std::str::FromStr;

use forgejo_client::ops::User;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Auth, Client, Credentials, RetryPolicy};
use forgejo_core::types::scope::join;
use forgejo_core::types::{Access, Scope};
use forgejo_model::CreateAccessTokenOption;
use secrecy::{ExposeSecret, SecretString};

use super::common::{self, Setup};
use super::login::{Args, Target, store_token};
use super::web_password;
use crate::args::Refusal;
use crate::cmd::support;
use crate::global::GlobalOpts;

/// The name a token is given on its account: not empty, which Forgejo would take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenName(String);

impl TokenName {
    /// `fjo-<machine>-<UTC time>`, to the millisecond: Forgejo refuses a name the account has
    /// used, and listing them first would take another request with the password.
    fn generated(now: jiff::Timestamp) -> Self {
        Self(format!("fjo-{}-{}", machine_name(), now.strftime("%Y%m%d-%H%M%S-%3f")))
    }
}

impl FromStr for TokenName {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        match s.trim() {
            "" => Err(Refusal::new("a token name cannot be empty")),
            name => Ok(Self(name.to_owned())),
        }
    }
}

/// This machine's short name, to tell the token by: letters, digits and `-`; `host` for none.
fn machine_name() -> String {
    let env = common::env();
    let full = env
        .get("HOSTNAME")
        .or_else(|| env.get("COMPUTERNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_default();
    let short = full.trim().split('.').next().unwrap_or_default();
    let name: String = short.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if name.is_empty() { "host".to_owned() } else { name.to_ascii_lowercase() }
}

/// What a token gets when no scope is named: write on everything but `admin`. Forgejo makes no
/// token without a scope.
const DEFAULT_SCOPES: &[&str] = &[
    "write:activitypub",
    "write:issue",
    "write:misc",
    "write:notification",
    "write:organization",
    "write:package",
    "write:repository",
    "write:user",
];

/// The scopes to ask for, and what to say about them when they are not those named.
///
/// `read:user` is always there: a login is checked with `GET /user`, and a token without it would
/// be made, refused, and left on the account.
fn scopes_for(named: &[Scope]) -> (Vec<Scope>, Option<String>) {
    if named.is_empty() {
        let scopes: Vec<Scope> = DEFAULT_SCOPES.iter().copied().map(Scope::from).collect();
        let said = format!("note: no --scopes given; the token gets {}", join(&scopes));
        return (scopes, Some(said));
    }
    let needed = Scope::new(Access::Read, "user");
    let mut scopes = named.to_vec();
    if scopes.iter().any(|s| s.satisfies(&needed)) {
        return (scopes, None);
    }
    scopes.push(needed);
    let said = format!(
        "note: read:user is added, which fjo needs to check whose token it is; the token gets {}",
        join(&scopes)
    );
    (scopes, Some(said))
}

/// A token just made: its value, its name, and the login it is for.
struct Minted {
    token: SecretString,
    login: String,
}

pub(super) fn run(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    mut target: Target,
) -> Result<()> {
    let user = web_password::ask_user(globals.login.as_deref(), target.interactive, "")?;
    let (scopes, said) = scopes_for(&args.scopes);
    if let Some(said) = said {
        // Without a terminal too: a script should see what its token can do.
        support::warn(&said);
    }
    let name =
        args.token_name.clone().unwrap_or_else(|| TokenName::generated(jiff::Timestamp::now()));
    let again = Command::new("auth login --with-password --create-token")
        .with_host(target.key.as_str())
        .with_login(&user);
    let password = target.before_sending(&mut setup, "the password and the token", |t| {
        web_password::read_password(
            t.interactive,
            &format!("Password for {user}:"),
            &format!("no password: pipe one in with `printf '%s' \"$PASS\" | {again}`"),
        )
    })?;

    let minted = mint(globals, &setup, &target, &user, &password, &name, &scopes)?;
    // The account's own login, by another case or an email address: the same account, so no
    // `--login` was ignored.
    if user != minted.login {
        support::warn(&format!("note: this login is saved as {}", minted.login));
    }
    let stored = store_token(globals, args, setup, &target, &minted.token, scopes, None);
    stored.map_err(|e| {
        e.with_hint(format!(
            "the token {} was made and is not saved here; delete it at {}",
            name.0, target.settings_url
        ))
    })?;
    support::warn(&format!("note: the token is named {} on the account", name.0));
    Ok(())
}

/// Make the token, asking once for a two-factor code when the account has them and `--otp` gave
/// none.
fn mint(
    globals: &GlobalOpts,
    setup: &Setup,
    target: &Target,
    user: &str,
    password: &SecretString,
    name: &TokenName,
    scopes: &[Scope],
) -> Result<Minted> {
    let attempt = |otp: Option<&str>| {
        let mut creds = Credentials::new(Auth::basic(user, password.expose_secret()));
        if let Some(code) = otp {
            creds = creds.with_otp(code);
        }
        // No retries: a password is not sent again unasked.
        let client =
            crate::runtime::client_builder(&setup.hosts, &target.url, creds, &target.connection)
                .retry(RetryPolicy::none())
                .build()?;
        crate::runtime::block_on_value(mint_with(&client, name, scopes))
    };
    match attempt(globals.otp.as_deref()) {
        Err(e)
            if globals.otp.is_none() && matches!(e.kind(), ErrorKind::TwoFactorRequired { .. }) =>
        {
            attempt(Some(&web_password::ask_code(target.interactive)?))
        }
        other => other,
    }
}

/// `POST /users/{login}/tokens` on a password-authenticated `client`. The login is asked of
/// `GET /user`: an email address signs in as well, and that route knows accounts by login alone.
async fn mint_with(client: &Client, name: &TokenName, scopes: &[Scope]) -> Result<Minted> {
    let login = User::new(client).get_current().await?.login;
    let body = CreateAccessTokenOption {
        name: name.0.clone(),
        scopes: Some(scopes.iter().map(ToString::to_string).collect()),
        repositories: None,
    };
    let made = support::token::create(client, support::token::By::Password, &login, &body)
        .await
        .map_err(|e| {
            if name_in_use(&e) {
                support::usage(format!(
                    "{login} already has a token named {}; choose another name with --token-name",
                    name.0
                ))
            } else {
                e
            }
        })?;
    Ok(Minted { token: made.sha1.into(), login })
}

/// Whether the account already has a token by that name (`CreateAccessToken`,
/// `routers/api/v1/utils/access_token.go`).
fn name_in_use(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::Validation { server_message: Some(m), .. }
        if m.contains("name has been used already"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_name_says_the_machine_and_the_time() {
        let now: jiff::Timestamp = "2026-12-18T09:08:07.042Z".parse().unwrap();
        let TokenName(name) = TokenName::generated(now);
        let host = name.strip_prefix("fjo-").and_then(|n| n.strip_suffix("-20261218-090807-042"));
        let host = host.unwrap_or_else(|| panic!("{name}"));
        assert!(!host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert!("  ".parse::<TokenName>().is_err());
    }

    /// Bug this prevents: an area Forgejo gains (or `admin`) missing from, or slipping into, what
    /// a token gets unasked; and a token made without `read:user`, which no login can check, left
    /// on the account.
    #[test]
    fn a_token_gets_what_was_named_and_read_user() {
        let (default, said) = scopes_for(&[]);
        let areas: Vec<String> = forgejo_core::types::scope::KNOWN_AREAS
            .iter()
            .filter(|a| **a != "admin")
            .map(|a| format!("write:{a}"))
            .collect();
        assert_eq!(default.iter().map(ToString::to_string).collect::<Vec<_>>(), areas);
        assert!(said.unwrap().contains("write:repository"));

        let named = |s: &[&str]| scopes_for(&s.iter().map(|s| Scope::from(*s)).collect::<Vec<_>>());
        assert_eq!(named(&["write:user"]), (vec!["write:user".into()], None));
        let (scopes, said) = named(&["write:repository"]);
        assert_eq!(scopes, ["write:repository".into(), "read:user".into()]);
        assert!(said.unwrap().contains("read:user is added"));
    }
}
