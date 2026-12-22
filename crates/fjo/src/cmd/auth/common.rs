//! Shared plumbing for the setup surface (`auth`, `config`, `alias`, `completion`, `status`).
//!
//! It lives under `auth` because `auth login` is the command that forces the shape: every other
//! group may assume a configured host and reach for [`crate::runtime::Runtime`], while `auth
//! login` runs *before* a host exists and therefore has to assemble `Config`, `Hosts` and
//! `Credentials` by hand. Rather than have two ways to read the configuration directory, the
//! by-hand path is written once here and the rest of the setup surface uses it too.
//!
//! The general plumbing this once carried — the stderr note, the prompting gate, the
//! confirmation, the compiled `--json`/`--jq`/`--template` triad — now lives in
//! [`crate::cmd::support`]. What is left is the part that is genuinely about authentication.
//!
//! # The token never becomes a named `String`
//!
//! Every place a plaintext token exists is a `&str` passed straight into either an `Authorization`
//! header or [`forgejo_core::config::Credentials::store`], so there is no local binding for a
//! `grep` to find or a `Debug` to print.

use forgejo_core::config::secrets::{CredentialStore, Token};
use forgejo_core::config::{
    Config, Credentials, Env, EnvSecrets, HostEntry, HostKey, Hosts, StoredSigner,
};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Result, TokenSource};
use forgejo_core::http::{Auth, Client, Connection, Credentials as HttpCredentials};
use forgejo_core::oauth::StoredOauth;

use crate::global::GlobalOpts;
use crate::runtime::{Chosen, resolve_host};

/// The process environment as a `'static`, so [`Credentials`] can borrow it for the life of the
/// command. The same one [`crate::runtime`] reads, fallbacks included.
pub fn env() -> &'static dyn Env {
    &crate::env::PROCESS
}

/// `config.toml` plus `hosts.toml`, with `hosts.toml`'s load-time warnings already reported.
///
/// Deliberately *not* [`crate::runtime::Runtime`]: `Runtime::new` resolves a host and fails with
/// `no Forgejo host is set up yet`, which is exactly the state `auth login` exists to leave.
pub struct Setup {
    pub config: Config,
    pub hosts: Hosts,
}

impl Setup {
    pub fn load() -> Result<Self> {
        #[cfg(test)]
        if crate::runtime::testing::active() {
            let (config, hosts) = crate::runtime::testing::config()?;
            return Ok(Self { config, hosts });
        }
        let mut config = Config::load(env())?;
        let mut hosts = Hosts::load_at(&config.hosts_path())?;
        config.for_hosts(&hosts);
        for kind in hosts.take_warnings().into_iter().chain(config.unusable()) {
            warn(&forgejo_core::Error::new(kind));
        }
        Ok(Self { config, hosts })
    }

    /// The login to act as on `host`, or `None` when none is recorded there: a host adopted from
    /// the environment has only a token, which carries its own identity. A login asked for by
    /// name has to exist.
    pub fn login(&self, host: &HostKey, asked: Option<&str>) -> Result<Option<String>> {
        match asked {
            Some(_) => self.hosts.resolve_login(host, asked).map(Some),
            None => Ok(self.hosts.resolve_login(host, None).ok()),
        }
    }

    /// The host this command is about: the one a command that reads no checkout would use.
    ///
    /// `-R` and `$FJO_REPO` name repositories, and these commands are about an instance, so one
    /// that names another instance is refused. Going on would answer for a host the command line
    /// does not say, which for `auth token` prints the wrong server's token.
    pub fn choose(&mut self, globals: &GlobalOpts) -> Result<Chosen> {
        let chosen = resolve_host(globals.host.as_deref(), &mut self.hosts, env())?;
        same_host(globals, &self.hosts, &chosen.host)?;
        crate::runtime::settle_on(&self.hosts, &chosen.host);
        Ok(chosen)
    }

    /// `config.toml` alone, for a command that has no use for `hosts.toml`: one that does not
    /// load (not TOML, an instance saved twice) is then no reason for it to fail.
    pub fn load_config() -> Result<Config> {
        #[cfg(test)]
        if crate::runtime::testing::active() {
            return crate::runtime::testing::config().map(|(config, _)| config);
        }
        let config = Config::load(env())?;
        for kind in config.unusable() {
            warn(&forgejo_core::Error::new(kind));
        }
        Ok(config)
    }

    /// A fresh [`Credentials`] for `host`, honouring its stored `credential_store` preference.
    /// The environment's token is in it only when it is said to be for a host.
    pub fn credentials(&self, host: &HostKey, env_secrets_for: EnvSecrets) -> Credentials<'static> {
        Credentials::new(env())
            .with_preference(self.config.credential_store(Some(host.as_str())))
            .with_env_secrets_for(env_secrets_for)
    }
}

