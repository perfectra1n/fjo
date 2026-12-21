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

use std::cell::OnceCell;
use std::time::Duration;

use forgejo_core::config::secrets::{CredStore, EnvStore, Slot};
use forgejo_core::config::{ColorPref, Config, Env, HostKey, Hosts, SystemEnv};
use forgejo_core::context::git::TrustedRoots;
use forgejo_core::context::{GitCli, GitCtx, RepoContext, ResolveOptions, resolve_repo};
use forgejo_core::error::{Error, ErrorKind, Result, TokenSource, render};
use forgejo_core::http::{
    Auth, Client, Credentials as HttpCredentials, RetryPolicy, TlsPolicy, WaitNotice,
};
use forgejo_core::oauth::StoredOauth;
use forgejo_core::web::{WebClient, WebCredential};

use crate::exit;
use crate::global::GlobalOpts;
use crate::oauth_refresh;
use crate::output::Term;

/// The process environment, as a `'static` so [`Credentials`] and [`resolve_repo`] can both
/// borrow it for the life of the program.
///
/// [`forgejo_core::config::Env`] is a trait rather than direct `std::env::var` calls because
/// `std::env::set_var` is `unsafe` in Rust 2024, which makes environment-dependent tests in
/// that crate impossible to write hermetically. The binary is the one place that legitimately
/// wants the real thing.
static SYS_ENV: SystemEnv = SystemEnv;

/// Assembled state for one invocation.
pub struct Runtime {
    config: Config,
    hosts: Hosts,
    host: HostKey,
    login: Option<String>,
    client: Client,
    term: Term,
    git: GitCli,
    debug: bool,
    /// Certificate verification for every client this invocation builds — the API client
    /// above and each [`Runtime::web_client`] — so one flag governs both.
    tls: TlsPolicy,
    /// The instance roots git skips certificate checks for, shared by every `GitCli` this
    /// runtime hands out; empty unless `--insecure-skip-tls-verify`. See
    /// [`Runtime::learn_instance_root`].
    trusted: TrustedRoots,
    /// Pre-filled by [`Runtime::new`] when resolution succeeded — it had to resolve the
    /// repository to know which host to build the client for — and resolved on first use
    /// otherwise. Still a cell rather than a plain field because resolution legitimately fails
    /// on a command that needs no repository, and that must not fail the command.
    repo: OnceCell<RepoContext>,
}

