//! Everything a command needs, assembled once.
//!
//! [`Runtime`] is the seam between the global flags and the runtime crate: it resolves the
//! host, finds a credential, builds a [`Client`], and works out where output is going.
//!
//! # The host comes from repository resolution, not from `active`
//!
//! One [`Client`] speaks to one host, and it is built here — so the host has to be *final* here.
//! It therefore comes from [`resolve_repo`], the same call that decides the repository, because
//! the checkout's remotes are part of that decision and `hosts.toml`'s `active` is only its last
//! resort. See the [`forgejo_core::context`] module docs for the full precedence.
//!
//! Resolving the host independently of the repository is what this arrangement exists to
//! prevent, and it is not a hypothetical: asking [`Hosts::resolve_host`] directly took the slug
//! from the checkout's remote and the host from `active`, so `fjo pr list` in a clone of
//! `code.example/them/proj` sent `GET /repos/them/proj/pulls` to whichever host `fjo auth
//! switch` had last selected. The 404 was the *good* case; had that instance held a repository
//! of the same name, the command would have answered confidently about the wrong repository on
//! the wrong server, with `--debug` naming the host it chose and nothing naming the one it was
//! asked about.
//!
//! So resolution is no longer deferred in full. [`Runtime::repo`] keeps its cell — commands that
//! need the repository still ask for it, and the cell is pre-filled here when resolution
//! succeeded, so the `git` subprocesses are spent once rather than twice. The one path that
//! still skips them entirely is an explicit `--host`/`$FJO_HOST`/`$FORGEJO_HOST`, which outranks
//! anything resolution could find and is how CI names its host.
//!
//! # Warnings are warnings
//!
//! [`Hosts::take_warnings`] and `Credentials::take_warnings` carry problems that are real but
//! survivable: a keyring with no D-Bus session behind it, a `hosts.toml` entry this build does
//! not understand, a mistyped `FJO_CREDENTIAL_STORE`. Those go to stderr through
//! [`crate::exit::warn`] and the command continues. A missing keyring is the *normal* state
//! over SSH, in containers, and in CI — exactly where a CLI runs — so making it fatal would
//! break the tool in its most common environment.

use std::cell::{Cell, OnceCell};
use std::path::Path;
use std::time::Duration;

use forgejo_core::config::secrets::{Grant, Slot, Token, env_holds_token, env_holds_web_session};
use forgejo_core::config::{
    ColorPref, Config, Env, EnvSecrets, HostEntry, HostKey, Hosts, Instance, NamedHost,
    StoredSigner,
};
use forgejo_core::context::git::TrustedRoots;
use forgejo_core::context::{
    GitCli, GitCtx, RepoContext, RepoSource, ResolveOptions, resolve_repo,
};
use forgejo_core::dry_run::DryRunGit;
use forgejo_core::error::{Error, ErrorKind, NotSaved, Result, Tie, TokenSource, render, usage};
use forgejo_core::http::{
    Auth, Client, ClientBuilder, Connection, ConnectionSpec, ConnectionWarning,
    Credentials as HttpCredentials, InsecureSource, RetryPolicy, TlsPolicy, WaitNotice,
};
use forgejo_core::oauth::StoredOauth;
use forgejo_core::types::{HttpTimeout, InstanceUrl, RepoRef, RepoSlug};
use forgejo_core::web::{WebClient, WebCredential};

use crate::args::RepoArg;
use crate::cmd::support;
use crate::exit;
use crate::global::GlobalOpts;
use crate::oauth_refresh;
use crate::output::Term;

/// The process environment, as a `'static` so
/// [`Credentials`](forgejo_core::config::Credentials) and [`resolve_repo`] can both borrow it for
/// the life of the program.
///
/// [`forgejo_core::config::Env`] is a trait rather than direct `std::env::var` calls because
/// `std::env::set_var` is `unsafe` in Rust 2024, which makes environment-dependent tests in
/// that crate impossible to write hermetically. The binary is the one place that legitimately
/// wants the real thing.
static SYS_ENV: &forgejo_core::config::SystemEnv = &crate::env::PROCESS;

/// Assembled state for one invocation.
pub struct Runtime {
    config: Config,
    hosts: Hosts,
    host: Instance,
    login: Option<String>,
    /// What the client sends, and where it came from; never its value.
    credential: CredentialState,
    /// What a runtime that only looks would have warned about; see [`Runtime::take_warnings`].
    warnings: Kept,
    client: Client,
    term: Term,
    /// `git` in `--cwd` or the current directory, behind [`DryRunGit`] during a dry run.
    git: Box<dyn GitCtx>,
    debug: bool,
    /// How every client this invocation builds reaches the instance — the API client above and
    /// each [`Runtime::web_client`] — so one set of host settings and flags governs both.
    connection: Connection,
    /// The instance roots git applies the connection's TLS settings to, shared by every `GitCli`
    /// this runtime hands out; empty when there are none. See [`Runtime::learn_instance_root`].
    trusted: TrustedRoots,
    /// Whether git may ask for a password; see [`crate::cmd::support::interact::git_may_prompt`].
    git_prompts: bool,
    /// [`job_host`]'s answer, worked out while `hosts.toml` could still adopt it.
    job: Option<HostKey>,
    /// The one host the environment's token and web session may be sent to; see [`Chosen`].
    env_secrets_for: EnvSecrets,
    /// The web session from the environment, once read, and whatever it was renewed to: it is
    /// never written anywhere, so one command signs in with it once.
    env_session: Option<WebCredential>,
    /// Pre-filled by [`Runtime::new`] when resolution succeeded — it had to resolve the
    /// repository to know which host to build the client for — and resolved on first use
    /// otherwise. Still a cell rather than a plain field because resolution legitimately fails
    /// on a command that needs no repository, and that must not fail the command.
    repo: OnceCell<RepoContext>,
    /// Whether [`Runtime::repo_of_url`] answered which repository this is about.
    named_by_url: Cell<bool>,
    /// Several saved hosts that the checkout is on for all fjo can tell, and none of which was
    /// named: [`Runtime::host`] is then no answer to where a repository is.
    tied: Option<Tie>,
}

/// Warnings a runtime that only looks keeps instead of printing, shared with its client, which
/// adds to them as it carries on.
#[derive(Debug, Clone, Default)]
pub struct Kept(std::sync::Arc<std::sync::Mutex<Vec<Warned>>>);

/// One kept warning, as a report needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warned {
    pub about: About,
    pub headline: String,
    /// The command that clears it, if one does.
    pub remedy: Option<String>,
}

/// What a kept warning is about, and so who reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum About {
    /// The configuration or the connection settings: what `fjo doctor`'s local checks read
    /// themselves.
    Local,
    /// Finding or using the credential (a keyring that would not answer).
    Credential,
    /// The client, as it carried on (an `http://` instance that redirects to `https://`).
    Client,
}

impl Kept {
    fn push(&self, warned: Warned) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(warned);
    }

    fn keep(&self, about: About, warning: &Error) {
        use forgejo_core::error::WarningFix::SetOneOf;
        // A `$FJO_CREDENTIAL_STORE` that names no store is the environment's.
        let about = match warning.kind() {
            ErrorKind::Warning { fix: SetOneOf { .. }, .. } => About::Local,
            _ => about,
        };
        self.push(Warned {
            about,
            headline: render::error_headline(warning),
            remedy: forgejo_core::error::remedy::remedy(warning),
        });
    }

    fn take(&self) -> Vec<Warned> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

/// The credential a runtime's client sends, described: its kind and where it was found, never
/// its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialState {
    /// Nothing was found for the host and login: requests go out anonymous.
    None,
    /// As [`CredentialState::None`], but the keyring is locked, so there may well be one.
    Locked,
    /// An access token.
    Token { source: TokenSource },
    /// An OAuth session. `renewable` is whether the next command would renew it.
    Oauth { source: TokenSource, expires_at: jiff::Timestamp, renewable: bool },
    /// Requests signed with an SSH key.
    Signed { source: TokenSource, signer: StoredSigner },
}

impl CredentialState {
    /// The state when no store had a credential, and what looking warned about was `said`.
    fn none(said: &[ErrorKind]) -> Self {
        use forgejo_core::error::KeyringCause::{Denied, Locked};
        let locked = said
            .iter()
            .any(|kind| matches!(kind, ErrorKind::KeyringUnavailable { cause: Locked | Denied }));
        if locked { Self::Locked } else { Self::None }
    }

    pub fn source(&self) -> Option<&TokenSource> {
        match self {
            Self::None | Self::Locked => None,
            Self::Token { source } | Self::Oauth { source, .. } | Self::Signed { source, .. } => {
                Some(source)
            }
        }
    }
}

/// What a runtime is built from before any credential is read: what the gate of
/// [`Runtime::inspect_if`] decides on.
pub struct Staged {
    pub config: Config,
    pub hosts: Hosts,
    pub chosen: Chosen,
    /// The repository resolution that chose the host, when it did.
    pub repo: Option<RepoContext>,
    /// What loading the configuration warned about.
    warnings: Vec<Error>,
    /// git where the host was worked out.
    resolver: GitCli,
}

impl Staged {
    /// The configuration and the host, as every command finds them.
    fn load(globals: &GlobalOpts) -> Result<Self> {
        #[cfg(test)]
        if testing::active() {
            return testing::staged(globals);
        }
        let env: &'static dyn Env = SYS_ENV;
        let mut config = Config::load(env)?;
        let mut hosts = Hosts::load_at(&config.hosts_path())?;
        let mut warnings: Vec<Error> = hosts.take_warnings().into_iter().map(Error::new).collect();
        // `None` is `--cwd`, or the current directory; see `session::checkout_path`. Resolution
        // only reads, so the plain context is enough here; the one commands get is built later,
        // once the TLS policy's trusted roots are known.
        let resolver = checkout_git(crate::session::checkout_path(None).as_ref());
        let (chosen, repo) = locate(globals, &mut hosts, &plain(resolver.clone()), env)?;
        config.for_hosts(&hosts);
        warnings.extend(config.unusable().into_iter().map(Error::new));
        Ok(Self { config, hosts, chosen, repo, warnings, resolver })
    }

    /// [`Runtime::repo`], before there is a runtime: `None` when it would fail.
    pub fn repository(&mut self, globals: &GlobalOpts) -> Option<RepoContext> {
        if self.repo.is_none() {
            let git = plain(self.resolver.clone().without_prompts(true));
            self.repo = repo_here(globals, &mut self.hosts, &git, SYS_ENV).ok();
        }
        self.repo.clone().filter(|repo| *repo.host.key() == self.chosen.host)
    }
}

/// What a runtime that only looks ([`Runtime::inspect`]) may spend on the instance.
#[derive(Debug, Clone, Copy)]
pub struct Inspect {
    /// The longest a connection may stall, whatever `http_timeout` says.
    pub request_timeout: Duration,
    pub retry: RetryPolicy,
}

/// How [`Runtime::build`] behaves.
#[derive(Debug, Clone, Copy)]
enum Mode {
    /// A command: renews an OAuth session about to lapse, records which credential store
    /// answered, prints its warnings, may ask for a passphrase.
    Command,
    /// [`Runtime::inspect`].
    Inspect(Inspect),
}

/// The host a repository on the command line is on, once that is certain. Only
/// [`Runtime::host_of`] and [`Runtime::repository_host`] make one, and [`RepoArg::complete`] takes
/// nothing else, so no command gets from what was typed to a repository on the active host when
/// the checkout may be on another.
#[derive(Debug, Clone, Copy)]
pub struct RepoHost<'a>(&'a Instance);

impl<'a> RepoHost<'a> {
    pub fn instance(self) -> &'a Instance {
        self.0
    }

    #[cfg(test)]
    pub fn certain(host: &'a Instance) -> Self {
        Self(host)
    }
}