/// Refuses a `-R` or `$FJO_REPO` that names an instance other than `host`, the one an `auth`
/// command is about.
///
/// Which instance it names is asked of `hosts`, like everywhere else: two can share an address and
/// differ in the path prefix alone.
pub fn same_host(globals: &GlobalOpts, hosts: &Hosts, host: &HostKey) -> Result<()> {
    let Some((label, repo)) = crate::runtime::repo_with_host(globals, env()) else { return Ok(()) };
    if hosts.resolve_repo(&repo).is_ok_and(|on| on.as_ref() == Some(host)) {
        return Ok(());
    }
    let named = repo.host.map(|h| h.to_string()).unwrap_or_default();
    Err(crate::cmd::support::usage(format!(
        "{label} names a repository on {named}, but this command is about {host}; pass --host \
         {} to act on that instance, or drop {label}",
        forgejo_core::dry_run::shell_word(&named)
    )))
}

/// Report a survivable problem on stderr, keeping the remedy the renderer attaches to it.
pub fn warn(warning: &forgejo_core::Error) {
    crate::exit::warn(warning, crate::runtime::diagnostic_color());
}

/// Report what `creds` ran into for `host`, whose name the advice then has.
pub fn warn_of(creds: &mut Credentials<'_>, host: &HostKey) {
    for kind in creds.take_warnings() {
        warn(&forgejo_core::Error::new(kind).on_instance(host.as_str()));
    }
}

// ------------------------------------------------------------------------------ token check

/// A client for one host and one candidate token.
///
/// `source` is threaded through so a 401 can name *where* the rejected token came from — the
/// whole difference between "your token was rejected" and "the token in your keyring under
/// `fjo:me@git.example.org` was rejected".
pub fn client_for(
    hosts: &Hosts,
    entry: &HostEntry,
    token: &str,
    source: TokenSource,
    conn: &Connection,
) -> Result<Client> {
    crate::runtime::client_builder(
        hosts,
        &entry.url,
        HttpCredentials::new(Auth::token(token)),
        conn,
    )
    .token_source(source)
    .build()
}

/// A client for a resolved [`Credential`], sending the scheme that credential actually is.
///
/// The bug this prevents: checking an OAuth session with `Authorization: token <jwt>`. Forgejo
/// happens to accept that today because its parser tries a JWT parse first, so the mistake would
/// not show up until the day it stopped being true.
///
/// The passphrase of an encrypted SSH key is asked for when `may_prompt`.
pub fn client_for_kind(
    hosts: &Hosts,
    entry: &HostEntry,
    credential: &Credential,
    source: TokenSource,
    conn: &Connection,
    may_prompt: bool,
) -> Result<Client> {
    let auth = match credential {
        Credential::Pat(t) => Auth::token(t.expose()),
        Credential::Oauth(s) => Auth::bearer(s.expose_access()),
        Credential::Signed(s) => {
            Auth::Signed(s.signer(entry.name.as_str(), env(), || key_passphrase(may_prompt))?)
        }
    };
    crate::runtime::client_builder(hosts, &entry.url, HttpCredentials::new(auth), conn)
        .token_source(source)
        .build()
}

/// `GET /user`, which is the only honest test of a token.
///
/// Used by `login` to discover the login a token *actually* belongs to, and by `status` to answer
/// "does this still work?".
pub async fn whoami(client: &Client) -> Result<forgejo_model::User> {
    forgejo_client::ops::User::new(client).get_current().await
}

/// A resolved credential, whichever kind the store held.
///
/// Both `auth token` and `auth git-credential` read a credential and emit a secret, and both
/// must emit the *access token* for an OAuth session rather than the stored document — which
/// also carries the refresh token. Having one type with one `expose` is what keeps that from
/// being two independent chances to print the wrong thing.
pub enum Credential {
    Pat(Token),
    /// Boxed: `StoredOauth` is much the larger variant, and this is returned by value.
    Oauth(Box<StoredOauth>),
    /// The login signs its requests with an SSH key: there is no secret to hand out.
    Signed(StoredSigner),
}

impl Credential {
    /// Classify a stored value. A personal access token parses as neither document.
    pub fn new(token: Token) -> Self {
        if let Some(s) = StoredOauth::parse(token.expose()) {
            return Self::Oauth(Box::new(s));
        }
        match StoredSigner::parse(token.expose()) {
            Some(s) => Self::Signed(s),
            None => Self::Pat(token),
        }
    }

