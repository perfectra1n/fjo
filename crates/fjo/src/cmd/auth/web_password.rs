//! `fjo auth login --with-password` — the sign-in that yields a web session.
//!
//! # Why a password at all, when everything else here takes a token
//!
//! Forgejo's web routes accept no token. The only credential they take is a session cookie, and
//! the only way to get the first one is to sign in the way a browser does. This is the single
//! place in `fjo` that handles a password, and it does not keep it: what is stored is the
//! *remember token* Forgejo issues, which is revocable from the web UI and lapses on its own.
//!
//! # Secrecy
//!
//! A plaintext credential is never bound to a named `String` here. The password is a
//! [`SecretString`] from the prompt (or stdin) on, exposed only to what sends it, and is dropped.

use forgejo_core::config::{EnvSecrets, Grant, HostKey, Slot};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::Connection;
use secrecy::{ExposeSecret, SecretString};

use forgejo_core::web::{LoginStep, WebClient, WebCredential, login, session};

use crate::cmd::auth::common::{Setup, warn};
use crate::cmd::support::usage;
use crate::global::GlobalOpts;

pub struct Ctx<'a> {
    pub key: HostKey,
    pub url: String,
    pub interactive: bool,
    /// The global `--otp`, when the user supplied one up front.
    pub otp: Option<&'a str>,
    /// The global `--login`. Non-interactively this is the only way to name the account, which
    /// is the shape CI needs: `--login bot < password-file`.
    pub login: Option<&'a str>,
    /// How to reach the instance; see [`crate::runtime::connection`].
    pub connection: Connection,
}

pub fn run(globals: &GlobalOpts, mut setup: Setup, ctx: Ctx<'_>) -> Result<()> {
    let client = crate::runtime::web_client(&setup.hosts, &ctx.url, &ctx.connection)?;
    let export = Command::new("auth export --web").with_host(&ctx.key.to_string());
    let in_ci =
        format!(" In CI, prefer setting FJO_WEB_SESSION from a session exported with `{export}`.");
    let user = ask_user(ctx.login, ctx.interactive, &in_ci)?;

    let cred = crate::runtime::block_on_value(sign_in(&client, &user, &ctx));
    let cred = cred?;

    // Verify before storing, the same contract `auth login` has for a token: a credential that
    // cannot actually mint a session is one that would fail later, somewhere else, with less
    // context than here.
    let cred = crate::runtime::block_on_value(session::renew(&client, cred))?;

    store(&mut setup, &ctx.key, &cred)?;

    let when = cred.remember_expires_at.strftime("%Y-%m-%d");
    let mut emit = crate::cmd::support::Emit::plain(globals);
    emit.line(&format!(
        "✓ web session for {} on {} stored; it lapses on {when}",
        cred.user, ctx.key
    ))?;
    let renew = Command::new("auth login --with-password")
        .with_host(&ctx.key.to_string())
        .with_login(&cred.user);
    emit.line(&format!("  renew it with `{renew}`"))
}

/// The two legs of a sign-in, with the second only when Forgejo asks for it.
async fn sign_in(client: &WebClient, user: &str, ctx: &Ctx<'_>) -> Result<WebCredential> {
    let now = jiff::Timestamp::now();
    let password = read_password(
        ctx.interactive,
        "Password:",
        "no password: pipe one in, or run this on a terminal",
    )?;
    let step = login::password(client, user, password.expose_secret(), now).await?;

    match step {
        LoginStep::Done(cred) => Ok(*cred),
        LoginStep::TotpRequired { state } => {
            let code = match ctx.otp {
                Some(c) => c.to_owned(),
                None => ask_code(ctx.interactive)?,
            };
            match login::totp(client, user, code.trim(), &state, now).await? {
                LoginStep::Done(cred) => Ok(*cred),
                // `totp` already turns a second prompt into a failure; this arm cannot be
                // reached, and an error beats an `unreachable!`.
                LoginStep::TotpRequired { .. } => Err(Error::new(ErrorKind::WebLoginFailed {
                    host: ctx.key.to_string(),
                    reason: Some("the two-factor code was not accepted".to_owned()),
                })),
            }
        }
    }
}

/// The account's two-factor code, which `--otp` did not give.
pub(super) fn ask_code(interactive: bool) -> Result<String> {
    if !interactive {
        return Err(usage("this account needs a two-factor code: pass it with --otp <CODE>"));
    }
    crate::cmd::support::interact::ask(
        crate::cmd::support::interact::Needed::Flag("--otp"),
        "Two-factor code:",
        None,
    )
    .map(|code| code.trim().to_owned())
}

/// The account to sign in as: `login`, or the question. `otherwise` is said after the refusal
/// when it may not be asked.
pub(super) fn ask_user(login: Option<&str>, interactive: bool, otherwise: &str) -> Result<String> {
    if let Some(named) = login {
        return Ok(named.to_owned());
    }
    if !interactive {
        return Err(usage(format!(
            "no username to sign in as: pass --login USER, or run this on a terminal.{otherwise}"
        )));
    }
    crate::cmd::support::interact::ask(
        crate::cmd::support::interact::Needed::Flag("--login"),
        "Username:",
        None,
    )
    .map(|s| s.trim().to_owned())
}

/// Hidden on a terminal, a line from stdin otherwise, so CI can pipe one in.
///
/// Signing in sends the password for real (the leaves that do it refuse a dry run as a whole), so
/// it is read even in a dry run ([`InDryRun::Read`](crate::cmd::support::interact::InDryRun::Read))
/// rather than masked.
pub(super) fn read_password(
    interactive: bool,
    prompt: &str,
    missing: &str,
) -> Result<SecretString> {
    use crate::cmd::support::interact::{Ask, InDryRun, Needed, SecretAsk, read_secret};
    read_secret(
        None,
        &SecretAsk {
            may_prompt: interactive,
            needed: Needed::Value("the password"),
            prompt,
            missing,
            piped: crate::cmd::support::Shape::FirstLine,
            ask: Ask::Once,
            in_dry_run: InDryRun::Read,
        },
    )
    .map(SecretString::from)
}

pub(crate) fn store(setup: &mut Setup, key: &HostKey, cred: &WebCredential) -> Result<()> {
    let mut creds = setup.credentials(key, EnvSecrets::default());
    let doc = cred.to_json()?;
    setup.hosts.logged_in(key, &cred.user);
    creds.store_in(&mut setup.hosts, key, &cred.user, Slot::Web, &doc, Grant::default())?;
    for kind in creds.take_warnings() {
        warn(&forgejo_core::Error::new(kind));
    }
    setup.hosts.save_if_dirty()
}