impl Runtime {
    /// Build the runtime, printing any non-fatal warnings to stderr as it goes.
    pub fn new(globals: &GlobalOpts) -> Result<Self> {
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            return testing::runtime(seam, globals);
        }
        Self::build(globals, Staged::load(globals)?, Mode::Command)
    }

    /// A runtime that only looks, for `fjo doctor`: the host, login and repository a command here
    /// would use, with a client to read with.
    ///
    /// It writes nothing: an OAuth session is used as stored and never renewed (a renewal writes
    /// the new token back), `hosts.toml` is not saved, nothing is asked, the keyring's own dialog
    /// included, and every client and git context it hands out withholds what would write (see
    /// [`crate::session::begin_inspect`]). Its warnings are kept for [`Runtime::take_warnings`].
    pub fn inspect(globals: &GlobalOpts, how: Inspect) -> Result<Self> {
        crate::session::begin_inspect();
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            return testing::runtime(seam, globals);
        }
        Self::build(globals, Staged::load(globals)?, Mode::Inspect(how))
    }

    /// [`Runtime::inspect`], if `gate` lets it go on once the configuration and the host are known
    /// and before any credential is read: `Ok(None)` when it does not. For shell completion, which
    /// must not touch the keyring on a TAB that asks the instance nothing.
    pub fn inspect_if(
        globals: &GlobalOpts,
        how: Inspect,
        gate: impl FnOnce(&mut Staged) -> bool,
    ) -> Result<Option<Self>> {
        crate::session::begin_inspect();
        let mut staged = Staged::load(globals)?;
        if !gate(&mut staged) {
            return Ok(None);
        }
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            return testing::runtime(seam, globals).map(Some);
        }
        Self::build(globals, staged, Mode::Inspect(how)).map(Some)
    }

    fn build(globals: &GlobalOpts, staged: Staged, mode: Mode) -> Result<Self> {
        let env: &'static dyn Env = SYS_ENV;
        let Staged { config, mut hosts, chosen, repo: resolved, mut warnings, resolver } = staged;
        let Chosen { host, env_secrets_for, tied, .. } = chosen;
        // Before any request, the OAuth refresh's included: it reaches the instance too.
        let conn = match mode {
            Mode::Command => connection(globals, &config, hosts.get(&host))?,
            Mode::Inspect(how) => {
                let cap = Some(how.request_timeout);
                let (conn, said) = resolve_connection(globals, &config, hosts.get(&host), cap)?;
                warnings.extend(said.into_iter().map(|w| Error::new(ErrorKind::from(w))));
                conn
            }
        };
        // What was warned about so far, `fjo doctor`'s local checks find themselves.
        let local = warnings.len();

        // An explicitly named login that does not exist is a usage error. An *absent* default
        // is not: `fjo api version` needs no credential, and a 401 from the server carries a
        // far better message than anything we could say here.
        let login = hosts.login_for(&host, globals.login.as_deref(), env)?;
        let by_variable = globals.login.is_none() && hosts.login_variable(&host, env).is_some();
        let picked = login.as_deref().filter(|_| by_variable || globals.login.is_some());
        if let Some(login) = picked.filter(|_| by_variable) {
            forgejo_core::error::render::act_as_chosen(host.as_str(), login);
        }

        let mut creds = credentials(&config, &host).with_env_secrets_for(env_secrets_for.clone());
        let token = read_token(&mut creds, &mut hosts, &host, login.as_deref())?;
        let warned = |kind| Error::new(kind).on_instance(host.as_str());
        let said = creds.take_warnings();
        let none = CredentialState::none(&said);
        warnings.extend(said.into_iter().map(warned));
        remember_store(&mut hosts);
        let has_session =
            env_holds_web_session(env) && env_secrets_for.web_session.as_ref() == Some(&host);
        if token.is_none()
            && !has_session
            && let Some(e) = job_token_elsewhere(&host, &hosts, env)
        {
            return Err(e);
        }

        let (auth, credential) = match token {
            None => (Auth::None, none),
            Some(token) => {
                let may_prompt = support::interact::may_prompt_for(&config, Some(host.as_str()));
                let whose = AuthCtx {
                    hosts: &mut hosts,
                    host: &host,
                    login: login.as_deref(),
                    conn: &conn,
                    may_prompt,
                };
                authenticate(&token, whose, &mut creds, mode, &mut warnings)?
            }
        };
        let token_source = credential.source().cloned();
        let mut http_creds = HttpCredentials::new(auth);
        if let Some(user) = &globals.sudo {
            http_creds = http_creds.with_sudo(user);
        }
        if let Some(code) = &globals.otp {
            http_creds = http_creds.with_otp(code);
        }

        // Before the client, which has to know of every other instance. `locate` raised the error
        // already, unless `--host` made the job's instance irrelevant.
        let job = job_host(&mut hosts, env).ok().flatten();
        let entry = hosts.get(&host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let kept = Kept::default();
        let builder = client_builder(&hosts, &entry.url, http_creds, &conn);
        let saved = entry.url.clone();
        let said = std::sync::Once::new();
        let mut builder = match mode {
            Mode::Command => builder
                .retry(retry_policy(globals))
                // A wait nobody announced reads as a hang, and the user reaches for Ctrl-C in the
                // middle of a retry that was about to succeed.
                .on_wait(|n: &WaitNotice| support::warn(&wait_line(n)))
                .on_gone(|path: &str| support::warn(&gone_line(path)))
                .on_upgrade(move |root: &str| {
                    said.call_once(|| support::warn(&upgraded_line(&saved, root)));
                }),
            Mode::Inspect(how) => builder.retry(how.retry).on_upgrade({
                let kept = kept.clone();
                move |root: &str| said.call_once(|| kept.push(upgraded(&saved, root)))
            }),
        };
        if let Some(source) = token_source.clone() {
            // So a 401 can say *which* token was rejected — the keyring entry, `hosts.toml`,
            // or `$FORGEJO_TOKEN` — which is the whole difference between an actionable auth
            // error and a baffling one.
            builder = builder.token_source(source);
        }
        if let Some(l) = &login {
            builder = builder.login(l.clone());
        }
        let client = builder.build()?;
        // Only now is the instance known, and git's TLS settings are scoped to its root; the
        // ROOT_URL root joins the same shared set once a repository from the API reveals it.
        let trusted = TrustedRoots::acting_as(client.web_base(), conn.git().clone(), picked);
        let git_prompts = crate::cmd::support::interact::git_may_prompt(
            config.prompt(Some(host.as_str())) == forgejo_core::config::Prompt::Disabled,
        );
        let git = guarded(
            resolver.with_trusted_roots(trusted.clone()).without_prompts(!git_prompts),
            None,
        );
        let term = term_for(globals, &config, &host);
        settle_on(&hosts, &host);
        crate::session::adopt_host_prompt(config.prompt(Some(host.as_str())));
        let rt = Self {
            config,
            host: Instance::new(host, &hosts).in_job(crate::env::job_checkout(env)),
            hosts,
            login,
            credential,
            warnings: kept,
            client,
            term,
            git,
            debug: globals.debug,
            connection: conn,
            trusted,
            git_prompts,
            job,
            env_secrets_for,
            env_session: None,
            repo: seeded(resolved),
            named_by_url: Cell::new(false),
            tied,
        };

        for (i, warning) in warnings.iter().enumerate() {
            match mode {
                Mode::Command => exit::warn(warning, exit::color()),
                Mode::Inspect(_) => {
                    let about = if i < local { About::Local } else { About::Credential };
                    rt.warnings.keep(about, warning);
                }
            }
        }
        if rt.debug {
            rt.trace(&format!(
                "host {} (login {}), credential {}",
                rt.host,
                rt.login.as_deref().unwrap_or("<none>"),
                describe_source(token_source.as_ref()),
            ));
            // Printed here rather than in `Runtime::repo`, which returns early on a pre-filled
            // cell and would otherwise leave the transcript saying which host was chosen but
            // not which repository it was chosen *for* — the pairing that makes a wrong host
            // obvious at a glance.
            if let Some(ctx) = rt.repo.get() {
                rt.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
            }
            // Names only: the values are secrets as often as not.
            let names: Vec<&str> = rt.connection.header_names().map(|n| n.as_str()).collect();
            if !names.is_empty() {
                rt.trace(&format!("headers sent to {}: {}", rt.host, names.join(", ")));
            }
        }
        Ok(rt)
    }

    /// The credential this runtime's client sends, described; never its value.
    pub fn credential(&self) -> &CredentialState {
        &self.credential
    }

    /// Keep `warning` with what a runtime that only looks would have warned about.
    pub fn keep(&self, warning: Warned) {
        self.warnings.push(warning);
    }

    /// Whether the credential is looked for in the environment alone, where no login is saved.
    pub fn reads_only_the_environment(&self) -> bool {
        let creds = credentials(&self.config, &self.host);
        creds.effective_store(&self.hosts, &self.host) == forgejo_core::config::CredentialStore::Env
    }

    /// The warnings a runtime that only looks kept instead of printing, handed over once: call it
    /// after the requests whose warnings should be among them.
    pub fn take_warnings(&self) -> Vec<Warned> {
        self.warnings.take()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// How every client of this invocation reaches the instance. A command that builds a second
    /// client — with a different credential, say — passes this to [`client_builder`].
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The instance this command talks to. It is a [`HostKey`] wherever only the name counts, and
    /// what a URL or `host/owner/name` on the command line is held against.
    pub fn host(&self) -> &Instance {
        &self.host
    }

    /// The saved hosts.
    pub fn known_hosts(&self) -> &Hosts {
        &self.hosts
    }

    /// [`Runtime::host`] for a repository named on the command line without its host, which is on
    /// the checkout's. An error when the checkout is on one of several hosts and nothing says which:
    /// the active one would be a guess, and a deletion there somebody else's repository.
    pub fn repository_host(&self) -> Result<RepoHost<'_>> {
        settled(self.tied.as_ref())?;
        Ok(RepoHost(&self.host))
    }

    /// The host `arg`, a repository on the command line, is looked up on: see
    /// [`Runtime::repository_host`]. One it names itself needs no checkout.
    pub fn host_of(&self, arg: &RepoArg) -> Result<RepoHost<'_>> {
        if arg.host().is_some() { Ok(RepoHost(&self.host)) } else { self.repository_host() }
    }

    /// The repository on this instance that `remote` alone, without `--host`, makes a command here
    /// about.
    pub fn base_of(&self, remote: &forgejo_core::context::Remote) -> Option<RepoSlug> {
        let (host, slug) = forgejo_core::context::base_of(&self.hosts, remote)?;
        (host == *self.host.key()).then_some(slug)
    }

    /// Whether a command here is about this instance without `--host`: what a repository saved
    /// for the checkout by its `owner/name` alone is looked up on.
    pub fn is_the_checkouts_host(&self) -> bool {
        let host = forgejo_core::context::host_from_remotes(&self.hosts, self.git());
        host.is_ok_and(|host| host.as_ref() == Some(self.host.key()))
    }

    pub fn term(&self) -> &Term {
        &self.term
    }

    /// Git in `dir` rather than the current directory — a fresh clone, a new worktree — under
    /// the same TLS policy and the same dry run as [`Runtime::git`]. The one place such a context
    /// is made, so a git call in a new directory can forget neither
    /// `--insecure-skip-tls-verify` nor `--dry-run`.
    ///
    /// A relative `dir` is relative to `--cwd`, where git runs, not to the shell; see
    /// [`crate::session::checkout_path`].
    pub fn git_in(&self, dir: impl AsRef<Path>) -> Box<dyn GitCtx> {
        let dir = crate::session::checkout_path(Some(dir.as_ref()));
        guarded(self.git_cli(dir.as_ref()), dir)
    }

    /// A git context of its own for the work directory (`--cwd`, or the current directory),
    /// under the same TLS policy and dry run as [`Runtime::git`], for something that must own one
    /// rather than borrow the runtime's. Making one runs nothing.
    pub fn git_here(&self) -> Box<dyn GitCtx> {
        let dir = crate::session::checkout_path(None);
        guarded(self.git_cli(dir.as_ref()), dir)
    }

    fn git_cli(&self, dir: Option<&crate::session::ResolvedPath>) -> GitCli {
        checkout_git(dir)
            .with_trusted_roots(self.trusted.clone())
            .without_prompts(!self.git_prompts)
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned, so that git
    /// reaches repositories by the address the instance names them with, which can differ from
    /// the configured one in scheme, port or path, under the same TLS settings (certificate
    /// checks, CA, client certificate). Another host name is never learned, and is reported on
    /// stderr; see [`TrustedRoots`]. A no-op without any such setting. Call it with the first
    /// repository a command gets from the API, before running git.
    pub fn learn_instance_root(&self, repo: &forgejo_model::Repository) {
        let other = self.trusted.learn_from_clone_url(&repo.clone_url, &repo.full_name);
        if let Some(other) = other {
            crate::cmd::support::warn(&format!(
                "this instance's clone URLs use {}, not {}, so git still verifies its certificate, \
                 against the system's CAs alone; if that fails, add the CA certificate to the \
                 system trust store",
                other.clone_url, other.configured
            ));
        }
    }

    pub fn git(&self) -> &dyn GitCtx {
        self.git.as_ref()
    }

    /// The resolved repository, worked out on first use.
    ///
    /// Re-attempted after a failure rather than cached as one: the cost is a handful of `git`
    /// subprocesses, and a command that fails resolution is about to exit anyway.
    pub fn repo(&self, globals: &GlobalOpts) -> Result<&RepoContext> {
        if let Some(ctx) = self.repo.get() {
            return Ok(ctx);
        }
        let ctx = repo_for(globals, &self.hosts, self.job.as_ref(), self.git.as_ref(), SYS_ENV)?;
        if self.debug {
            self.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
        }
        Ok(self.repo.get_or_init(|| ctx))
    }

    /// [`Runtime::repo`] for a command that can do without one: `None` when nothing says which
    /// repository this is about. One the user named, and that cannot be used, is still an error,
    /// and so is a contradiction ([`unless_unsaid`]).
    pub fn repo_if_any(&self, globals: &GlobalOpts) -> Result<Option<&RepoContext>> {
        unless_unsaid(self.repo(globals), globals, SYS_ENV)
    }

    /// The repository a web URL on the command line is about, and the page it names there: the
    /// one reading of such a URL, for every command that takes one.
    ///
    /// The URL has to be on this instance, and its repository is the one used, inside a checkout
    /// of another or outside any: what a checkout suggests never outranks what was typed. Only
    /// `-R`, `$FJO_REPO` or `$FORGEJO_REPO` naming a different repository is refused, since then
    /// two were named.
    pub fn repo_of_url<T>(
        &self,
        globals: &GlobalOpts,
        url: &InstanceUrl<T>,
    ) -> Result<(RepoContext, T)>
    where
        T: Clone,
    {
        let page = url.clone().on(&self.host)?;
        if let Some((by, named)) = named_repo(globals, SYS_ENV)? {
            let slug = self.host.slug_of(&format!("{by} {named}"), &named)?;
            if !slug.same_repo(&page.slug) {
                return Err(usage(format!(
                    "{url} is in {}, but {by} names {slug}; drop one of them",
                    page.slug
                )));
            }
        }
        self.named_by_url.set(true);
        let ctx = RepoContext {
            host: self.host.clone(),
            login: self.login.clone(),
            slug: page.slug,
            source: RepoSource::Url,
        };
        self.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
        Ok((ctx, page.page))
    }

    /// Whether the repository came from the URL of a page in it, on the command line.
    pub fn repo_was_named_by_url(&self) -> bool {
        self.named_by_url.get()
    }

    /// One `--debug` line. Deliberately never prints headers or request bodies: the
    /// `Authorization`, `Sudo`, and `X-FORGEJO-OTP` headers are assembled inside the client,
    /// and a trace that cannot see them cannot leak them. URLs go through
    /// [`forgejo_core::http::redact::url`] so a `?token=` a user pasted into an endpoint is
    /// masked too.
    pub fn trace(&self, message: &str) {
        if self.debug {
            support::warn(&format!("debug: {message}"));
        }
    }

    pub fn is_debug(&self) -> bool {
        self.debug
    }

    /// A [`client_builder`] for this instance, sending `creds` in place of the token.
    pub fn client_with(&self, creds: HttpCredentials) -> ClientBuilder {
        client_builder(&self.hosts, self.client.web_base(), creds, &self.connection)
    }

    /// A client for the undocumented web routes, sharing the resolved host but none of
    /// [`Client`]'s state: [`WebClient`] speaks cookies, not `Authorization`, and follows no
    /// redirects, because a redirect to `/user/login` is the signal that the session lapsed
    /// rather than something to be followed transparently.
    pub fn web_client(&self) -> Result<WebClient> {
        let entry =
            self.hosts.get(&self.host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        #[cfg(test)]
        if let Some(seam) = testing::installed() {
            return Ok(withholding(WebClient::with_transport(&entry.url, seam.transport)));
        }
        web_client(&self.hosts, &entry.url, &self.connection)
    }

    /// The login `fjo web` stores and looks up its session under. Web credentials are
    /// login-scoped the same as API tokens. Unset where the environment holds the only
    /// credential, which says itself whose it is.
    pub fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }

    /// The web credential for the active host and login, if any: the stored one, or, as in a job
    /// that starts with an empty `hosts.toml`, the environment's.
    ///
    /// `Ok(None)` — as opposed to an error — is "never logged in with `--with-password`"; the caller turns that into
    /// [`ErrorKind::WebSessionMissing`], which is one place to get that message right rather than
    /// two.
    pub fn load_web_credential(&mut self) -> Result<Option<WebCredential>> {
        #[cfg(test)]
        if testing::active() {
            let whose = testing::web_session().unwrap_or_else(|| self.login.clone());
            return Ok(whose.as_deref().map(testing::web_credential));
        }
        if let Some(cred) = &self.env_session {
            return Ok(Some(cred.clone()));
        }
        let mut creds = credentials(&self.config, &self.host)
            .with_env_secrets_for(self.env_secrets_for.clone());
        let token = match &self.login {
            Some(login) => creds.secret(&mut self.hosts, &self.host, login, Slot::Web)?,
            None => creds.env_secret(&self.hosts, &self.host, Slot::Web)?,
        };
        for kind in creds.take_warnings() {
            let warning = Error::new(kind).on_instance(self.host.as_str());
            match crate::session::inspecting() {
                true => self.warnings.keep(About::Credential, &warning),
                false => exit::warn(&warning, exit::color()),
            }
        }
        // `secret` looks but does not write; `hosts.toml` only changes here, once, regardless of
        // whether a credential was found.
        remember_store(&mut self.hosts);
        let Some(token) = token else { return Ok(None) };
        let cred = web_credential(&token, &self.host)?;
        if token.is_from_env() {
            self.env_session = Some(cred.clone());
        }
        Ok(Some(cred))
    }

    /// Persist a web credential — freshly minted or just renewed — for the active host and
    /// login.
    ///
    /// Called before the credential is used for anything, mirroring [`crate::oauth_refresh`]'s
    /// rule for the same reason: a session sent but never written down is a session a crash
    /// between the two would throw away, forcing a second `/user/login` round trip the first one
    /// already paid for.
    ///
    /// One that came from the environment is kept for this command alone. It was given to a job,
    /// and the disk or keyring of the machine that ran it is not where it belongs afterwards.
    pub fn store_web_credential(&mut self, cred: &WebCredential) -> Result<()> {
        if let Some(kept) = &mut self.env_session {
            *kept = cred.clone();
            return Ok(());
        }
        // A seam's session is made up, and is not for the developer's own keyring.
        #[cfg(test)]
        if testing::active() {
            return Ok(());
        }
        let login = self.login.clone().ok_or_else(|| {
            Error::new(ErrorKind::WebSessionMissing { host: self.host.to_string() })
        })?;
        let mut creds = forgejo_core::config::Credentials::new(SYS_ENV)
            .with_preference(self.config.credential_store(Some(self.host.as_str())));
        let doc = cred.to_json()?;
        // `store_in` persists on its own; a second `save_if_dirty` here would be a needless
        // write, not a wrong one, but the convention (see `Credentials::secret` above) is that
        // the method that changes `hosts.toml`'s bookkeeping is the one that flushes it.
        creds.store_in(&mut self.hosts, &self.host, &login, Slot::Web, &doc, Grant::default())?;
        for kind in creds.take_warnings() {
            exit::warn(&Error::new(kind).on_instance(self.host.as_str()), exit::color());
        }
        Ok(())
    }
}