    /// The secret to hand to git or to print, which for an OAuth session is the access token and
    /// nothing else. `None` for a login that signs: it has none.
    pub fn secret(&self) -> Option<&str> {
        match self {
            Self::Pat(t) => Some(t.expose()),
            Self::Oauth(s) => Some(s.expose_access()),
            Self::Signed(_) => None,
        }
    }

    /// The kind as `auth status` and `hosts.toml` name it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pat(_) => "pat",
            Self::Oauth(_) => "oauth2",
            Self::Signed(_) => SIGNED_KIND,
        }
    }

    pub fn session(&self) -> Option<&StoredOauth> {
        match self {
            Self::Oauth(s) => Some(s),
            Self::Pat(_) | Self::Signed(_) => None,
        }
    }
}

/// [`Credential::kind`] of a login that signs its requests with an SSH key.
pub const SIGNED_KIND: &str = "ssh-signature";

/// The way out for a login on `host` that signs, when something needs a token. A login holds one
/// credential per account, so the token replaces the key: said, so that following the advice does
/// not end the signing unannounced.
pub fn token_instead(host: &HostKey) -> String {
    let login = Command::new("auth login").with_host(host.as_str()).flag("--with-token");
    format!("log in with a token (`{login}`), which replaces the SSH-key login")
}

/// The passphrase of an encrypted SSH key, asked for on the terminal; `None` when nobody can be.
pub fn key_passphrase(may_prompt: bool) -> Result<Option<secrecy::SecretString>> {
    if !may_prompt {
        return Ok(None);
    }
    crate::cmd::support::interact::secret_with_help(
        crate::cmd::support::interact::Needed::Value("the SSH key's passphrase"),
        "SSH key passphrase:",
        Some("input is masked"),
    )
    .map(|s| Some(s.into()))
}

/// A human label for a credential store, as `auth status` and `auth login` print it.
///
/// The file store's mode is part of the label on purpose: a user who silently fell back to it
/// needs to know the token is on disk, and that it is not world-readable.
pub fn store_label(store: CredentialStore) -> &'static str {
    match store {
        CredentialStore::Keyring => "the operating system keyring",
        CredentialStore::File => "hosts.toml (mode 0600)",
        CredentialStore::Env => "an environment variable",
    }
}

/// Which store a [`TokenSource`] came out of.
///
/// `Credentials::store` returns the source rather than the store kind, and the source is the
/// authoritative answer to "where did it actually end up?" — the *cached* `credential_store` in
/// `hosts.toml` can lag behind a fallback that has just happened.
pub fn store_of(source: &TokenSource) -> CredentialStore {
    match source {
        TokenSource::Keyring { .. } => CredentialStore::Keyring,
        TokenSource::File { .. } => CredentialStore::File,
        // `Flag` cannot be a *stored* source; treat it as the environment, which is the other
        // read-only one. Reachable only if a future `TokenSource` variant is added.
        TokenSource::Env { .. } | TokenSource::Flag => CredentialStore::Env,
    }
}

/// Where a token was just put, as a full sentence fragment for `auth login`'s report.
///
/// Separate from [`store_label`] because the useful detail differs per store: for the keyring it is
/// the entry name (so `secret-tool` can find it), and for the file it is the path *and* the mode
/// (so a user who fell back knows the token is on disk and who can read it).
pub fn stored_in(source: &TokenSource) -> String {
    match source {
        TokenSource::Keyring { entry } => {
            format!("the operating system keyring, entry {entry}")
        }
        TokenSource::File { path } => format!("{} at mode 0600", path.display()),
        TokenSource::Env { var } => format!("${var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    }
}

/// Where a token came from, as a short phrase. Never contains the token itself.
pub fn source_label(source: &TokenSource) -> String {
    match source {
        TokenSource::Keyring { entry } => format!("keyring entry {entry}"),
        TokenSource::File { path } => path.display().to_string(),
        TokenSource::Env { var } => format!("${var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a store label that names the file but not its mode, so a user who fell
    /// back to the file store has no idea whether their token is world-readable.
    #[test]
    fn every_store_label_says_where_the_token_is() {
        assert!(store_label(CredentialStore::File).contains("0600"));
        assert!(store_label(CredentialStore::Keyring).contains("keyring"));
        assert!(store_label(CredentialStore::Env).contains("environment"));
    }

    /// The token must never appear in a source label; only the place that holds it.
    #[test]
    fn a_source_label_names_the_place_not_the_secret() {
        assert_eq!(
            source_label(&TokenSource::Env { var: "FORGEJO_TOKEN".to_owned() }),
            "$FORGEJO_TOKEN"
        );
        assert_eq!(
            source_label(&TokenSource::Keyring { entry: "fjo:me@h".to_owned() }),
            "keyring entry fjo:me@h"
        );
    }
}
