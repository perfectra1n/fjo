//! `fjo auth export --web` and `fjo auth import --web` — moving a session between machines.
//!
//! # Why the remember token and not the session cookie
//!
//! The session lapses in about a day (`SESSION_LIFE_TIME`, 86400 by default). Exporting that
//! alone gives a CI job that works this afternoon and fails tomorrow — the worst failure shape,
//! because it looks like a regression in whatever changed most recently rather than an expiry.
//! The whole document goes, and the receiving machine mints its own sessions from the remember
//! token for the rest of its ~31 days.
//!
//! # Why only `--web`
//!
//! API tokens are deliberately not exportable. `FJO_TOKEN` with a scoped token created in the
//! web UI is already the better CI story, and an exported one would lose the `scopes` recorded
//! on the login — which is the only reason an `InsufficientScope` error can say what the token
//! actually has instead of `unknown`.
//!
//! # The two guards, and what they are protecting against
//!
//! This value authenticates the **whole account** for about a month and cannot be scoped the way
//! a token can. So export refuses a terminal unless forced — a full-account credential scrolling
//! into scrollback is how one ends up in a screen recording — and its warning goes to stderr,
//! never stdout, so `| gh secret set` stays a clean pipe.

use clap::Args as ClapArgs;
use forgejo_core::config::Slot;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::web::{WebCredential, session};

use crate::cmd::auth::common::{Setup, warn};
use crate::cmd::auth::web_password;
use crate::cmd::support::{self, usage};
use crate::global::GlobalOpts;
use crate::runtime::Chosen;

#[derive(Debug, ClapArgs)]
pub struct ExportArgs {
    /// Export the web session (the only kind that can be moved)
    #[arg(long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ImportArgs {
    /// Import a web session document, read from stdin
    #[arg(long)]
    pub web: bool,
}

pub fn export(globals: &GlobalOpts, args: &ExportArgs) -> Result<()> {
    require_web(globals, args.web, "export")?;
    let mut setup = Setup::load()?;
    let (Chosen { host: key, env_secrets_for, .. }, login) = resolve(&mut setup, globals)?;

    let mut creds = setup.credentials(&key, env_secrets_for);
    let found = creds.secret(&mut setup.hosts, &key, &login, Slot::Web)?;
    for kind in creds.take_warnings() {
        warn(&forgejo_core::Error::new(kind));
    }
    let cred = found
        .as_ref()
        .and_then(|t| WebCredential::parse(t.expose()))
        .ok_or_else(|| Error::new(ErrorKind::WebSessionMissing { host: key.to_string() }))?;

    // A terminal is not a destination for this. `--force` is the flag that already means
    // "yes, really write that to my terminal" everywhere else in the tool.
    if crate::output::tty::stdout_is_terminal() && !globals.force {
        return Err(usage(format!(
            "refusing to print a web session to the terminal: it authenticates the whole {} \
             account until {}, and cannot be scoped. Pipe it (`| gh secret set FJO_WEB_SESSION`), \
             redirect it, or pass --force if you really want it on screen.",
            cred.user,
            cred.remember_expires_at.strftime("%Y-%m-%d")
        )));
    }

    // stderr, so stdout stays a clean pipe.
    support::warn(&format!(
        "warning: this is a full-account credential for {} on {}, valid until {}. It cannot be \
         scoped like a token; prefer a dedicated account for CI.",
        cred.user,
        key,
        cred.remember_expires_at.strftime("%Y-%m-%d")
    ));
    support::Emit::plain(globals).line(&cred.to_export_json()?)
}

pub fn import(globals: &GlobalOpts, args: &ImportArgs) -> Result<()> {
    require_web(globals, args.web, "import")?;
    let mut setup = Setup::load()?;
    setup.hosts.may_save()?;
    let (Chosen { host: key, .. }, _) = resolve(&mut setup, globals)?;
    let url = setup.hosts.get(&key).map(|e| e.url.clone()).ok_or_else(|| {
        Error::new(ErrorKind::UnknownHost { given: key.to_string(), known: setup.hosts.known() })
    })?;

    let reach = support::Reach::of(globals);
    let export = reach.without_sudo("auth export --web");
    let import = reach.without_sudo("auth import --web");
    let raw = crate::cmd::support::interact::piped_stdin(&format!(
        "pipe the session document in: `{export} | {import}` on the same machine, or from a file \
         with `< session.json`"
    ))?;
    let cred = WebCredential::parse(raw.trim()).ok_or_else(|| {
        usage(format!(
            "that does not look like a session document. Produce one with `{export}` on a machine \
             that is signed in."
        ))
    })?;

    // Verify before storing, the same contract login and import share: filing away a credential
    // that cannot mint a session moves the failure somewhere with less context.
    let conn = crate::runtime::connection(globals, &setup.config, setup.hosts.get(&key))?;
    let client = crate::runtime::web_client(&setup.hosts, &url, &conn)?;
    let cred = crate::runtime::block_on_value(session::renew(&client, cred))?;

    web_password::store(&mut setup, &key, &cred)?;
    crate::cmd::support::Emit::plain(globals).line(&format!(
        "✓ web session for {} on {key} imported; it lapses on {}",
        cred.user,
        cred.remember_expires_at.strftime("%Y-%m-%d")
    ))
}

/// `--web` is required rather than defaulted, so that a future second kind cannot silently
/// change what a bare `fjo auth export` means in someone's script.
fn require_web(globals: &GlobalOpts, web: bool, verb: &str) -> Result<()> {
    if web {
        return Ok(());
    }
    Err(usage(format!(
        "say what to {verb}: `{}`. API tokens are not transferable this way; use a scoped token \
         in FJO_TOKEN for CI instead.",
        support::Reach::of(globals).without_sudo(&format!("auth {verb}")).flag("--web")
    )))
}

/// Host and login exactly as every other `auth` subcommand resolves them, so that
/// `--host`/`--login` mean here what they mean in `fjo auth token`.
fn resolve(setup: &mut Setup, globals: &GlobalOpts) -> Result<(Chosen, String)> {
    let chosen = setup.choose(globals)?;
    let login = setup.hosts.resolve_login(&chosen.host, globals.login.as_deref())?;
    Ok((chosen, login))
}