/// Where `host`'s credentials are kept. What only looks leaves a locked keyring locked, since
/// unlocking it asks the user in a window.
fn credentials(config: &Config, host: &HostKey) -> forgejo_core::config::Credentials<'static> {
    let creds = forgejo_core::config::Credentials::new(SYS_ENV)
        .with_preference(config.credential_store(Some(host.as_str())));
    if crate::session::inspecting() { creds.unasked() } else { creds }
}

/// Whose credential [`authenticate`] is given.
struct AuthCtx<'a> {
    hosts: &'a mut Hosts,
    host: &'a HostKey,
    login: Option<&'a str>,
    conn: &'a Connection,
    may_prompt: bool,
}

/// What the client sends for a stored credential, and what that is.
///
/// A personal access token parses as neither document and nothing below runs but two byte
/// comparisons, on the overwhelmingly common path. An OAuth session about to lapse is renewed
/// first by a command, and used as stored by what only looks.
fn authenticate(
    token: &Token,
    whose: AuthCtx<'_>,
    creds: &mut forgejo_core::config::Credentials<'static>,
    mode: Mode,
    warnings: &mut Vec<Error>,
) -> Result<(Auth, CredentialState)> {
    let AuthCtx { hosts, host, login, conn, may_prompt } = whose;
    let source = token.source().clone();
    if let Some(stored) = StoredOauth::parse(token.expose()) {
        // Renewing writes the new session to a store; see `is_from_env`.
        let renewable = !token.is_from_env() && stored.can_refresh() && login.is_some();
        let url = hosts.get(host).map(|e| e.url.clone());
        let fresh = match (mode, login, &url) {
            (Mode::Command, Some(l), Some(url))
                if renewable && stored.is_expiring(oauth_refresh::SKEW, jiff::Timestamp::now()) =>
            {
                match oauth_refresh::refresh_blocking(&stored, hosts, host, l, creds, url, conn) {
                    Ok((fresh, unsaved)) => {
                        warnings.extend(unsaved);
                        Some(fresh)
                    }
                    // Not fatal. The command proceeds with whatever life the old token has left,
                    // and if it has none the server's own 401 arrives with full request context —
                    // a better message than anything that could be produced here, where no request
                    // has been made yet. Failing outright would also break commands that need no
                    // credential at all.
                    Err(e) => {
                        warnings.push(e);
                        None
                    }
                }
            }
            _ => None,
        };
        let session = fresh.unwrap_or(stored);
        let expires_at = session.expires_at;
        let state = CredentialState::Oauth { source, expires_at, renewable };
        return Ok((Auth::Bearer(session.access_token.clone()), state));
    }
    Ok(match StoredSigner::parse(token.expose()) {
        Some(stored) => {
            let signer = stored.signer_for_requests(host.as_str(), SYS_ENV, || {
                crate::cmd::auth::common::key_passphrase(may_prompt)
            })?;
            (Auth::Signed(signer), CredentialState::Signed { source, signer: stored })
        }
        None => (Auth::token(token.expose()), CredentialState::Token { source }),
    })
}