impl Runtime {
    /// Build the runtime, printing any non-fatal warnings to stderr as it goes.
    pub fn new(globals: &GlobalOpts) -> Result<Self> {
        let env: &'static dyn Env = &SYS_ENV;
        let color = exit::color();
        let mut warnings: Vec<ErrorKind> = Vec::new();

        let tls = tls_policy(globals);

        let config = Config::load(env)?;
        let mut hosts = Hosts::load_at(&config.hosts_path())?;
        warnings.extend(hosts.take_warnings());

        // Adopt a host named on the command line or in the environment that is not in
        // `hosts.toml`, provided a token is also in the environment. That is the CI pattern —
        // `FORGEJO_HOST=… FORGEJO_TOKEN=… fjo api user`, with no config file at all — and
        // without this it fails with "not one of your configured hosts". The adopted entry is
        // never persisted; see `Hosts::adopt_env_host`.
        hosts.adopt_env_host(globals.host.as_deref(), env)?;

        let git = GitCli::default();
        let (host, resolved) = client_host(globals, &hosts, &git, env)?;

        // An explicitly named login that does not exist is a usage error. An *absent* default
        // is not: `fjo api version` needs no credential, and a 401 from the server carries a
        // far better message than anything we could say here.
        let login = match globals.login.as_deref() {
            Some(u) => Some(hosts.resolve_login(&host, Some(u))?),
            None => hosts.resolve_login(&host, None).ok(),
        };

        let mut creds = forgejo_core::config::Credentials::new(env)
            .with_preference(config.credential_store(Some(host.as_str())));
        let token = match &login {
            Some(l) => creds.token(&mut hosts, &host, l)?,
            // With no login recorded there is nothing in the keyring or in `hosts.toml` to
            // find, and probing the keyring anyway would emit a "no keyring" warning on a
            // command that needs no credential. An environment token is not login-scoped, so
            // ask only for that.
            None => EnvStore::new(env).get(&host, "", Slot::Api, &hosts)?,
        };
        warnings.extend(creds.take_warnings());

        // The credential search caches which store answered, so that the next invocation does
        // not pay for a D-Bus round trip that will not work. Failing to record that is not
        // worth failing the command over.
        if let Err(e) = hosts.save_if_dirty() {
            warnings.push(*e.kind);
        }

        // A personal access token parses as `None` here and nothing below runs: one byte
        // comparison, no I/O, on the overwhelmingly common path.
        let (auth, token_source) = match &token {
            Some(t) => {
                let source = Some(t.source().clone());
                match StoredOauth::parse(t.expose()) {
                    Some(stored) => {
                        let entry_url = hosts.get(&host).map(|e| e.url.clone());
                        let fresh = match (&login, &entry_url) {
                            (Some(l), Some(url))
                                if stored.can_refresh()
                                    && stored.is_expiring(
                                        oauth_refresh::SKEW,
                                        jiff::Timestamp::now(),
                                    ) =>
                            {
                                match oauth_refresh::refresh_blocking(
                                    &stored, &mut hosts, &host, l, &mut creds, url, tls,
                                ) {
                                    Ok(fresh) => Some(fresh),
                                    // Not fatal. The command proceeds with whatever life the
                                    // old token has left, and if it has none the server's own
                                    // 401 arrives with full request context — a better message
                                    // than anything that could be produced here, where no
                                    // request has been made yet. Failing outright would also
                                    // break commands that need no credential at all.
                                    Err(e) => {
                                        warnings.push(*e.kind);
                                        None
                                    }
                                }
                            }
                            _ => None,
                        };
                        let session = fresh.unwrap_or(stored);
                        (Auth::Bearer(session.access_token.clone()), source)
                    }
                    None => (Auth::token(t.expose()), source),
                }
            }
            None => (Auth::None, None),
        };
        let mut http_creds = HttpCredentials::new(auth);
        if let Some(user) = &globals.sudo {
            http_creds = http_creds.with_sudo(user);
        }
        if let Some(code) = &globals.otp {
            http_creds = http_creds.with_otp(code);
        }

        let entry = hosts.get(&host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        let mut builder = client_builder(&entry.url, http_creds, tls)
            .retry(retry_policy(globals))
            // A wait nobody announced reads as a hang, and the user reaches for Ctrl-C in the
            // middle of a retry that was about to succeed.
            .on_wait(|n: &WaitNotice| eprintln!("{}", wait_line(n)));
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
        // Only now is the instance known, and git's TLS relaxation is scoped to its root; the
        // ROOT_URL root joins the same shared set once a repository from the API reveals it.
        let trusted = if tls == TlsPolicy::AcceptInvalidCerts {
            TrustedRoots::for_instance(client.web_base())
        } else {
            TrustedRoots::default()
        };
        let git = git.with_trusted_roots(trusted.clone());

        let term = term_for(globals, &config, &host);
        let rt = Self {
            config,
            hosts,
            host,
            login,
            client,
            term,
            git,
            debug: globals.debug,
            tls,
            trusted,
            repo: seeded(resolved),
        };

        for kind in &warnings {
            exit::warn(kind, color);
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
        }
        Ok(rt)
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The TLS policy every client of this invocation is built with. A command that builds a
    /// second client — with a different credential, say — passes this to [`client_builder`].
    pub fn tls(&self) -> TlsPolicy {
        self.tls
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn host(&self) -> &HostKey {
        &self.host
    }

    pub fn term(&self) -> &Term {
        &self.term
    }

    /// Git in `dir` rather than the current directory — a fresh clone, a new worktree — under
    /// the same TLS policy as [`Runtime::git`]. The one place such a `GitCli` is made, so a git
    /// call in a new directory cannot forget `--insecure-skip-tls-verify`.
    pub fn git_in(&self, dir: impl Into<std::path::PathBuf>) -> GitCli {
        GitCli::in_dir(dir).with_trusted_roots(self.trusted.clone())
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned, so that under
    /// `--insecure-skip-tls-verify` git reaches repositories by the address the instance names
    /// them with, which can differ from the configured one in scheme, port or path. Another host
    /// name is never learned, and is reported on stderr; see [`TrustedRoots`]. A no-op without the flag. Call it with the
    /// first repository a command gets from the API, before running git.
    pub fn learn_instance_root(&self, repo: &forgejo_model::Repository) {
        let other = self.trusted.learn_from_clone_url(&repo.clone_url, &repo.full_name);
        if let Some(other) = other {
            crate::cmd::support::warn(&format!(
                "this instance's clone URLs use {}, not {}, so git still verifies its certificate; \
                 if that fails, add the CA certificate to the system trust store",
                other.clone_url, other.configured
            ));
        }
    }

    pub fn git(&self) -> &dyn GitCtx {
        &self.git
    }

    /// The resolved repository, worked out on first use.
    ///
    /// Re-attempted after a failure rather than cached as one: the cost is a handful of `git`
    /// subprocesses, and a command that fails resolution is about to exit anyway.
    pub fn repo(&self, globals: &GlobalOpts) -> Result<&RepoContext> {
        if let Some(ctx) = self.repo.get() {
            return Ok(ctx);
        }
        let ctx = resolve_repo(&resolve_options(globals), &self.hosts, &self.git, &SYS_ENV)?;
        if self.debug {
            self.trace(&format!("repo {} via {}", ctx.slug, ctx.source));
        }
        Ok(self.repo.get_or_init(|| ctx))
    }

    /// The current branch, for `{branch}` substitution.
    pub fn branch(&self) -> Result<String> {
        self.git.current_branch()?.ok_or_else(|| {
            Error::new(ErrorKind::Usage(
                "{branch} needs a checked-out branch, and HEAD is detached (or this is not a \
                 git repository); name the branch in the path instead"
                    .to_owned(),
            ))
        })
    }

    /// One `--debug` line. Deliberately never prints headers or request bodies: the
    /// `Authorization`, `Sudo`, and `X-FORGEJO-OTP` headers are assembled inside the client,
    /// and a trace that cannot see them cannot leak them. URLs go through
    /// [`forgejo_core::http::redact::url`] so a `?token=` a user pasted into an endpoint is
    /// masked too.
    pub fn trace(&self, message: &str) {
        if self.debug {
            eprintln!("debug: {message}");
        }
    }

    pub fn is_debug(&self) -> bool {
        self.debug
    }

    /// A client for the undocumented web routes, sharing the resolved host but none of
    /// [`Client`]'s state: [`WebClient`] speaks cookies, not `Authorization`, and follows no
    /// redirects, because a redirect to `/user/login` is the signal that the session lapsed
    /// rather than something to be followed transparently.
    pub fn web_client(&self) -> Result<WebClient> {
        let entry =
            self.hosts.get(&self.host).ok_or_else(|| Error::new(ErrorKind::NoHostConfigured))?;
        web_client(&entry.url, self.tls)
    }

    /// The login `fjo web` stores and looks up its session under. Web credentials are
    /// login-scoped the same as API tokens, so a stray `$FORGEJO_TOKEN`-only environment (which
    /// leaves `login` unset) has nothing to key a web session on and must be told so, not guessed
    /// at.
    pub fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }

    /// The stored web credential for the active host and login, if any.
    ///
    /// `Ok(None)` — as opposed to an error — covers both "never logged in with `--with-password`"
    /// and "no login resolved at all"; the caller turns that into
    /// [`ErrorKind::WebSessionMissing`], which is one place to get that message right rather than
    /// two.
    pub fn load_web_credential(&mut self) -> Result<Option<WebCredential>> {
        let Some(login) = self.login.clone() else {
            return Ok(None);
        };
        let mut creds = forgejo_core::config::Credentials::new(&SYS_ENV)
            .with_preference(self.config.credential_store(Some(self.host.as_str())));
        let token = creds.secret(&mut self.hosts, &self.host, &login, Slot::Web)?;
        for kind in creds.take_warnings() {
            exit::warn(&kind, exit::color());
        }
        // `secret` looks but does not write; `hosts.toml` only changes here, once, regardless of
        // whether a credential was found.
        self.hosts.save_if_dirty()?;
        Ok(token.and_then(|t| WebCredential::parse(t.expose())))
    }

    /// Persist a web credential — freshly minted or just renewed — for the active host and
    /// login.
    ///
    /// Called before the credential is used for anything, mirroring [`crate::oauth_refresh`]'s
    /// rule for the same reason: a session sent but never written down is a session a crash
    /// between the two would throw away, forcing a second `/user/login` round trip the first one
    /// already paid for.
    pub fn store_web_credential(&mut self, cred: &WebCredential) -> Result<()> {
        let login = self.login.clone().ok_or_else(|| {
            Error::new(ErrorKind::WebSessionMissing { host: self.host.to_string() })
        })?;
        let mut creds = forgejo_core::config::Credentials::new(&SYS_ENV)
            .with_preference(self.config.credential_store(Some(self.host.as_str())));
        let doc = cred.to_json()?;
        // `store_in` persists on its own; a second `save_if_dirty` here would be a needless
        // write, not a wrong one, but the convention (see `Credentials::secret` above) is that
        // the method that changes `hosts.toml`'s bookkeeping is the one that flushes it.
        creds.store_in(&mut self.hosts, &self.host, &login, Slot::Web, &doc, Vec::new(), None)?;
        for kind in creds.take_warnings() {
            exit::warn(&kind, exit::color());
        }
        Ok(())
    }
}

/// `fjo/0.1.0 (forgejo-api 16.0.4)`, so an instance's logs can attribute the traffic.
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

/// The host the [`Client`] is built for, together with the repository resolution that produced
/// it.
///
/// Returned as a pair deliberately. They are one decision, and handing a caller the host without
/// the context it came from is exactly how the two drifted apart: the client ended up on
/// `hosts.toml`'s `active` while the repository came from the checkout's remote.
fn client_host(
    globals: &GlobalOpts,
    hosts: &Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<(HostKey, Option<RepoContext>)> {
    // An explicit `--host`/`$FJO_HOST`/`$FORGEJO_HOST` outranks anything resolution could find,
    // so there is nothing to learn from `git` — and no reason to spend three subprocesses on a
    // CI invocation that already named its host.
    if host_named_explicitly(globals, env) {
        return Ok((hosts.resolve_host(globals.host.as_deref(), env)?, None));
    }
    match resolve_repo(&resolve_options(globals), hosts, git, env) {
        Ok(ctx) => Ok((ctx.host.clone(), Some(ctx))),
        // No repository here: not a work tree, a remote on a host `hosts.toml` does not know, or
        // two equally plausible remotes. None of those is fatal — `fjo api user` and `fjo repo
        // list` need no repository at all — so `active` still answers the host question.
        //
        // The error is dropped rather than reported because a command that *does* need the
        // repository asks [`Runtime::repo`], which re-runs resolution and renders the full
        // "here is what I tried" list. Raising it here would replace that report with a
        // host complaint on commands that never asked.
        Err(_) => Ok((hosts.resolve_host(globals.host.as_deref(), env)?, None)),
    }
}

/// Whether the user named a host outright, in either of the three places that count.
fn host_named_explicitly(globals: &GlobalOpts, env: &dyn Env) -> bool {
    globals.host.is_some() || env.get("FJO_HOST").is_some() || env.get("FORGEJO_HOST").is_some()
}

/// The resolution inputs, in one place, so [`client_host`] and [`Runtime::repo`] cannot ask
/// subtly different questions and get different answers.
fn resolve_options(globals: &GlobalOpts) -> ResolveOptions<'_> {
    ResolveOptions {
        repo: globals.repo.as_ref(),
        host: globals.host.as_deref(),
        login: globals.login.as_deref(),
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
    let why = match n.reason {
        forgejo_core::http::retry::RetryReason::RateLimited => "rate limited".to_owned(),
        forgejo_core::http::retry::RetryReason::ServerError(s) => format!("HTTP {s}"),
        forgejo_core::http::retry::RetryReason::Transport => "connection failed".to_owned(),
    };
    format!(
        "{} is {why}; waiting {:.1}s before attempt {} of {}",
        n.host,
        n.after.as_secs_f64(),
        n.attempt + 1,
        n.of
    )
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

/// Terminal detection, then the `--color` flag or the stored preference on top.
fn term_for(globals: &GlobalOpts, config: &Config, host: &HostKey) -> Term {
    let mut term = Term::detect();
    let pref = globals.color.unwrap_or_else(|| config.color(Some(host.as_str())));
    match pref {
        ColorPref::Always => term.color = true,
        ColorPref::Never => term.color = false,
        // `Term::detect` already applied `NO_COLOR`, `CLICOLOR_FORCE`, and TTY-ness.
        ColorPref::Auto => {}
    }
    term
}

/// Run one async command body.
///
/// A **current-thread** runtime, deliberately: a CLI issues a handful of requests and never
/// needs work-stealing, and the multi-thread flavour spends milliseconds spawning worker
/// threads that then sit idle — measurable against a 25 ms startup budget.
pub fn block_on<F: std::future::Future<Output = Result<()>>>(f: F) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| {
        Error::new(ErrorKind::Usage(format!("could not start the async runtime: {e}")))
    })?;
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

/// `--insecure-skip-tls-verify` as a policy, warning on stderr the first time it turns
/// verification off.
///
/// The flag is the only way to turn verification off; nothing in the configuration or the
/// environment does it implicitly. Every client fjo builds for a Forgejo instance takes its policy
/// from here — the API and web clients and the git subprocesses, through [`Runtime::new`] and
/// [`Runtime::git_in`], or directly for the commands that run before a runtime can exist (`auth
/// login`, `auth status`, `nodeinfo` against an unconfigured host) — so the flag is never
/// accepted and then silently ignored by one of them. The warning is printed once per process
/// however many of them ask.
///
/// The one exception is `fjo upgrade`, which talks to GitHub rather than to an instance and
/// always verifies; it says so when given the flag.
pub fn tls_policy(globals: &GlobalOpts) -> TlsPolicy {
    static WARNED: std::sync::Once = std::sync::Once::new();
    if globals.insecure_skip_tls_verify {
        WARNED.call_once(|| exit::warn(&ErrorKind::TlsVerificationDisabled, exit::color()));
        TlsPolicy::AcceptInvalidCerts
    } else {
        TlsPolicy::Verify
    }
}

/// An API client builder with fjo's user agent and `tls`. The one place a [`Client`] starts.
pub fn client_builder(
    url: &str,
    creds: impl Into<HttpCredentials>,
    tls: TlsPolicy,
) -> forgejo_core::http::ClientBuilder {
    Client::builder(url, creds)
        .user_agent(user_agent())
        .danger_accept_invalid_certs(tls == TlsPolicy::AcceptInvalidCerts)
}

/// A web-route client with fjo's user agent and `tls`. The one place a [`WebClient`] starts.
pub fn web_client(url: &str, tls: TlsPolicy) -> Result<WebClient> {
    WebClient::with_tls(url, &user_agent(), tls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_verification_is_off_only_when_the_flag_is_given() {
        assert_eq!(tls_policy(&GlobalOpts::default()), TlsPolicy::Verify);
        let g = GlobalOpts { insecure_skip_tls_verify: true, ..GlobalOpts::default() };
        assert_eq!(tls_policy(&g), TlsPolicy::AcceptInvalidCerts);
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