/// A client for the host a command here would use that sends no credential, one attempt per
/// request with a stall timeout of at most `timeout`: for `fjo doctor` to ask the instance who it
/// is when no credential could be read. The host's name with it.
pub fn anonymous_client(globals: &GlobalOpts, timeout: Duration) -> Result<(String, Client)> {
    let staged = Staged::load(globals)?;
    let host = &staged.chosen.host;
    let entry = staged.hosts.get(host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
    let (conn, _) = resolve_connection(globals, &staged.config, Some(entry), Some(timeout))?;
    let builder =
        client_builder(&staged.hosts, &entry.url, HttpCredentials::new(Auth::None), &conn)
            .retry(RetryPolicy::none());
    #[cfg(test)]
    let builder = match testing::installed() {
        Some(seam) => builder.transport(seam.transport).probe_404(false),
        None => builder,
    };
    Ok((host.to_string(), builder.build()?))
}

/// Where a command would go, worked out without a credential: the instance's API base and the
/// repository, from `config.toml`, `hosts.toml` and the checkout.
///
/// Reads only — no keyring, no token refresh, nothing written — which is what `fjo raw
/// --dry-run` promises. Each half is `None` when nothing says what it is — no host is set up, no
/// checkout — and a dry run then shows a relative path, or `bind` names the missing parameter.
/// What the command line, the environment or the checkout says and the real run would refuse, a
/// dry run refuses with the same error.
#[derive(Debug, Default)]
pub struct Located {
    pub api_base: Option<String>,
    pub repo: Option<RepoSlug>,
    tied: Option<Tie>,
}

impl Located {
    /// [`Runtime::repository_host`]'s refusal, for the dry run of a request about a repository.
    pub fn settled(&self) -> Result<()> {
        settled(self.tied.as_ref())
    }

    /// `want_repo` is whether the operation takes the repository from here. Only then is one
    /// that cannot be used, or that contradicts the host, an error, as in the real run.
    pub fn find(globals: &GlobalOpts, want_repo: bool) -> Result<Self> {
        let env: &dyn Env = SYS_ENV;
        let flagged = globals.repo.as_ref().map(|r| r.slug.clone());
        let mut hosts = Hosts::load_at(&Config::load(env)?.hosts_path())?;
        let git = plain(checkout_git(crate::session::checkout_path(None).as_ref()));
        // The same resolution `Runtime::new` runs, so this names the instance the real command
        // would contact.
        let (Chosen { host, tied, .. }, resolved) = match locate(globals, &mut hosts, &git, env) {
            Ok(found) => found,
            // Asking what a request would be before `auth login` is the point of a dry run.
            Err(e) if matches!(e.kind(), ErrorKind::NoHostConfigured) => {
                return Ok(Self { api_base: None, repo: flagged, tied: None });
            }
            Err(e) => return Err(e),
        };
        let resolved = match resolved {
            Some(ctx) => Some(ctx),
            None if want_repo => {
                let job = job_host(&mut hosts, env).ok().flatten();
                // A checkout that says nothing leaves the parameter for `bind` to ask for.
                unless_unsaid(repo_for(globals, &hosts, job.as_ref(), &git, env), globals, env)?
            }
            None => None,
        };
        Ok(Self {
            api_base: hosts.get(&host).map(HostEntry::api_base),
            repo: resolved.map(|c| c.slug),
            tied,
        })
    }
}

/// Whether `dir` is where fjo was started: only there are the repository variables of the
/// environment (`GIT_DIR` of a hook or an alias) about the repository in it. `--cwd` names
/// another one.
fn is_where_fjo_started(dir: &Path) -> bool {
    std::fs::canonicalize(dir).is_ok_and(|dir| std::fs::canonicalize(".").is_ok_and(|h| h == dir))
}

/// `git` in `dir`, or in the current directory when `dir` is `None`. Plain, for reading:
/// [`guarded`] is what makes one fit to hand to a command.
fn checkout_git(dir: Option<&crate::session::ResolvedPath>) -> GitCli {
    let git = match dir {
        Some(dir) => GitCli::in_dir(dir.as_path()).elsewhere(!is_where_fjo_started(dir.as_path())),
        None => GitCli::default(),
    };
    git.limited(crate::session::git_limit())
}

/// `cli`, to run: every git this crate runs for a command comes through here. In this crate's
/// unit tests it is the installed seam's fake whatever `cli` is, and one that panics where none
/// is installed, since the real git would act on the checkout the tests are run from.
#[cfg(not(test))]
fn plain(cli: GitCli) -> GitCli {
    cli
}

#[cfg(test)]
fn plain(cli: GitCli) -> testing::TestGit {
    testing::TestGit::new(&cli)
}

/// A git context as commands get it: behind [`DryRunGit`] during a dry run, or while only looking,
/// so every write it would make is withheld — `repo clone` would otherwise clone, and `pr checkout` would check
/// out, with `--dry-run` on the line. `shown_dir` is what the report names as `git -C`.
fn guarded(cli: GitCli, shown_dir: Option<crate::session::ResolvedPath>) -> Box<dyn GitCtx> {
    match crate::session::withholding_log() {
        Some(log) => {
            let shown = shown_dir.or_else(|| crate::session::checkout_path(None));
            let shown = shown.map(crate::session::ResolvedPath::into_path_buf);
            Box::new(DryRunGit::new(plain(cli), log, shown))
        }
        None => Box::new(plain(cli)),
    }
}

/// Git in the work directory (`--cwd`, or the current directory), for a command without a
/// [`Runtime`]: one that reaches no instance, so with none's TLS settings.
pub fn work_dir_git() -> Box<dyn GitCtx> {
    let dir = crate::session::checkout_path(None);
    let git_prompts = support::interact::git_may_prompt(false);
    guarded(checkout_git(dir.as_ref()).without_prompts(!git_prompts), dir)
}

/// `fjo/0.1.0 (forgejo-api 17.0.2)`, so an instance's logs can attribute the traffic.
pub fn user_agent() -> String {
    format!("fjo/{} (forgejo-api {})", env!("CARGO_PKG_VERSION"), crate::spec_version())
}

/// `--no-retry` and `--max-retries` on top of the runtime's defaults.
///
/// `RetryPolicy::max` counts total *attempts*, while `--max-retries` counts the extra ones —
/// the classic off-by-one — so the conversion is explicit here rather than at the flag.
fn retry_policy(globals: &GlobalOpts) -> RetryPolicy {
    if globals.no_retry {
        return RetryPolicy::none();
    }
    match globals.max_retries {
        Some(n) => RetryPolicy { max: n.saturating_add(1), ..RetryPolicy::default() },
        None => RetryPolicy::default(),
    }
}

/// The host a command talks to, and the repository resolution that chose it — worked out
/// from the flags, the environment, the checkout and `hosts.toml`, **without touching a
/// credential**.
///
/// The one implementation of host resolution. [`Runtime::new`] calls it before reading a token,
/// and [`Located::find`] calls it for a `fjo raw --dry-run` that must read nothing more, so the
/// preview names exactly the instance the real run would contact. The order:
///
/// 1. `--host`, `$FJO_HOST`, `$FORGEJO_HOST` (adopted from the environment when `hosts.toml` does
///    not know it but a token is set — the CI pattern; never persisted);
/// 2. the host in `-R host/owner/name`, `$FJO_REPO` or `$FORGEJO_REPO`;
/// 3. in a Forgejo Actions job whose token is in the environment, the instance the job runs on
///    ([`job_host`]). A checkout of another instance is then refused rather than followed: the
///    job's token would be sent there;
/// 4. the checkout's remote;
/// 5. `hosts.toml`: `active`, or the only host;
/// 6. a last resort, `$FJ_FALLBACK_HOST` and then the job's instance, when either is usable.
///
/// Returned as a pair deliberately. They are one decision, and handing a caller the host without
/// the context it came from is exactly how the two drifted apart: the client ended up on
/// `hosts.toml`'s `active` while the repository came from the checkout's remote.
pub fn locate(
    globals: &GlobalOpts,
    hosts: &mut Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<(Chosen, Option<RepoContext>)> {
    // An explicit `--host`/`$FJO_HOST`/`$FORGEJO_HOST` outranks anything resolution could find,
    // so there is nothing to learn from `git` — and no reason to spend three subprocesses on a
    // CI invocation that already named its host.
    if host_named_explicitly(globals, env) {
        return Ok((resolve_host(globals.host.as_deref(), hosts, env)?, None));
    }
    let job = job_host(hosts, env)?;
    match find_repo(globals, hosts, job.as_ref(), git, env) {
        Ok(ctx) => {
            let ctx = stay_on_the_job(globals, ctx, job.as_ref(), env)?;
            let from =
                if repo_names_host(globals, env) { HostFrom::Repo } else { HostFrom::Checkout };
            Ok((Chosen::new(ctx.host.key().clone(), from, hosts, env), Some(ctx)))
        }
        // The command named a host fjo does not know. Going on to another one is what nobody
        // asked for. The same goes for a login the checkout's host has not.
        Err(e)
            if repo_names_host(globals, env)
                || matches!(*e.kind, ErrorKind::UnknownLogin { .. }) =>
        {
            Err(e)
        }
        // `-R` was typed, so this is about a repository, whichever command it is and however it
        // reads the flag.
        Err(e) if globals.repo.is_some() && e.kind().tie().is_some() => Err(e),
        // No repository here: not a work tree, a remote on a host `hosts.toml` does not know, or
        // two equally plausible remotes. None of those is fatal — `fjo api user` and `fjo repo
        // list` need no repository at all — so `hosts.toml` still answers the host question.
        //
        // The error is dropped rather than reported because a command that *does* need the
        // repository asks [`Runtime::repo`], which re-runs resolution and renders the full
        // "here is what I tried" list. Raising it here would replace that report with a
        // host complaint on commands that never asked.
        // Of several hosts the checkout may be on, `hosts.toml` picks one for a command about no
        // repository. That it was a pick is kept, for one that names a repository after all.
        Err(e) => {
            let mut tied = e.kind().tie();
            // Remotes on one instance: which is the repository is open, and where it is, is not.
            // One that is saved twice cannot be used, which only a command about a repository has
            // to know.
            if tied.is_none()
                && job.is_none()
                && matches!(e.kind(), ErrorKind::AmbiguousRemote { .. })
            {
                match forgejo_core::context::host_from_remotes(hosts, git) {
                    Ok(Some(host)) => {
                        return Ok((Chosen::new(host, HostFrom::Checkout, hosts, env), None));
                    }
                    Ok(None) => {}
                    Err(e) => tied = Some(Tie::Unusable(render::error_line(&e))),
                }
            }
            match resolve_host(globals.host.as_deref(), hosts, env) {
                Ok(chosen) => Ok((Chosen { tied, ..chosen }, None)),
                // They are set up; what is missing is which.
                Err(none) if matches!(none.kind(), ErrorKind::NoHostConfigured) => {
                    settled(tied.as_ref())?;
                    Err(none)
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// An error when `tied` says that the checkout is on one of several hosts.
fn settled(tied: Option<&Tie>) -> Result<()> {
    tied.map_or(Ok(()), |tied| Err(tied.error()))
}

/// The repository this invocation is about, for [`locate`], [`Located`] and [`Runtime::repo`]
/// alike, so none of them asks a subtly different question. `job` is [`job_host`]'s answer.
fn repo_for(
    globals: &GlobalOpts,
    hosts: &Hosts,
    job: Option<&HostKey>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    find_repo(globals, hosts, job, git, env).and_then(|ctx| stay_on_the_job(globals, ctx, job, env))
}

/// [`Runtime::repo`], for what has no runtime.
pub fn repo_here(
    globals: &GlobalOpts,
    hosts: &mut Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    let job = job_host(hosts, env)?;
    repo_for(globals, hosts, job.as_ref(), git, env)
}

/// `found`, or `None` when the repository is unknown because nothing said which it is. An error
/// when the user named one with `-R` or `$FJO_REPO`, and when what was said contradicts itself or
/// does not parse (a usage error): going on without the repository would hide that.
fn unless_unsaid<T>(found: Result<T>, globals: &GlobalOpts, env: &dyn Env) -> Result<Option<T>> {
    match found {
        Ok(repo) => Ok(Some(repo)),
        Err(e) => match e.kind() {
            ErrorKind::Usage(_) | ErrorKind::UnknownLogin { .. } => Err(e),
            kind if kind.tie().is_some() => Err(e),
            _ if matches!(named_repo(globals, env), Ok(None)) => Ok(None),
            _ => Err(e),
        },
    }
}

/// [`resolve_repo`] with this invocation's options. A repository named without its host is on
/// the job's instance, if this is a job.
fn find_repo(
    globals: &GlobalOpts,
    hosts: &Hosts,
    job: Option<&HostKey>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    let checked_out = crate::env::job_checkout(env);
    let opts = ResolveOptions {
        repo: globals.repo.as_ref(),
        host: globals.host.as_deref(),
        login: globals.login.as_deref(),
        default_host: job,
        job: checked_out.as_ref(),
    };
    resolve_repo(&opts, hosts, git, env)
}

/// `ctx`, unless a checkout alone led a job away from its own instance: the job's token would be
/// sent there. A host the user named, on its own or with the repository, is their decision.
fn stay_on_the_job(
    globals: &GlobalOpts,
    ctx: RepoContext,
    job: Option<&HostKey>,
    env: &dyn Env,
) -> Result<RepoContext> {
    match job {
        Some(job)
            if ctx.host.key() != job
                && !host_named_explicitly(globals, env)
                && !repo_names_host(globals, env) =>
        {
            let remote = &ctx.host;
            let to_remote = if crate::env::holds_the_jobs_own_token(env) {
                format!("To work on {remote}, set FJO_TOKEN to a token for it and")
            } else {
                format!("To send the token in the environment to {remote},")
            };
            Err(usage(format!(
                "this checkout's remote is on {remote}, but this Forgejo Actions job runs on \
                 {job} and its token is for that instance only. {to_remote} pass --host {}; \
                 to work on this instance, pass --host {} -R owner/name",
                forgejo_core::dry_run::shell_word(&remote.to_string()),
                forgejo_core::dry_run::shell_word(&job.to_string()),
            )))
        }
        _ => Ok(ctx),
    }
}

/// How a host was chosen, for [`Chosen`] to say whether the environment's token may go there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFrom {
    /// `--host`.
    Flag,
    /// `$FJO_HOST` or `$FORGEJO_HOST`.
    Variable,
    /// The host in `-R host/owner/name`, `$FJO_REPO` or `$FORGEJO_REPO`.
    Repo,
    /// The instance the job runs on.
    Job,
    /// The checkout's remote, or the host its bare `owner/name` was taken to be on.
    Checkout,
    /// `hosts.toml`.
    Config,
    /// `$FJ_FALLBACK_HOST`, or a job's instance with no token.
    LastResort,
}

impl Chosen {
    /// Why this host, in the words `fjo doctor` puts after its name. `repo` is the resolution that
    /// chose it, when one did.
    pub fn why(&self, repo: Option<&RepoContext>, hosts: &Hosts, env: &dyn Env) -> String {
        match (self.from, repo) {
            (HostFrom::Flag, _) => "from --host".to_owned(),
            (HostFrom::Variable, _) => {
                let var = if env.get("FJO_HOST").is_some() { "FJO_HOST" } else { "FORGEJO_HOST" };
                format!("from ${var}")
            }
            (HostFrom::Repo | HostFrom::Checkout, Some(repo)) => match &repo.source {
                RepoSource::Remote { remote, .. } => {
                    format!("from the checkout's remote {remote:?}")
                }
                RepoSource::GitConfig { remote, .. } => {
                    format!("from the repository set for remote {remote:?} (fjo repo set-default)")
                }
                source @ (RepoSource::Flag | RepoSource::Env { .. } | RepoSource::Url) => {
                    format!("with the repository from {source}")
                }
            },
            (HostFrom::Repo | HostFrom::Checkout, None) => "with the repository".to_owned(),
            (HostFrom::Job, _) => {
                "the instance this Forgejo Actions job runs on, from $FORGEJO_SERVER_URL".to_owned()
            }
            (HostFrom::Config, _) => match hosts.active() {
                Ok(Some(active)) if *active == self.host => {
                    "the active host in hosts.toml".to_owned()
                }
                _ => "the only host in hosts.toml".to_owned(),
            },
            (HostFrom::LastResort, _) => {
                let first = env.get("FJ_FALLBACK_HOST").and_then(|v| NamedHost::parse(&v).ok());
                let named = first.and_then(|named| hosts.resolve(&named).ok());
                let var = match named.as_ref() == Some(&self.host) {
                    true => "FJ_FALLBACK_HOST",
                    false => "FORGEJO_SERVER_URL",
                };
                format!("from ${var}, since nothing else names one")
            }
        }
    }
}

/// The host a command is about, and where the secrets in the environment may be sent.
///
/// One value, because they are one decision: a token read from the environment says nothing about
/// whose it is, so [`forgejo_core::config::Credentials`] gives it out only for
/// [`Chosen::env_secrets_for`], and a `Chosen` is the only thing that says what that is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub host: HostKey,
    /// Usually `host`. In a job it is the job's own instance unless the user named another, and
    /// nowhere when that instance is not known. The token the runner made for the job is for that
    /// instance whatever the user named.
    pub env_secrets_for: EnvSecrets,
    /// What named it.
    pub from: HostFrom,
    /// Set when `host` is only the active one, in a checkout that is on one of several.
    pub tied: Option<Tie>,
}

impl Chosen {
    /// `hosts` gives the job's instance the name it is saved under, which is what `host` is too,
    /// however the runner spells its URL.
    fn new(host: HostKey, from: HostFrom, hosts: &Hosts, env: &dyn Env) -> Self {
        let named = match from {
            HostFrom::Flag | HostFrom::Variable | HostFrom::Repo => true,
            HostFrom::Job | HostFrom::Checkout | HostFrom::Config | HostFrom::LastResort => false,
        };
        let by_the_user = if crate::env::in_actions(env) && !named {
            jobs_instance(hosts, env)
        } else {
            Some(host.clone())
        };
        let env_secrets_for = match env_token(env) {
            EnvToken::JobsOwn { .. } => {
                EnvSecrets { token: jobs_instance(hosts, env), web_session: by_the_user }
            }
            EnvToken::Job { .. } | EnvToken::Unbound | EnvToken::Absent => {
                EnvSecrets { token: by_the_user.clone(), web_session: by_the_user }
            }
        };
        Self { host, env_secrets_for, from, tied: None }
    }
}

/// Whether there is a token in the environment, and whose it is. The one place either is asked.
enum EnvToken {
    Absent,
    /// The one the runner made for this job, good on the job's instance and nowhere else.
    JobsOwn {
        instance: Option<String>,
    },
    /// One the workflow set, for the job's instance unless the user names another.
    Job {
        instance: Option<String>,
    },
    /// One a person exported, for the host their command is about.
    Unbound,
}

fn env_token(env: &dyn Env) -> EnvToken {
    if !env_holds_token(env) {
        EnvToken::Absent
    } else if crate::env::holds_the_jobs_own_token(env) {
        EnvToken::JobsOwn { instance: crate::env::actions_server(env) }
    } else if crate::env::in_actions(env) {
        EnvToken::Job { instance: crate::env::actions_server(env) }
    } else {
        EnvToken::Unbound
    }
}

/// The host without a checkout: [`locate`]'s order less the steps about a repository. `flag`,
/// `$FJO_HOST`/`$FORGEJO_HOST`, the job's instance, `hosts.toml`, the last-resort variables.
///
/// A last resort is taken only when it is usable: a host `hosts.toml` already knows, or one that
/// can be adopted because a token is in the environment. Otherwise the answer stays "no host is
/// set up", which says what to do, rather than a host nothing can authenticate to. Commands that
/// read no checkout (`auth token`, `auth setup-git`, …) call this directly.
pub fn resolve_host(flag: Option<&str>, hosts: &mut Hosts, env: &dyn Env) -> Result<Chosen> {
    resolve_host_from(flag, hosts, env).map(|(host, from)| Chosen::new(host, from, hosts, env))
}

fn resolve_host_from(
    flag: Option<&str>,
    hosts: &mut Hosts,
    env: &dyn Env,
) -> Result<(HostKey, HostFrom)> {
    if flag.is_some() || env_names_host(env) {
        let from = if flag.is_some() { HostFrom::Flag } else { HostFrom::Variable };
        return Ok((resolve_named(flag, hosts, env)?, from));
    }
    if let Some(job) = job_host(hosts, env)? {
        return Ok((job, HostFrom::Job));
    }
    match hosts.resolve_host(None, env) {
        Err(e) if matches!(e.kind(), ErrorKind::NoHostConfigured) => {
            for url in crate::env::fallback_hosts(env) {
                if let Some(key) = usable(&url, hosts, env)? {
                    return Ok((key, HostFrom::LastResort));
                }
            }
            Err(e)
        }
        other => other.map(|key| (key, HostFrom::Config)),
    }
}

/// The host `flag`, `$FJO_HOST` or `$FORGEJO_HOST` names, adopted when a token for it is at hand.
/// The job's own token is one for the job's instance alone.
fn resolve_named(flag: Option<&str>, hosts: &mut Hosts, env: &dyn Env) -> Result<HostKey> {
    let EnvToken::JobsOwn { instance } = env_token(env) else {
        hosts.adopt_env_host(flag, env)?;
        return hosts.resolve_host(flag, env);
    };
    // Known first, so that a name for it is told from a name for another. If `hosts.toml` reaches
    // it over another scheme it has no token, which is for the command to say if it needs one.
    let _ = job_host(hosts, env);
    // The session is the user's, for the host they name.
    if env_holds_web_session(env) {
        hosts.adopt_env_host(flag, env)?;
    }
    hosts.resolve_host(flag, env).map_err(|e| match *e.kind {
        ErrorKind::UnknownHost { given, .. } => {
            Error::new(ErrorKind::JobTokenElsewhere { host: given, instance })
        }
        _ => e,
    })
}

/// Why there is no token for `host`, when the reason is that the only one at hand is the job's own
/// and `host` is not the instance the job runs on.
pub fn job_token_elsewhere(host: &HostKey, hosts: &Hosts, env: &dyn Env) -> Option<Error> {
    let EnvToken::JobsOwn { instance } = env_token(env) else { return None };
    if jobs_instance(hosts, env).as_ref() == Some(host) {
        return None;
    }
    Some(Error::new(ErrorKind::JobTokenElsewhere { host: host.to_string(), instance }))
}

/// The host the environment's token is for by the environment's own word, if it names one. What
/// acts without the user at hand, git's credential helper, may give the token to no other: a host
/// from `hosts.toml` is not enough, since nothing says the token is for it.
pub fn environment_host(hosts: &mut Hosts, env: &dyn Env) -> Option<HostKey> {
    if let EnvToken::JobsOwn { .. } = env_token(env) {
        return job_host(hosts, env).ok()?;
    }
    let (host, from) = resolve_host_from(None, hosts, env).ok()?;
    match from {
        HostFrom::Variable | HostFrom::Job | HostFrom::LastResort => {
            Chosen::new(host, from, hosts, env).env_secrets_for.token
        }
        HostFrom::Flag | HostFrom::Repo | HostFrom::Checkout | HostFrom::Config => None,
    }
}

/// The instance this Forgejo Actions job runs on, when the job's token is in the environment.
///
/// The runner puts both there, and the token is good nowhere else, so together they are the
/// answer ahead of anything `hosts.toml` on a self-hosted runner happens to say, whichever store
/// `$FJO_CREDENTIAL_STORE` keeps stored tokens in. `None` outside Actions, and with no token.
pub fn job_host(hosts: &mut Hosts, env: &dyn Env) -> Result<Option<HostKey>> {
    match env_token(env) {
        EnvToken::JobsOwn { instance: Some(url) } | EnvToken::Job { instance: Some(url) } => {
            usable(&url, hosts, env)
        }
        EnvToken::JobsOwn { instance: None }
        | EnvToken::Job { instance: None }
        | EnvToken::Unbound
        | EnvToken::Absent => Ok(None),
    }
}

/// The host `url` names, if `hosts.toml` knows it or it can be adopted: the job's own token does
/// that for the job's instance alone. A URL that is not a host names none, so a typo in one
/// variable does not hide the next. An error when `hosts.toml` reaches it over the other of http
/// and https, or saves it twice.
fn usable(url: &str, hosts: &mut Hosts, env: &dyn Env) -> Result<Option<HostKey>> {
    let Ok(named) = NamedHost::parse(url) else { return Ok(None) };
    let has_secret = match env_token(env) {
        EnvToken::JobsOwn { instance } => instance.as_deref() == Some(url),
        EnvToken::Job { .. } | EnvToken::Unbound => true,
        EnvToken::Absent => env_holds_web_session(env),
    };
    if has_secret && let Some(adopted) = hosts.adopt_env_host(Some(url), env)? {
        return Ok(Some(adopted));
    }
    match hosts.resolve(&named) {
        Ok(key) => Ok(Some(key)),
        Err(e) if matches!(e.kind(), ErrorKind::UnknownHost { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `$FORGEJO_SERVER_URL` in a job, if it is a host fjo knows by now.
fn jobs_instance(hosts: &Hosts, env: &dyn Env) -> Option<HostKey> {
    let url = crate::env::actions_server(env)?;
    hosts.resolve(&NamedHost::parse(&url).ok()?).ok()
}

fn env_names_host(env: &dyn Env) -> bool {
    env.get("FJO_HOST").is_some() || env.get("FORGEJO_HOST").is_some()
}

/// Whether the user named a host outright, in either of the three places that count.
fn host_named_explicitly(globals: &GlobalOpts, env: &dyn Env) -> bool {
    globals.host.is_some() || env_names_host(env)
}

/// The repository the user named, and by what: `-R`, `$FJO_REPO` or `$FORGEJO_REPO`. The first of
/// the three that is given is the one that counts, as in [`resolve_repo`].
fn named_repo(globals: &GlobalOpts, env: &dyn Env) -> Result<Option<(&'static str, RepoRef)>> {
    if let Some(repo) = &globals.repo {
        return Ok(Some(("-R", repo.clone())));
    }
    for (var, label) in [("FJO_REPO", "$FJO_REPO"), ("FORGEJO_REPO", "$FORGEJO_REPO")] {
        // The first that is set decides, whatever it says.
        if let Some(value) = env.get(var) {
            let repo =
                value.parse().map_err(|e| usage(format!("{label} is not a repository: {e}")))?;
            return Ok(Some((label, repo)));
        }
    }
    Ok(None)
}

/// [`named_repo`], if it was named with its host. One that does not parse names none: the command
/// that needs the repository says so.
pub fn repo_with_host(globals: &GlobalOpts, env: &dyn Env) -> Option<(&'static str, RepoRef)> {
    named_repo(globals, env).ok().flatten().filter(|(_, repo)| repo.host.is_some())
}

fn repo_names_host(globals: &GlobalOpts, env: &dyn Env) -> bool {
    repo_with_host(globals, env).is_some()
}

/// The web session of `host` that `token` holds, or an error that says it is there and unreadable.
pub fn web_credential(token: &Token, host: &HostKey) -> Result<WebCredential> {
    WebCredential::parse(token.expose()).ok_or_else(|| {
        let again = render::Command::new("auth login --with-password").with_host(host.as_str());
        forgejo_core::error::usage(match token.is_from_env() {
            true => {
                "$FJO_WEB_SESSION is not a session that `fjo auth export --web` printed".to_owned()
            }
            false => format!("the saved web session cannot be read; make a new one: `{again}`"),
        })
    })
}

/// The token for `login` on `host`, or, with no login recorded there, the environment's. Either
/// way the environment's is given only for the host `creds` was told it is for ([`Chosen`]). The
/// one way a command reads the API token.
pub fn read_token(
    creds: &mut forgejo_core::config::Credentials<'_>,
    hosts: &mut Hosts,
    host: &HostKey,
    login: Option<&str>,
) -> Result<Option<Token>> {
    match login {
        Some(login) => creds.token(hosts, host, login),
        None => creds.env_secret(hosts, host, Slot::Api),
    }
}

/// Write down which credential store answered, so that the next invocation does not pay for a
/// D-Bus round trip that will not work. Failing to is a warning, not worth failing the command
/// over; for a file somebody else keeps it is not even that, or every command would say so.
///
/// A dry run writes nothing, this included, and neither does what only looks. (Renewing an OAuth token does save `hosts.toml` in
/// one, through [`crate::oauth_refresh`]: the old refresh token is spent by then.)
pub fn remember_store(hosts: &mut Hosts) {
    if crate::session::withholding_log().is_some() {
        return;
    }
    if hosts.save_failed() {
        return;
    }
    match hosts.save_in_passing() {
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::ConfigNotSaved { why: NotSaved::Managed { .. }, .. }
            ) => {}
        Err(e) => exit::warn(&e, exit::color()),
        Ok(()) => {}
    }
}

/// A cell already holding `ctx`, so the `git` subprocesses resolution just spent are not spent
/// again by the first command that asks for the repository.
fn seeded(ctx: Option<RepoContext>) -> OnceCell<RepoContext> {
    let cell = OnceCell::new();
    if let Some(ctx) = ctx {
        // Cannot fail on a cell created one line ago. The result is dropped rather than
        // unwrapped because the panic ratchet counts `expect` in shipping code, and rightly.
        let _ = cell.set(ctx);
    }
    cell
}

fn wait_line(n: &WaitNotice) -> String {
    use forgejo_core::http::retry::RetryReason;
    let why = match n.reason {
        RetryReason::RateLimited => "rate limited".to_owned(),
        RetryReason::ServerError(s) => format!("HTTP {s}"),
        RetryReason::Transport => "connection failed".to_owned(),
        RetryReason::TimedOut(after) if after.is_zero() => "not answering".to_owned(),
        RetryReason::TimedOut(after) => {
            format!(
                "not answering (http_timeout {})",
                forgejo_core::types::HttpTimeout::after(after)
            )
        }
    };
    format!(
        "{} is {why}; waiting {:.1}s before attempt {} of {}",
        n.host,
        n.after.as_secs_f64(),
        n.attempt + 1,
        n.of
    )
}

fn gone_line(path: &str) -> String {
    format!(
        "DELETE {path} was sent twice, because the answer to the first was lost, and the second \
         found nothing: the first probably worked"
    )
}

/// Said once for a host saved with `http://` that sends every request on to `https://`.
fn upgraded_line(saved: &str, root: &str) -> String {
    format!(
        "warning: {}: each request goes out unencrypted first, with your credential. Log in at \
         that address and fjo uses it from the start: `{}`",
        redirects(saved, root),
        login_at(root)
    )
}

/// [`upgraded_line`], for a report.
fn upgraded(saved: &str, root: &str) -> Warned {
    Warned {
        about: About::Client,
        headline: format!(
            "{}, so each request goes out unencrypted first, with your credential",
            redirects(saved, root)
        ),
        remedy: Some(login_at(root).to_string()),
    }
}

fn redirects(saved: &str, root: &str) -> String {
    format!("{} redirects to {root}", forgejo_core::http::redact::url(saved))
}

fn login_at(root: &str) -> render::Command {
    render::Command::new("auth login").with_host(root)
}

fn describe_source(source: Option<&TokenSource>) -> String {
    match source {
        None => "none".to_owned(),
        Some(TokenSource::Keyring { entry }) => format!("keyring entry {entry}"),
        Some(TokenSource::File { path }) => format!("{}", path.display()),
        Some(TokenSource::Env { var }) => format!("${var}"),
        Some(TokenSource::Flag) => "--token".to_owned(),
    }
}

/// Record that this run is against `host`, one of `hosts`: what every hint and error it prints
/// from now on names, so none falls back to the host as it was typed.
pub fn settle_on(hosts: &Hosts, host: &HostKey) {
    spell_hosts(hosts);
    crate::session::ran_against(host);
}

/// Have every hint this run prints name a host whose saved name would read back with another
/// scheme (a plain-http instance from `FJO_HOST`, or saved as `http://`) by its address, so a
/// pasted `--host` reconnects as this run did, and start each web address at the instance's root.
/// See [`render::spell_host_as`] and [`render::root_is`].
pub fn spell_hosts(hosts: &Hosts) {
    hosts.hosts().iter().for_each(spell_host);
}

/// [`spell_hosts`] for one host, for a command that may run against one that is not saved.
pub fn spell_host(entry: &HostEntry) {
    forgejo_core::error::render::root_is(entry.name.as_str(), &entry.url);
    let name = entry.name.as_str();
    // The name too, where it will do: a host that moved to https had its old address here.
    let address = entry.host_flag();
    forgejo_core::error::render::spell_host_as(name, address.as_deref().unwrap_or(name));
}

/// Terminal detection, then the `--color` flag or the stored preference on top.
fn term_for(globals: &GlobalOpts, config: &Config, host: &HostKey) -> Term {
    term_without_runtime(globals, Some(config), Some(host))
}

/// [`term_for`], as far as what is known goes: for `fjo doctor`, which reports on a configuration
/// that may not load.
pub fn term_without_runtime(
    globals: &GlobalOpts,
    config: Option<&Config>,
    host: Option<&HostKey>,
) -> Term {
    #[cfg(test)]
    if let Some(term) = testing::drawn_for() {
        return term;
    }
    let stored = || config.map_or(ColorPref::Auto, |c| c.color(host.map(HostKey::as_str)));
    let pref = globals.color.unwrap_or_else(stored);
    crate::session::set_color(match pref {
        ColorPref::Always => Some(true),
        ColorPref::Never => Some(false),
        // `Term::detect` applies `NO_COLOR`, `CLICOLOR_FORCE`, and TTY-ness.
        ColorPref::Auto => None,
    });
    Term::detect()
}

/// Run one async command body.
///
/// A **current-thread** runtime, deliberately: a CLI issues a handful of requests and never
/// needs work-stealing, and the multi-thread flavour spends milliseconds spawning worker
/// threads that then sit idle — measurable against a 25 ms startup budget.
pub fn block_on<F: std::future::Future<Output = Result<()>>>(f: F) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| forgejo_core::error::local_failure("could not start the async runtime", e))?;
    let out = rt.block_on(f);
    // Do not let a lingering connection pool keep the process alive after the command is done.
    rt.shutdown_timeout(Duration::from_millis(50));
    out
}

/// Run one async body that yields a value rather than a `Result<()>`.
///
/// For a step that is part of a longer, mostly synchronous command — `auth login --web` has to
/// find the OAuth endpoints before it can build a URL, then block on a socket, then talk to the
/// server again. Splitting those into separate runtimes is correct and cheap: they run in
/// sequence, never nested, and a current-thread runtime costs microseconds to build.
pub fn block_on_value<T, F: std::future::Future<Output = T>>(f: F) -> T {
    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => {
            let out = rt.block_on(f);
            rt.shutdown_timeout(Duration::from_millis(50));
            out
        }
        // Only reachable if the OS refuses a thread or an epoll fd, at which point nothing else
        // in this process is going to work either. The caller gets the future's fallback rather
        // than a panic, because the panic budget is a budget.
        Err(_) => futures::executor::block_on(f),
    }
}

/// Colour policy for diagnostics, re-exported so command modules do not each reach for it.
pub fn diagnostic_color() -> render::Color {
    exit::color()
}

/// How to reach `entry`'s instance: its settings in `hosts.toml` (`ca_file`, `client_cert`,
/// `client_key`, `headers`, `insecure`), `http_timeout` from `config.toml`, and
/// `--insecure-skip-tls-verify`, which outranks `insecure`. `None` is a host with no entry
/// (`nodeinfo` against an unconfigured URL), which gets only the flag.
///
/// The one constructor. Every client fjo builds for a Forgejo instance takes its connection from
/// here — the API and web clients and the git subprocesses, through [`Runtime::new`] and
/// [`Runtime::git_in`], or directly for the commands that run before a runtime can exist (`auth
/// login`, `auth status`, `nodeinfo` against an unconfigured host) — so a setting is never
/// accepted and then silently ignored by one of them. Built per host: `auth status` checks every
/// configured host in one process, and one host's certificate and headers must not reach another.
///
/// Turning certificate checks off warns on stderr, once per process for each place that did it
/// (the flag, or a host's setting), however many clients ask. A header whose `$NAME` is unset is
/// dropped with a warning.
///
/// The one exception is `fjo upgrade`, which talks to GitHub rather than to an instance and
/// always verifies; it says so when given the flag.
pub fn connection(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
) -> Result<Connection> {
    let (conn, warnings) = connection_unsaid(globals, config, entry)?;
    for w in warnings {
        exit::warn(&Error::new(ErrorKind::from(w)), exit::color());
    }
    if let TlsPolicy::AcceptInvalidCerts(source) = conn.tls() {
        warn_insecure_once(source);
    }
    Ok(conn)
}

/// [`connection`], handing back what it would warn about instead of saying it: for the git
/// credential helper, whose stderr lands in the middle of git's output and so says each thing on
/// one line. Certificate checks being off is not among the warnings: [`Connection::tls`] says so.
pub fn connection_unsaid(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
) -> Result<(Connection, Vec<ConnectionWarning>)> {
    resolve_connection(globals, config, entry, None)
}

/// [`connection_unsaid`], its stall timeout no longer than `cap`: what a runtime that only looks
/// may wait, whatever `http_timeout` allows.
fn resolve_connection(
    globals: &GlobalOpts,
    config: &Config,
    entry: Option<&HostEntry>,
    cap: Option<Duration>,
) -> Result<(Connection, Vec<ConnectionWarning>)> {
    let host = entry.map(|e| &e.name);
    let configured = config.http_timeout(host.map(HostKey::as_str));
    let timeout = match cap {
        Some(cap) => HttpTimeout::after(configured.get().map_or(cap, |set| set.min(cap))),
        None => configured,
    };
    let spec = ConnectionSpec {
        host,
        flag_insecure: globals.insecure_skip_tls_verify,
        settings: entry.map(|e| &e.settings),
        timeout,
    };
    Connection::resolve(spec, SYS_ENV)
}

/// The certificate-checks-off warning, once per process per [`InsecureSource`].
fn warn_insecure_once(source: &InsecureSource) {
    if first_sight(source) {
        let kind = ErrorKind::TlsVerificationDisabled { source: source.clone() };
        exit::warn(&Error::new(kind), exit::color());
    }
}

/// Whether this process has not yet warned about `source`, recording that it now has.
fn first_sight(source: &InsecureSource) -> bool {
    static WARNED: std::sync::Mutex<std::collections::BTreeSet<InsecureSource>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(source.clone())
}

/// An API client builder with fjo's user agent and `conn`, and during a dry run, or while only
/// looking, the session's log, so that no client a command makes can send a write then. The one place a
/// [`Client`] for a command starts.
///
/// `hosts` is every instance fjo knows, for the client to keep `creds` from those beside its own
/// on the same address.
pub fn client_builder(
    hosts: &Hosts,
    url: &str,
    creds: impl Into<HttpCredentials>,
    conn: &Connection,
) -> ClientBuilder {
    let builder =
        upkeep_client_builder(hosts, url, creds, conn).on_write(crate::session::note_write);
    match crate::session::withholding_log() {
        Some(log) => builder.dry_run(log),
        None => builder,
    }
}

/// [`client_builder`] without the dry run, for credential upkeep only: renewing an expiring
/// OAuth token (`crate::oauth_refresh`) is something any read-only command does, and a dry run's
/// own reads need the token it renews. Nothing that changes what a command acts on may use it.
pub fn upkeep_client_builder(
    hosts: &Hosts,
    url: &str,
    creds: impl Into<HttpCredentials>,
    conn: &Connection,
) -> ClientBuilder {
    Client::builder(url, creds)
        .neighbours(hosts.urls())
        .user_agent(user_agent())
        .connection(conn.clone())
}

/// A web-route client with fjo's user agent and `conn`, and during a dry run the session's log,
/// as [`client_builder`] does for the API: a write over a web session is withheld by the client
/// itself, whoever sends it. The one place a [`WebClient`] starts.
///
/// Credential upkeep needs no exception here, unlike an OAuth token's: a lapsed session is
/// renewed by `GET /user/login`, which a dry run sends.
pub fn web_client(hosts: &Hosts, url: &str, conn: &Connection) -> Result<WebClient> {
    Ok(withholding(WebClient::with_connection(url, &user_agent(), conn)?.neighbours(hosts.urls())))
}

/// `client`, withholding its writes if this is a dry run, and saying when it sends one.
fn withholding(client: WebClient) -> WebClient {
    let client = client.on_write(crate::session::note_write);
    match crate::session::withholding_log() {
        Some(log) => client.dry_run(log),
        None => client,
    }
}

/// A test seam: whole porcelain commands, run in-process against a fake transport.
///
/// Every command builds its own [`Runtime`] from [`GlobalOpts`], so a test cannot hand it one.
/// Instead the test installs a seam on its own thread and [`Runtime::new`] builds from that: an
/// in-memory `https://forge.test` with a token and a web session, one
/// [`FakeTransport`](forgejo_core::http::FakeTransport) underneath the session's dry run for the
/// API and the web routes alike, and a fake `git`. Compiled only into tests, so the shipping
/// binary has no way to be pointed anywhere else.
#[cfg(test)]
pub mod testing {
    use std::cell::{Cell, RefCell};
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use forgejo_core::config::{Config, Hosts};
    use std::ffi::OsString;
    use std::path::PathBuf;

    use forgejo_core::context::git::{FakeGit, GitIo, GitOutput, Remote};
    use forgejo_core::http::{Auth, Credentials, RetryPolicy, Transport};

    use super::*;

    /// The host a seam's runtime speaks to.
    pub const BASE: &str = "https://forge.test";

    #[derive(Clone)]
    pub struct Seam {
        pub transport: Arc<dyn Transport>,
        /// Called for each runtime, because a command may build more than one.
        pub git: fn() -> FakeGit,
    }

    thread_local! {
        static SEAM: RefCell<Option<Seam>> = const { RefCell::new(None) };
        static PROBE_404: Cell<bool> = const { Cell::new(false) };
        static TERM: RefCell<Option<Term>> = const { RefCell::new(None) };
        static SETTINGS: RefCell<Vec<(&'static str, String)>> = const { RefCell::new(Vec::new()) };
        static TIED: Cell<bool> = const { Cell::new(false) };
        static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
        static WEB: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
        static CREDENTIAL: RefCell<Option<CredentialState>> = const { RefCell::new(None) };
        static WARNINGS: RefCell<Vec<Warned>> = const { RefCell::new(Vec::new()) };
        static BUILT: RefCell<Arc<AtomicUsize>> = RefCell::new(Arc::default());
    }

    /// How many runtimes, each of them with its credential read, this thread and the workers it
    /// handed a [`Snapshot`] built.
    pub fn runtimes_built() -> usize {
        BUILT.with(|b| b.borrow().load(Ordering::SeqCst))
    }

    /// Have every runtime this thread builds until [`clear`] keep `warning`, as one that only
    /// looks keeps what it would have printed.
    pub fn warn(warning: Warned) {
        WARNINGS.with(|w| w.borrow_mut().push(warning));
    }

    /// Have every runtime this thread builds until [`clear`] describe its credential as `state`; a
    /// seam's client sends a fixed token whatever it says.
    pub fn credential(state: CredentialState) {
        CREDENTIAL.with(|c| *c.borrow_mut() = Some(state));
    }

    /// This thread's seam and what goes with it, for a worker thread that builds a runtime of its
    /// own: all of it is per thread.
    pub struct Snapshot {
        seam: Option<Seam>,
        settings: Vec<(&'static str, String)>,
        credential: Option<CredentialState>,
        web: Option<Option<String>>,
        tied: bool,
        built: Arc<AtomicUsize>,
    }

    impl Snapshot {
        pub fn take() -> Self {
            Self {
                seam: installed(),
                settings: SETTINGS.with(|c| c.borrow().clone()),
                credential: CREDENTIAL.with(|c| c.borrow().clone()),
                web: web_session(),
                tied: TIED.get(),
                built: BUILT.with(|b| b.borrow().clone()),
            }
        }

        pub fn restore(self) {
            SEAM.with(|s| *s.borrow_mut() = self.seam);
            SETTINGS.with(|c| *c.borrow_mut() = self.settings);
            CREDENTIAL.with(|c| *c.borrow_mut() = self.credential);
            WEB.with(|w| *w.borrow_mut() = self.web);
            TIED.set(self.tied);
            BUILT.with(|b| *b.borrow_mut() = self.built);
        }
    }

    /// The terminal [`draw_for`] set, if any.
    pub(super) fn drawn_for() -> Option<Term> {
        TERM.with(|t| *t.borrow())
    }

    /// Told of each git command as it is about to run, with the directory it runs in. What it
    /// answers is the outcome instead: a command that fails.
    pub type Watch = Rc<dyn Fn(Option<&Path>, &[String]) -> Option<GitOutput>>;

    /// Have `watch` see every git command on this thread until it is replaced. [`clear`] leaves
    /// it, so it can follow several command lines.
    pub fn watch_git(watch: Option<Watch>) {
        WATCH.with(|w| *w.borrow_mut() = watch);
    }

    /// Ask for the repository after a 404 under it, as a real client does, until [`clear`]. Off
    /// by default, for the tests that count requests.
    pub fn probe_404() {
        PROBE_404.set(true);
    }

    /// Save a second host at [`BASE`]'s name, on another port, until [`clear`]: a checkout whose
    /// remote is `git@forge.test:o/r.git` is then on either, and [`BASE`] is only the active one.
    pub fn tie() {
        TIED.set(true);
    }

    /// Make every [`Runtime::new`] on this thread use `seam` until [`clear`].
    pub fn install(seam: Seam) {
        SEAM.with(|s| *s.borrow_mut() = Some(seam));
    }

    pub fn clear() {
        SEAM.with(|s| *s.borrow_mut() = None);
        PROBE_404.set(false);
        TIED.set(false);
        TERM.with(|t| *t.borrow_mut() = None);
        SETTINGS.with(|c| c.borrow_mut().clear());
        WEB.with(|w| *w.borrow_mut() = None);
        CREDENTIAL.with(|c| *c.borrow_mut() = None);
        WARNINGS.with(|w| w.borrow_mut().clear());
    }

    /// Have the web session be `login`'s, or have none, until [`clear`]. It is the account's own
    /// by default.
    pub fn web_session_of(login: Option<&str>) {
        WEB.with(|w| *w.borrow_mut() = Some(login.map(str::to_owned)));
    }

    pub(super) fn web_session() -> Option<Option<String>> {
        WEB.with(|w| w.borrow().clone())
    }

    /// Draw for `term` rather than a pipe in every runtime this thread builds, until [`clear`]:
    /// for a test of what a command does on a terminal.
    pub fn draw_for(term: Term) {
        TERM.with(|t| *t.borrow_mut() = Some(term));
    }

    /// Set `key` to `value` in the configuration every runtime on this thread reads, until
    /// [`clear`]: an `editor`, a `prompt = "disabled"`.
    pub fn configure(key: &'static str, value: &str) {
        SETTINGS.with(|c| c.borrow_mut().push((key, value.to_owned())));
    }

    pub(super) fn installed() -> Option<Seam> {
        SEAM.with(|s| s.borrow().clone())
    }

    /// The configuration a seam stands for: nothing in `config.toml`, and `hosts.toml` holding
    /// [`BASE`] as the active host. For the commands that read configuration without a
    /// [`Runtime`] (`auth`'s), so they too run hermetically under a seam.
    pub fn config() -> Result<(Config, Hosts)> {
        // Paths that are never written: nothing saves, and a test that tried would fail loudly
        // on a directory that does not exist rather than litter the real one.
        let nowhere = Path::new("/nonexistent/fjo-test");
        let mut hosts = Hosts::empty_at(&nowhere.join("hosts.toml"));
        let host = hosts.add_host(BASE)?.name.clone();
        hosts.set_active(&host)?;
        if TIED.get() {
            hosts.add_host(&format!("{BASE}:3000"))?;
        }
        let mut config = Config::empty_at(nowhere);
        for (key, value) in SETTINGS.with(|c| c.borrow().clone()) {
            config.set(None, key, &value)?;
        }
        Ok((config, hosts))
    }

    /// A signed-in web session for `login`, far from expiring.
    pub(super) fn web_credential(login: &str) -> WebCredential {
        let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * 30);
        let mut cred = WebCredential::new(login, "remember".to_owned().into(), expires);
        cred.session = Some("session".to_owned().into());
        cred
    }

    /// Whether a seam is installed on this thread.
    pub fn active() -> bool {
        installed().is_some()
    }

    /// The only git a unit test can run: the installed seam's, or none. See [`plain`].
    pub struct TestGit {
        fake: Option<FakeGit>,
        dir: Option<PathBuf>,
    }

    impl TestGit {
        pub(super) fn new(cli: &GitCli) -> Self {
            Self {
                fake: installed().map(|seam| (seam.git)()),
                dir: cli.dir().map(Path::to_path_buf),
            }
        }

        #[track_caller]
        fn fake(&self) -> &FakeGit {
            self.fake.as_ref().expect("a unit test ran git with no fake installed")
        }
    }

    /// `git <argv>` in `dir`, on the checkout `git`: a command as pasted after a run.
    pub fn run_git(dir: Option<&Path>, git: fn() -> FakeGit, argv: &[&str]) -> Result<()> {
        let git = TestGit { fake: Some(git()), dir: dir.map(Path::to_path_buf) };
        git.run(argv).map(|_| ())
    }

    impl GitCtx for TestGit {
        fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
            let words: Vec<String> = argv.iter().map(|w| w.to_string_lossy().into()).collect();
            let watch = WATCH.with(|w| w.borrow().clone());
            match watch.and_then(|watch| watch(self.dir.as_deref(), &words)) {
                Some(answer) => Ok(answer),
                None => self.fake().exec(argv, io),
            }
        }
        fn git_dir(&self) -> Result<Option<PathBuf>> {
            self.fake().git_dir()
        }
        fn remotes(&self) -> Result<Vec<Remote>> {
            self.fake().remotes()
        }
        fn config_get(&self, key: &str) -> Result<Option<String>> {
            self.fake().config_get(key)
        }
        fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
            self.fake().config_get_regexp(pattern)
        }
        fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
            self.run(&["config", "--local", key, value]).map(|_| ())
        }
        fn config_unset_local(&self, key: &str) -> Result<()> {
            self.run(&["config", "--local", "--unset-all", key]).map(|_| ())
        }
        fn current_branch(&self) -> Result<Option<String>> {
            self.fake().current_branch()
        }
    }

    /// [`Staged`] from [`config`], the seam's checkout and no environment.
    pub(super) fn staged(globals: &GlobalOpts) -> Result<Staged> {
        let (config, mut hosts) = config()?;
        let resolver = checkout_git(None);
        let env = forgejo_core::config::MapEnv::new();
        let (chosen, repo) = locate(globals, &mut hosts, &plain(resolver.clone()), &env)?;
        Ok(Staged { config, hosts, chosen, repo, warnings: Vec::new(), resolver })
    }

    pub(super) fn runtime(seam: Seam, globals: &GlobalOpts) -> Result<Runtime> {
        BUILT.with(|b| b.borrow().fetch_add(1, Ordering::SeqCst));
        let (config, mut hosts) = config()?;
        let host =
            hosts.active()?.cloned().ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let tied = if TIED.get() {
            let env = forgejo_core::config::MapEnv::new();
            locate(globals, &mut hosts, &plain(checkout_git(None)), &env)?.0.tied
        } else {
            None
        };
        let client = client_builder(
            &hosts,
            BASE,
            Credentials::new(Auth::token("t")),
            &Connection::default(),
        )
        .transport(seam.transport)
        .retry(RetryPolicy::none())
        .probe_404(PROBE_404.get())
        .build()?;
        crate::session::ran_against(&host);
        crate::session::adopt_host_prompt(config.prompt(Some(host.as_str())));
        Ok(Runtime {
            config,
            host: Instance::new(host, &hosts),
            hosts,
            login: Some("tester".to_owned()),
            credential: CREDENTIAL.with(|c| c.borrow().clone()).unwrap_or_else(|| {
                let entry = "fjo:tester@forge.test".to_owned();
                CredentialState::Token { source: TokenSource::Keyring { entry } }
            }),
            warnings: Kept(std::sync::Arc::new(std::sync::Mutex::new(
                WARNINGS.with(|w| w.borrow().clone()),
            ))),
            client,
            term: TERM.with(|t| *t.borrow()).unwrap_or_else(Term::piped),
            git: guarded(checkout_git(crate::session::checkout_path(None).as_ref()), None),
            debug: globals.debug,
            connection: Connection::default(),
            trusted: TrustedRoots::default(),
            git_prompts: false,
            job: None,
            env_secrets_for: EnvSecrets::default(),
            env_session: None,
            repo: OnceCell::new(),
            named_by_url: Cell::new(false),
            tied,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `--login bob` where there is no bob taken for "no repository here", and
    /// the packages of whoever is logged in deleted.
    #[test]
    fn an_unknown_login_is_not_taken_for_no_repository() {
        let env = forgejo_core::config::MapEnv::new();
        let after = |kind| unless_unsaid::<()>(Err(Error::new(kind)), &GlobalOpts::default(), &env);
        let unknown = ErrorKind::UnknownLogin {
            host: "forge.test".into(),
            login: "bob".into(),
            var: None,
            known: vec!["ada".into()],
        };
        assert!(matches!(after(unknown).unwrap_err().kind(), ErrorKind::UnknownLogin { .. }));
        assert!(after(ErrorKind::NotAGitRepo).unwrap().is_none());
    }

    /// Bug this prevents: a keyring nobody has unlocked read as one with no login in it.
    #[test]
    fn a_locked_keyring_is_told_from_an_empty_one() {
        use forgejo_core::error::KeyringCause::{Denied, Locked, NoBackend};
        let after = |cause| CredentialState::none(&[ErrorKind::KeyringUnavailable { cause }]);
        assert_eq!(after(Locked), CredentialState::Locked);
        assert_eq!(after(Denied), CredentialState::Locked);
        assert_eq!(after(NoBackend), CredentialState::None);
        assert_eq!(CredentialState::none(&[]), CredentialState::None);
    }

    /// Bug this prevents: a test of `repo create --source . --push` pushing the checkout it is
    /// run from to its real remote, because only [`Runtime::git`] was the seam's.
    #[test]
    fn a_seams_git_is_the_only_git_a_command_can_reach() {
        use forgejo_core::context::git::FakeGit;
        testing::install(testing::Seam {
            transport: std::sync::Arc::new(forgejo_core::http::FakeTransport::new()),
            git: || FakeGit::repo().with_branch("only-in-the-fake"),
        });
        let rt = Runtime::new(&GlobalOpts::default()).unwrap();
        for git in [rt.git_in("."), rt.git_here()] {
            assert_eq!(git.current_branch().unwrap().as_deref(), Some("only-in-the-fake"));
        }
        testing::clear();
    }

    /// With no fake installed, any git fails the test rather than running: a write, a read, and
    /// what a dry run passes on.
    #[test]
    fn git_with_no_fake_fails_the_test() {
        let runs = |act: fn(&dyn GitCtx)| {
            std::panic::catch_unwind(|| act(guarded(GitCli::in_dir("/nonexistent"), None).as_ref()))
        };
        for act in [
            (|git| drop(git.run(&["push"]))) as fn(&dyn GitCtx),
            |git| drop(git.remotes()),
            |git| drop(git.git_dir()),
        ] {
            assert!(runs(act).is_err());
        }
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        assert!(runs(|git| drop(git.remotes())).is_err());
        crate::session::begin(&GlobalOpts::default());
    }

    /// Bug this prevents: a hint naming a plain-http instance adopted from the environment as
    /// `--host h:3000`, which a later run reads as https. Such a host is named by its address;
    /// an https one, and a saved local one, keep their names.
    #[test]
    fn a_plain_http_host_is_named_by_its_address_in_every_hint() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::error::render::command;
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("https://secure.example").unwrap();
        hosts.add_host("http://localhost:3000").unwrap();
        let env =
            MapEnv::new().with("FJO_HOST", "http://plain.example:3000").with("FJO_TOKEN", "t");
        hosts.adopt_env_host(None, &env).unwrap();

        spell_hosts(&hosts);
        assert_eq!(
            command("repo view", Some("plain.example:3000"), None),
            "fjo repo view --host http://plain.example:3000"
        );
        assert_eq!(
            command("repo view", Some("secure.example"), None),
            "fjo repo view --host secure.example"
        );
        assert_eq!(
            command("repo view", Some("localhost:3000"), None),
            "fjo repo view --host localhost:3000"
        );
    }

    /// Bug this prevents: the environment's last-resort instance URL being taken when nothing
    /// can authenticate to it, replacing "no host is set up" with a confusing 401 later.
    #[test]
    fn the_env_fallback_is_taken_only_when_it_is_usable() {
        use forgejo_core::config::MapEnv;
        let empty = || Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        let url = "https://ci.example";

        let no_token = MapEnv::new().with("FJ_FALLBACK_HOST", url);
        let e =
            resolve_host(None, &mut empty(), &no_token).expect_err("nothing to authenticate with");
        assert!(matches!(e.kind(), ErrorKind::NoHostConfigured), "{e:?}");

        let token = MapEnv::new().with("FJ_FALLBACK_HOST", url).with("FORGEJO_TOKEN", "t");
        assert_eq!(resolve_host(None, &mut empty(), &token).unwrap().host.as_str(), "ci.example");

        let mut known = empty();
        known.add_host(url).unwrap();
        // hosts.toml knows it but has no `active` and two hosts, so it names none itself.
        known.add_host("https://other.example").unwrap();
        assert_eq!(resolve_host(None, &mut known, &no_token).unwrap().host.as_str(), "ci.example");
    }

    /// Bug this prevents: a typo in `FJ_FALLBACK_HOST` hiding `FORGEJO_SERVER_URL` behind it.
    #[test]
    fn an_invalid_fallback_falls_through_to_the_jobs_instance() {
        use forgejo_core::config::MapEnv;
        let env = MapEnv::new()
            .with("FJ_FALLBACK_HOST", "https://")
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example");
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        let e = resolve_host(None, &mut hosts, &env).expect_err("a fallback needs a token");
        assert!(matches!(e.kind(), ErrorKind::NoHostConfigured), "{e:?}");
        let env = env.with("FORGEJO_TOKEN", "t");
        assert_eq!(resolve_host(None, &mut hosts, &env).unwrap().host.as_str(), "ci.example");
        let env = env.with("FJO_CREDENTIAL_STORE", "keyring");
        let job = job_host(&mut hosts, &env).unwrap();
        assert_eq!(job.as_ref().map(HostKey::as_str), Some("ci.example"), "read all the same");
    }

    /// Bug this prevents: a job's token withheld from the job's own instance because the runner
    /// spells its URL otherwise than `hosts.toml` saves it.
    #[test]
    fn a_jobs_token_is_for_its_instance_under_the_name_it_is_saved_as() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let text = "[[hosts]]\nname = \"CI.example\"\nurl = \"https://ci.example\"\n";
        std::fs::write(&path, text).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = forgejo_core::config::MapEnv::new()
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example")
            .with("FORGEJO_TOKEN", "t");
        let chosen = resolve_host(None, &mut hosts, &env).unwrap();
        assert_eq!(chosen.host.as_str(), "CI.example");
        assert_eq!(chosen.env_secrets_for.token, Some(chosen.host));
    }

    /// Where a job's token goes. Bug this prevents: a self-hosted runner whose `hosts.toml` has an
    /// active host, or a job that checks out a mirror, sending the token Forgejo made for the job
    /// to some other server.
    #[test]
    fn a_jobs_token_goes_to_the_instance_the_job_runs_on() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let hosts = || {
            let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
            let active = hosts.add_host("https://active.example").unwrap().name.clone();
            hosts.set_active(&active).unwrap();
            hosts
        };
        let job = MapEnv::new()
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example")
            .with("FJ_FALLBACK_HOST", "https://fallback.example")
            .with("FORGEJO_TOKEN", "t");
        let on = |remote: &str| FakeGit::repo().with_remote("origin", remote);
        let find = |globals: &GlobalOpts, git: &FakeGit, env: &MapEnv| {
            locate(globals, &mut hosts(), git, env).map(|(chosen, ctx)| {
                let host = chosen.host;
                if let Some(ctx) = ctx {
                    assert_eq!(ctx.host.key(), &host);
                }
                host.to_string()
            })
        };
        let plain = GlobalOpts::default();
        let repo = |r: &str| GlobalOpts { repo: r.parse().ok(), ..GlobalOpts::default() };
        let nowhere = FakeGit::not_a_repo();

        assert_eq!(find(&plain, &nowhere, &job).unwrap(), "ci.example");
        assert_eq!(find(&repo("o/r"), &nowhere, &job).unwrap(), "ci.example");
        let own = on("https://ci.example/o/r.git");
        assert_eq!(find(&plain, &own, &job).unwrap(), "ci.example");

        // A checkout of another instance fjo knows is refused, with -R owner/name too.
        let foreign = on("https://active.example/o/r.git");
        for globals in [&plain, &repo("o/r")] {
            let e = find(globals, &foreign, &job).expect_err("refused");
            assert_eq!(e.exit_code(), 2);
            let said = e.to_string();
            assert!(said.contains("active.example") && said.contains("ci.example"), "{said}");
        }
        // One it does not know names no host at all, and no repository either.
        let mirror = on("https://github.test/o/r.git");
        assert_eq!(find(&plain, &mirror, &job).unwrap(), "ci.example");

        // Naming the host is a decision, however it is named.
        let host = GlobalOpts { host: Some("active.example".into()), ..GlobalOpts::default() };
        assert_eq!(find(&host, &foreign, &job).unwrap(), "active.example");
        assert_eq!(find(&repo("active.example/o/r"), &nowhere, &job).unwrap(), "active.example");
        for var in ["FJO_HOST", "FORGEJO_HOST"] {
            let env = job.clone().with(var, "active.example");
            assert_eq!(find(&plain, &nowhere, &env).unwrap(), "active.example", "{var}");
        }
        let env = job.clone().with("FORGEJO_REPO", "active.example/o/r");
        assert_eq!(find(&plain, &own, &env).unwrap(), "active.example");

        // Without the job's token nothing changes: `hosts.toml` and the checkout decide.
        let no_token = MapEnv::new()
            .with("FORGEJO_ACTIONS", "true")
            .with("FORGEJO_SERVER_URL", "https://ci.example");
        assert_eq!(find(&plain, &foreign, &no_token).unwrap(), "active.example");
        // And neither does a token outside a job.
        let laptop = job.with("FORGEJO_ACTIONS", "false");
        assert_eq!(find(&plain, &nowhere, &laptop).unwrap(), "active.example");
    }

    /// Bug this prevents: a repository given as an argument looked up on the active host, in a
    /// checkout whose remotes are all on another, because no one of them ranks above the rest.
    #[test]
    fn remotes_of_one_rank_on_one_host_say_the_host() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("https://code.example").unwrap();
        let active = hosts.add_host("https://active.example").unwrap().name.clone();
        hosts.set_active(&active).unwrap();
        for (second, host, tied) in
            [("code.example", "code.example", false), ("active.example", "active.example", true)]
        {
            let git = FakeGit::repo()
                .with_remote("aa", "https://code.example/me/proj.git")
                .with_remote("bb", &format!("https://{second}/them/proj.git"));
            let found = locate(&GlobalOpts::default(), &mut hosts, &git, &MapEnv::new());
            let (chosen, ctx) = found.unwrap();
            assert_eq!((chosen.host.as_str(), chosen.tied.is_some()), (host, tied));
            assert!(ctx.is_none(), "which of the two repositories is still open");
        }
    }

    /// Bug this prevents: `fjo api user` and `fjo repo list`, which are about no repository, stopped
    /// in a checkout whose remotes are on an instance that is saved twice. A command that names a
    /// repository has to know which one, so for that it is kept.
    #[test]
    fn remotes_on_an_instance_saved_twice_stop_only_what_needs_them() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let twin = r#"active = "active.example"

[[hosts]]
name = "127.0.0.1:4102"
url = "http://127.0.0.1:4102"

[[hosts]]
name = "http://127.0.0.1:4102"
url = "http://127.0.0.1:4102"

[[hosts]]
name = "active.example"
url = "https://active.example"
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(&path, twin).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let git = FakeGit::repo()
            .with_remote("aa", "http://127.0.0.1:4102/me/proj.git")
            .with_remote("bb", "http://127.0.0.1:4102/them/proj.git");
        let found = locate(&GlobalOpts::default(), &mut hosts, &git, &MapEnv::new());
        let (chosen, _) = found.expect("the host is the active one's");
        assert_eq!(chosen.host.as_str(), "active.example");
        let e = settled(chosen.tied.as_ref()).expect_err("a repository could be on either");
        assert!(e.to_string().contains("for the same instance"), "{e}");
    }

    /// Bug this prevents: `-R unknown.example/o/r` quietly going to the active host instead.
    #[test]
    fn a_repository_on_an_unknown_host_is_refused() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("https://active.example").unwrap();
        let globals =
            GlobalOpts { repo: "unknown.example/o/r".parse().ok(), ..GlobalOpts::default() };
        let e = locate(&globals, &mut hosts, &FakeGit::not_a_repo(), &MapEnv::new())
            .expect_err("refused");
        assert!(matches!(e.kind(), ErrorKind::UnknownHost { .. }), "{e:?}");
    }

    /// Bug this prevents: a dry run rewriting `hosts.toml` to record which credential store
    /// answered. Every caller goes through this one function.
    #[test]
    fn a_dry_run_does_not_record_the_credential_store() {
        use forgejo_core::config::CredentialStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let mut hosts = Hosts::empty_at(&path);
        let key = hosts.add_host("https://h.example").unwrap().name.clone();
        hosts.set_cached_store(&key, CredentialStore::File);
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        remember_store(&mut hosts);
        assert!(!path.exists(), "a dry run wrote hosts.toml");
        crate::session::begin(&GlobalOpts::default());
        remember_store(&mut hosts);
        assert!(path.exists());
    }

    /// Bug this prevents: the environment's last-resort instance URL naming an instance
    /// `hosts.toml` saves twice reported as "no host is set up", hiding the refusal that names
    /// both entries and how to remove either.
    #[test]
    fn the_env_fallback_passes_on_a_refusal() {
        use forgejo_core::config::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"ci.example\"\nurl = \"https://ci.example\"\n\
             [[hosts]]\nname = \"CI.Example\"\nurl = \"https://ci.example\"\n",
        )
        .unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = MapEnv::new().with("FJ_FALLBACK_HOST", "https://ci.example");
        let e = resolve_host(None, &mut hosts, &env).expect_err("refused");
        assert!(e.to_string().contains("for the same instance"), "{e}");
    }

    /// Bug this prevents: a backport picked onto the branch of whoever ran it from a git alias,
    /// because the `GIT_DIR` of the alias went to the worktree's git as well.
    #[test]
    fn only_where_fjo_started_the_environment_names_the_repository() {
        let is = |dir: &str| is_where_fjo_started(Path::new(dir));
        assert!(is(".") && is("./"));
        assert!(!is("src") && !is("/nonexistent"));
    }

    /// Bug this prevents: a command handing `git_in` the relative directory git just cloned into
    /// under `--cwd`, and the context then running in the shell's directory instead.
    /// Bug this prevents: a relative `--cwd` (`--cwd ../other`) joined onto a path twice, so
    /// `git_in("proj")` ran in `../other/../other/proj`. `--cwd` is made absolute when parsed, and
    /// a checkout path is resolved once, into a type nothing resolves again.
    #[test]
    fn a_relative_cwd_is_resolved_once() {
        let globals = GlobalOpts { cwd: ".".parse().ok(), ..GlobalOpts::default() };
        // `--cwd` is made absolute, not canonical; compared like with like.
        let here = std::path::absolute(".").unwrap();
        assert_eq!(globals.cwd.as_ref().map(|c| c.path().to_path_buf()), Some(here.clone()));
        crate::session::begin(&globals);
        let dir = crate::session::checkout_path(Some(Path::new("proj")));
        assert_eq!(dir.as_ref().map(|d| d.as_path()), Some(here.join("proj").as_path()));
        assert_eq!(checkout_git(dir.as_ref()).dir(), Some(here.join("proj").as_path()));
        crate::session::begin(&GlobalOpts::default());
    }

    #[test]
    fn git_in_runs_a_relative_directory_under_cwd() {
        let base = std::env::temp_dir();
        let globals = GlobalOpts {
            cwd: base.to_string_lossy().parse().ok(),
            dry_run: true,
            ..GlobalOpts::default()
        };
        crate::session::begin(&globals);
        let dir = crate::session::checkout_path(Some(Path::new("clone")));
        let git = guarded(checkout_git(dir.as_ref()), dir);
        let e = git.run(&["push"]).expect_err("withheld");
        assert!(forgejo_core::dry_run::withheld(&e));
        let log = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
        let line = log.first().map(ToString::to_string).unwrap_or_default();
        assert!(line.contains(&base.join("clone").display().to_string()), "{line}");
        crate::session::begin(&GlobalOpts::default());
    }

    fn config() -> Config {
        Config::empty_at(Path::new("/nonexistent/fjo-test"))
    }

    #[test]
    fn tls_verification_is_off_only_when_the_flag_or_the_setting_says() {
        let plain = HostEntry::from_input("git.example.org").unwrap();
        let conn = connection(&GlobalOpts::default(), &config(), Some(&plain)).unwrap();
        assert_eq!(conn.tls(), &TlsPolicy::Verify);
        let g = GlobalOpts { insecure_skip_tls_verify: true, ..GlobalOpts::default() };
        let conn = connection(&g, &config(), None).unwrap();
        assert_eq!(conn.tls(), &TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag));

        let mut entry = HostEntry::from_input("git.example.org").unwrap();
        entry.settings.insecure = forgejo_core::config::Insecure::SkipVerification;
        let conn = connection(&GlobalOpts::default(), &config(), Some(&entry)).unwrap();
        assert_eq!(
            conn.tls(),
            &TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: entry.name.clone() })
        );
    }

    /// Bug this prevents: a client built beside the seam, which then ignores the host's CA,
    /// client certificate, headers and stall timeout. Test modules may build their own (over a
    /// fake transport); shipping code goes through `client_builder`, `upkeep_client_builder` or
    /// `web_client`. `fjo upgrade` is the one exception: it talks to GitHub, not an instance.
    #[test]
    fn no_client_is_built_outside_the_runtime_seam() {
        const OWNERS: &[&str] = &["runtime.rs", "cmd/support/testing.rs", "cmd/upgrade/mod.rs"];
        const BUILDERS: &[&str] = &[
            "Client::builder(",
            "WebClient::with_",
            "WebClient::new(",
            "ReqwestTransport::",
            "reqwest::Client::builder",
            "danger_accept_invalid_certs",
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                if !rel.ends_with(".rs") || OWNERS.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Unit tests build clients over fake transports; only shipping code counts.
                let shipping = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
                for (n, line) in shipping.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    if BUILDERS.iter().any(|b| code.contains(b)) {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "build clients through runtime::client_builder:\n{}",
            offenders.join("\n")
        );
    }

    /// Bug this prevents: one connection built from the active host and reused, so host A's
    /// client certificate and headers reach host B (`auth status` checks every host in one
    /// process).
    #[test]
    fn each_host_gets_its_own_connection() {
        let mut a = HostEntry::from_input("a.example").unwrap();
        a.settings.headers.set("X-A: 1".parse().unwrap());
        let mut b = HostEntry::from_input("b.example").unwrap();
        b.settings.headers.set("X-B: 2".parse().unwrap());
        let names = |e: &HostEntry| -> Vec<String> {
            let conn = connection(&GlobalOpts::default(), &config(), Some(e)).unwrap();
            conn.header_names().map(ToString::to_string).collect()
        };
        assert_eq!(names(&a), ["x-a"]);
        assert_eq!(names(&b), ["x-b"]);
    }

    /// Bug this prevents: the warning repeated for every client a command builds, or a second
    /// source (a host's setting after the flag) swallowed because something already warned.
    #[test]
    fn the_tls_warning_names_the_host_setting_once() {
        let setting = InsecureSource::Setting { host: HostKey::parse("once.example").unwrap() };
        assert!(first_sight(&setting));
        assert!(!first_sight(&setting));
        let other = InsecureSource::Setting { host: HostKey::parse("twice.example").unwrap() };
        assert!(first_sight(&other));
        let rendered = render::headline(&ErrorKind::TlsVerificationDisabled { source: setting });
        assert!(rendered.contains("once.example"), "{rendered}");
    }

    #[test]
    fn max_retries_counts_retries_not_attempts() {
        // Bug this prevents: `--max-retries 3` sending three requests instead of four, or
        // `--no-retry` still retrying once.
        let g = GlobalOpts { max_retries: Some(3), ..GlobalOpts::default() };
        assert_eq!(retry_policy(&g).max, 4);
        let g = GlobalOpts { no_retry: true, max_retries: Some(3), ..GlobalOpts::default() };
        assert_eq!(retry_policy(&g).max, 1);
        assert_eq!(retry_policy(&GlobalOpts::default()).max, RetryPolicy::default().max);
    }

    #[test]
    fn a_wait_notice_names_the_host_the_reason_and_the_next_attempt() {
        let n = WaitNotice {
            host: "git.example.org".to_owned(),
            attempt: 1,
            of: 3,
            after: Duration::from_millis(2500),
            reason: forgejo_core::http::retry::RetryReason::RateLimited,
        };
        let line = wait_line(&n);
        assert!(line.contains("git.example.org"), "{line}");
        assert!(line.contains("rate limited"), "{line}");
        assert!(line.contains("attempt 2 of 3"), "{line}");
        let reason = forgejo_core::http::retry::RetryReason::TimedOut(Duration::from_secs(30));
        let line = wait_line(&WaitNotice { reason, ..n });
        assert!(line.contains("is not answering (http_timeout 30s); waiting"), "{line}");
    }

    /// Bug this prevents: what the client warns about while only looking (an `http://` instance
    /// answering from `https://`) dropped instead of reported. It is kept, about the client.
    #[test]
    fn a_kept_client_warning_is_handed_over_once() {
        let kept = Kept::default();
        kept.push(upgraded("http://git.example.org", "https://git.example.org"));
        let taken = kept.take();
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0].about, About::Client);
        assert!(taken[0].headline.contains("https://git.example.org"), "{taken:?}");
        assert!(taken[0].remedy.is_some(), "{taken:?}");
        assert!(kept.take().is_empty(), "handed over once");
    }

    /// `fjo doctor` says why a command here would use its host, for each place one can come from.
    #[test]
    fn a_chosen_host_says_where_it_comes_from() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let dir = tempfile::tempdir().unwrap();
        let saved = |active: bool, extra: bool| {
            let active = if active { "active = \"a.example\"\n" } else { "" };
            let host = |n: &str| format!("[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\n");
            let extra = if extra { host("b.example") } else { String::new() };
            let path = dir.path().join("hosts.toml");
            std::fs::write(&path, format!("{active}{}{extra}", host("a.example"))).unwrap();
            Hosts::load_at(&path).unwrap()
        };
        let why = |globals: &GlobalOpts, mut hosts: Hosts, git: FakeGit, env: MapEnv| {
            let (chosen, repo) = locate(globals, &mut hosts, &git, &env).unwrap();
            assert_eq!(chosen.host.as_str(), "a.example");
            chosen.why(repo.as_ref(), &hosts, &env)
        };
        let none = GlobalOpts::default();
        let flag = GlobalOpts { host: Some("a.example".into()), ..GlobalOpts::default() };
        let repo = GlobalOpts { repo: "a.example/o/r".parse().ok(), ..GlobalOpts::default() };
        let checkout = || FakeGit::repo().with_remote("origin", "https://a.example/o/r.git");
        let nowhere = FakeGit::not_a_repo;
        let var = |name: &str| MapEnv::new().with(name, "a.example");

        assert_eq!(why(&flag, saved(false, true), nowhere(), MapEnv::new()), "from --host");
        assert_eq!(why(&none, saved(false, true), nowhere(), var("FJO_HOST")), "from $FJO_HOST");
        assert_eq!(
            why(&none, saved(false, true), nowhere(), var("FORGEJO_HOST")),
            "from $FORGEJO_HOST"
        );
        assert_eq!(
            why(&none, saved(false, true), checkout(), MapEnv::new()),
            "from the checkout's remote \"origin\""
        );
        let from_flag = why(&repo, saved(false, true), nowhere(), MapEnv::new());
        assert!(from_flag.starts_with("with the repository from"), "{from_flag}");
        assert_eq!(
            why(&none, saved(true, true), nowhere(), MapEnv::new()),
            "the active host in hosts.toml"
        );
        assert_eq!(
            why(&none, saved(false, false), nowhere(), MapEnv::new()),
            "the only host in hosts.toml"
        );
        let fallback = why(&none, saved(false, true), nowhere(), var("FJ_FALLBACK_HOST"));
        assert!(fallback.starts_with("from $FJ_FALLBACK_HOST"), "{fallback}");
        let job =
            var("FORGEJO_SERVER_URL").with("FORGEJO_ACTIONS", "true").with("FORGEJO_TOKEN", "t");
        let job = why(&none, saved(false, true), nowhere(), job);
        assert!(job.contains("Forgejo Actions job"), "{job}");
    }

    /// Bug this prevents: `fjo doctor` or a completion sending a write because a bug asked for
    /// one. A runtime that only looks withholds it, `--dry-run` or not.
    #[test]
    fn inspect_withholds_a_write_even_without_dry_run() {
        use forgejo_core::http::{Method, Request};
        crate::session::begin(&GlobalOpts::default());
        let fake = std::sync::Arc::new(crate::cmd::support::testing::transport());
        testing::install(testing::Seam {
            transport: fake.clone(),
            git: forgejo_core::context::git::FakeGit::repo,
        });
        let how = Inspect { request_timeout: Duration::from_secs(1), retry: RetryPolicy::none() };
        let rt = Runtime::inspect(&GlobalOpts::default(), how).unwrap();
        let sent =
            block_on_value(rt.client().empty(Request::new(Method::POST, "/repos/o/r/issues")));
        testing::clear();
        crate::session::begin(&GlobalOpts::default());
        let e = sent.expect_err("withheld");
        assert!(forgejo_core::dry_run::withheld(&e), "{e:?}");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// Nothing may be asked while only looking, whatever the terminal.
    #[test]
    fn inspect_never_prompts() {
        use crate::cmd::support::interact::{Asking, Why, refusal};
        crate::session::begin(&GlobalOpts::default());
        crate::session::begin_inspect();
        assert_eq!(refusal(Asking::Question, false), Some(Why::Inspect));
        assert_eq!(refusal(Asking::Editor, false), Some(Why::Inspect));
        crate::session::begin(&GlobalOpts::default());
        assert!(!crate::session::inspecting());
    }

    /// The token itself must never appear in a source description; only where it came from.
    #[test]
    fn a_token_source_names_the_place_not_the_secret() {
        assert_eq!(
            describe_source(Some(&TokenSource::Env { var: "FORGEJO_TOKEN".to_owned() })),
            "$FORGEJO_TOKEN"
        );
        assert_eq!(describe_source(None), "none");
    }
}
