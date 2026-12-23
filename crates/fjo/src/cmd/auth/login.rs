//! `fjo auth login` — the command every authentication error tells the user to run.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_core::config::{EnvSecrets, Grant, HeaderSpec, HostEntry, HostKey, InstanceKey};
use forgejo_core::error::render::Command;
use forgejo_core::error::{ErrorKind, Proof, Result, TokenSource, WarningFix};
use forgejo_core::http::{Connection, Credentials as HttpCredentials, redact};
use forgejo_core::types::Scope;
use secrecy::{ExposeSecret, SecretString};

use super::common::{self, Setup};
use super::mint::{self, TokenName};
use super::ssh_login::{self, AgentChoice};
use super::{web_login, web_password};
use crate::args::Refusal;
use crate::cmd::config::{say_ca_file_for_git, say_cleared, say_stored_header};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::Term;

/// Scopes worth suggesting interactively.
///
/// Not a validated list and not a default — Forgejo cannot be asked to mint a token over the API
/// without a password, so all `fjo` can do is tell the user what to tick in the web UI. The
/// point of printing them is that Forgejo's vocabulary is **not** GitHub's: someone following a
/// GitHub guide goes looking for `repo` and `read:org`, finds neither, and concludes the
/// instance is broken.
const SUGGESTED_SCOPES: &[&str] =
    &["read:user", "write:repository", "write:issue", "read:organization", "read:notification"];

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Read the token from stdin
    #[arg(long)]
    pub with_token: bool,

    /// The token itself. Prefer --with-token: an argument is visible in `ps` and shell history
    #[arg(long, value_name = "TOKEN", conflicts_with = "with_token")]
    pub token: Option<String>,

    /// Store the token in hosts.toml (mode 0600) instead of the OS keyring
    #[arg(long)]
    pub insecure_storage: bool,

    /// Scopes the token was created with, recorded so a 403 can say what it has
    ///
    /// With --create-token, the scopes the token gets.
    #[arg(long, visible_alias = "scope", value_name = "SCOPES", value_delimiter = ',')]
    pub scopes: Vec<Scope>,

    // Long-only on purpose, and not a doc comment because this is a note to the next person
    // editing this file rather than to a user reading --help. Every other `-w` in fjo means
    // "show me this in a browser *instead of* acting"; here the browser is how the acting
    // happens, so `fjo auth login -w` would read as "open the login page" and do something else.
    /// Log in through your browser instead of pasting a token
    #[arg(long, conflicts_with_all = ["with_token", "token"])]
    pub web: bool,

    /// Sign in with a password, for the web-only routes (`fjo web`, `fjo project`)
    ///
    /// Yields a session rather than a token. Forgejo's web routes accept no token at all, so
    /// this is the only way to reach the features it never gave an API.
    #[arg(long, conflicts_with_all = ["with_token", "token", "web"])]
    pub with_password: bool,

    /// With --with-password, make an API token and store it instead of a web session
    #[arg(long, requires = "with_password")]
    pub create_token: bool,

    /// The name --create-token gives the token (default: fjo, this machine's name and the time)
    #[arg(long, value_name = "NAME", requires = "create_token")]
    pub token_name: Option<TokenName>,

    /// Sign API requests with this ed25519 private key instead of sending a token
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["with_token", "token", "web", "with_password", "ssh_agent_key"]
    )]
    pub ssh_key: Option<PathBuf>,

    /// Sign API requests with an ed25519 or RSA key held by ssh-agent. FINGERPRINT (SHA256:…,
    /// as `ssh-add -l` prints it) picks one when the agent holds several
    #[arg(
        long,
        value_name = "FINGERPRINT",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["with_token", "token", "web", "with_password"]
    )]
    pub ssh_agent_key: Option<AgentChoice>,

    /// Print the authorization URL instead of opening a browser, and paste the reply back
    #[arg(long, requires = "web")]
    pub no_browser: bool,

    /// OAuth client id, if this instance registers its own application
    #[arg(long, value_name = "ID", requires = "web")]
    pub client_id: Option<String>,

    /// Seconds to wait for the browser to come back
    #[arg(long, value_name = "SECONDS", requires = "web", default_value_t = 120)]
    pub timeout: u64,

    /// PEM CA certificate(s) to trust for this instance beside the system's, kept for later
    /// commands (git trusts it alone, so for git it must hold every CA needed)
    #[arg(long, value_name = "FILE")]
    pub ca_file: Option<PathBuf>,

    /// PEM client certificate for an instance that requires one, kept for later commands
    #[arg(long, value_name = "FILE")]
    pub client_cert: Option<PathBuf>,

    /// Unencrypted PEM key for --client-cert (default: the key inside --client-cert)
    #[arg(long, value_name = "FILE", requires = "client_cert")]
    pub client_key: Option<PathBuf>,

    /// "Name: value" to send with every request to this instance; a value of $NAME is read from
    /// the environment each time (repeatable)
    #[arg(long = "header", value_name = "NAME: VALUE", value_parser = header_spec)]
    pub headers: Vec<HeaderSpec>,
}

/// `--header`'s value parser: [`HeaderSpec`]'s refusal, reported as fjo's usage error.
fn header_spec(s: &str) -> std::result::Result<HeaderSpec, Refusal> {
    s.parse().map_err(|e: forgejo_core::Error| Refusal::new(e.to_string()))
}

const LONG_HELP: &str = "\
Verify and store a token for a Forgejo server.

The token is checked with GET /user and saved under the account it belongs to.
If the keyring is unavailable, fjo reports the fallback to hosts.toml with
0600 permissions.

With --web, fjo opens your browser, you click Authorize, and the session is
stored without a token ever crossing the clipboard. OAuth sessions are renewed
automatically and lapse after about 30 days; a token created in the web UI does
not expire, which is what CI should use.

  fjo auth login --host codeberg.org
  fjo auth login --host codeberg.org --web
  fjo auth login --host git.example.org --web --no-browser
  fjo auth login --host git.example.org --with-token < token.txt
  echo $TOKEN | fjo auth login --host git.example.org --with-token

With --with-password --create-token, fjo signs in with your password (and --otp
code), makes an API token and stores it like a pasted one. --scopes chooses what
it may do; without it, write on every area but admin.

  printf '%s' \"$PASS\" | fjo auth login --host git.example.org --login bot \\
      --with-password --create-token --scopes write:repository

With --ssh-key or --ssh-agent-key there is no token: fjo signs every API request
with an SSH key that is on your account (ed25519; RSA through ssh-agent only).
Such a login has the account's full rights. It works on the API alone: git over
HTTPS, the package registries and private release attachments need a token.
Use a key that is only on this instance: a server you log in to this way can use
a signature on any other instance that has the key, as you, or as anyone where
you are a site administrator.

  fjo auth login --host git.example.org --ssh-key ~/.ssh/id_ed25519
  fjo auth login --host git.example.org --ssh-agent-key

An instance behind a private CA, one that asks for a client certificate, or one
behind an access proxy that wants headers: the settings are kept for the host
and used by every later command (change them with `fjo config set --host`).

  fjo auth login --host git.internal --ca-file ca.pem --with-token < token.txt
  fjo auth login --host git.internal --client-cert me.pem --client-key me.key
  fjo auth login --host git.example.org --header 'CF-Access-Client-Id: $CF_ID' \\
      --header 'CF-Access-Client-Secret: $CF_SECRET'";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Everything decidable locally is decided before the network is touched, so a missing token
    // or an unusable host is a usage error rather than a confusing 401.
    let mut setup = Setup::load()?;
    // Before a token is made that could not be kept.
    setup.hosts.may_save()?;
    let term = Term::detect();
    // `FJO_PROMPT_DISABLED` alone does not refuse it: that switches off fjo's questions, and here
    // the browser asks, within `--timeout`. `--no-input` promises that nobody is needed.
    if args.web && crate::session::no_input() {
        return Err(support::usage(format!(
            "--web needs you to authorize fjo in a browser, and --no-input was given; create a \
             token in the web UI and pipe it in with `{}` instead",
            support::Reach::of(globals).for_another("auth login --with-token")
        )));
    }
    let interactive = support::interact::may_prompt_for(&setup.config, globals.host.as_deref());

    let host_input = host_input(globals, interactive)?;

    // Registering the host now gives us its canonical URL for the token-creation hint, and the
    // name it is saved under: a host already saved under another spelling keeps its name. Nothing
    // reaches disk until the token verifies: `Hosts` is only ever saved on the success path.
    let saved: Vec<_> =
        setup.hosts.hosts().iter().map(|h| (h.name.clone(), h.url.clone())).collect();
    let (key, url, settings_url) = {
        let entry = setup.hosts.add_host(&host_input)?;
        if let Some((_, old)) = saved.iter().find(|(name, _)| *name == entry.name) {
            crate::runtime::spell_host(entry);
            say_git_helper_left(old, entry);
        }
        (entry.name.clone(), entry.url.clone(), entry.token_settings_url())
    };
    common::same_host(globals, &setup.hosts, &key)?;
    crate::runtime::settle_on(&setup.hosts, &key);
    // The connection flags apply to the verifying request too, so they are on the entry before
    // any client is built; like everything else here, they reach disk only on success.
    let cleared = apply_settings(&mut setup, &key, args)?;
    let connection = crate::runtime::connection(globals, &setup.config, setup.hosts.get(&key))?;
    let target = Target { key: key.clone(), url, settings_url, interactive, connection };
    login_with(globals, args, setup, term, target)
        .map_err(forgejo_core::Error::while_logging_in)?;

    // Said once the settings are saved, as `config set` says it.
    if args.ca_file.is_some() {
        say_ca_file_for_git(&key);
    }
    say_cleared(&key, InstanceKey::ClientCert, &cleared);
    args.headers.iter().for_each(say_stored_header);
    if globals.insecure_skip_tls_verify && args.ca_file.is_none() {
        // Never stored by the flag: a one-off relaxation must not become a permanent one.
        support::warn(&format!(
            "note: certificate checks were skipped for this login only; later commands check the \
             certificate. Trust the instance's CA for them with `{}`",
            Command::new("config set ca_file /path/to/ca.pem").with_host(key.as_str())
        ));
    }
    Ok(())
}

/// The host a login is for, as [`run`] settled it.
pub(super) struct Target {
    pub(super) key: HostKey,
    pub(super) url: String,
    /// Where a token is created, for the paste prompt's hint.
    pub(super) settings_url: String,
    pub(super) interactive: bool,
    pub(super) connection: Connection,
}

impl Target {
    /// The secret `ask` gives, with the address it is going to settled: before it is asked for
    /// where somebody can still stop, and otherwise only once there is one to send. `exposed` is
    /// what others can read on the way if that address is plain http.
    pub(super) fn before_sending<T>(
        &mut self,
        setup: &mut Setup,
        exposed: &str,
        ask: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        if self.interactive {
            self.settle_address(setup, exposed)?;
            return ask(self);
        }
        let secret = ask(self)?;
        self.settle_address(setup, exposed)?;
        Ok(secret)
    }

    /// An instance that redirects `http://` to `https://` is logged in to there, and saved so:
    /// every request would go out unencrypted first, with the credential, to be sent on.
    fn settle_address(&mut self, setup: &mut Setup, exposed: &str) -> Result<()> {
        if !setup.hosts.get(&self.key).is_some_and(HostEntry::is_http) {
            return Ok(());
        }
        let nobody = HttpCredentials::default();
        let client =
            crate::runtime::client_builder(&setup.hosts, &self.url, nobody, &self.connection)
                .build()?;
        let ask = async move { Ok::<_, forgejo_core::Error>(client.https_address().await) };
        if let Some(https) = crate::runtime::block_on_value(ask)? {
            let entry = setup.hosts.add_host(&https)?;
            if entry.name != self.key {
                // Saved here, the login would go on being used over http.
                let there = &entry.name;
                return Err(support::usage(format!(
                    "{} redirects to {https}, which is saved as {there} already; log in there with \
                     `{}`",
                    redact::url(&self.url),
                    Command::new("auth login").with_host(there.as_str())
                )));
            }
            crate::runtime::spell_host(entry);
            support::warn(&format!(
                "note: {} redirects to {https}; fjo logs in there and keeps that address",
                redact::url(&self.url)
            ));
            say_git_helper_left(&self.url, entry);
            self.url.clone_from(&entry.url);
            self.settings_url = entry.token_settings_url();
        } else if setup.hosts.get(&self.key).is_some_and(HostEntry::is_clear_text) {
            support::warn(&format!(
                "warning: {} is plain http, so anyone on the network path can read {exposed}; use \
                 https",
                redact::url(&self.url)
            ));
        }
        Ok(())
    }
}

/// Say how to set git up again for `host`, which was reached at `old` until now, if git asks fjo
/// for credentials there and not at its new address.
fn say_git_helper_left(old: &str, host: &HostEntry) {
    let git = crate::runtime::work_dir_git();
    let helped = |url: &str| super::setup_git::is_set_for(git.as_ref(), url);
    if old != host.url && helped(old) && !helped(&host.url) {
        support::warn(&format!(
            "note: git asks fjo for credentials at the old address only; once logged in, run `{}`",
            Command::new("auth setup-git").with_host(host.name.as_str())
        ));
    }
}

/// The login proper, by method, once the host and its connection are settled.
fn login_with(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    term: Term,
    mut target: Target,
) -> Result<()> {
    if args.create_token {
        return mint::run(globals, args, setup, target);
    }

    if args.with_password {
        if !args.scopes.is_empty() {
            support::note(
                &term,
                "note: --scopes is ignored for --with-password; a web session is not scoped",
            );
        }
        return web_password::run(globals, setup, target);
    }

    if args.web {
        if !args.scopes.is_empty() {
            // Recording them would make a later `InsufficientScope` print `token has: ...` for a
            // restriction Forgejo never applied, which is worse than saying nothing.
            support::note(
                &term,
                "note: --scopes is ignored for --web; Forgejo does not enforce scopes on an \
                 OAuth token",
            );
        }
        target.before_sending(&mut setup, "the tokens of the session", |_| Ok(()))?;
        let Target { key, url, interactive, connection, .. } = target;
        return web_login::run(
            setup,
            web_login::Ctx {
                globals,
                key,
                url,
                term,
                interactive,
                client_id: args.client_id.clone(),
                no_browser: args.no_browser,
                timeout: std::time::Duration::from_secs(args.timeout),
                insecure_storage: args.insecure_storage,
                connection,
            },
        );
    }

    if let Some(key) = ssh_login::KeyChoice::from_args(args) {
        if !args.scopes.is_empty() {
            support::note(
                &term,
                "note: --scopes is ignored for an SSH key; what it signs has the account's full \
                 rights",
            );
        }
        return ssh_login::run(globals, args, setup, target, key);
    }

    let token =
        target.before_sending(&mut setup, "the token, now and with every command", |t| {
            read_token(args, &t.settings_url, t.interactive, &term)
        })?;
    let scopes = args.scopes.clone();
    store_token(globals, args, setup, &target, &token.into(), scopes, globals.login.as_deref())
}

/// `--ca-file`, `--client-cert`, `--client-key` and `--header` onto `key`'s entry, validated the
/// way `fjo config set` validates them. A login without them keeps what the host has; a new
/// `--client-cert` drops a stored `client_key`, which belonged to the old certificate; with
/// `--client-key` the two are checked and set as a pair. Returns the settings dropped, to be
/// said.
fn apply_settings(setup: &mut Setup, key: &HostKey, args: &Args) -> Result<Vec<InstanceKey>> {
    let cwd = std::env::current_dir()?;
    let text = |flag: &str, p: &Path| {
        p.to_str().map(str::to_owned).ok_or_else(|| {
            support::usage(format!("{flag} {}: the path is not valid UTF-8", p.display()))
        })
    };
    let mut cleared = Vec::new();
    if let Some(ca) = &args.ca_file {
        setup.hosts.instance_set(key, InstanceKey::CaFile, &text("--ca-file", ca)?, &cwd)?;
    }
    if let Some(cert) = &args.client_cert {
        let cert = text("--client-cert", cert)?;
        match &args.client_key {
            // Checked and set as a pair, whatever key was stored: a certificate renewed in
            // place with its new key is one step.
            Some(k) => {
                let k = text("--client-key", k)?;
                setup.hosts.instance_set_identity(key, &cert, &k, &cwd)?;
            }
            // A new certificate clears a stored key, which belonged to the old one; the
            // certificate alone may lack the key, and the pair is checked when the key is set.
            None => {
                cleared = setup.hosts.instance_set(key, InstanceKey::ClientCert, &cert, &cwd)?;
            }
        }
    }
    if let Some(entry) = setup.hosts.get_mut(key) {
        for header in &args.headers {
            entry.settings.headers.set(header.clone());
        }
    }
    Ok(cleared)
}

/// `--host`, or the question when one may be asked.
fn host_input(globals: &GlobalOpts, interactive: bool) -> Result<String> {
    match globals.host.clone() {
        Some(h) => Ok(h),
        None if interactive => ask_host(),
        None => Err(support::usage(
            "no host to log in to: pass --host <HOST> (a bare hostname, host:port, or a full \
             URL for a subpath install)",
        )),
    }
}

/// Verify `token` against the server, then file it, with its `scopes`, under the account it
/// authenticates as; `asked` is the account it was meant to be for, if one was named.
pub(super) fn store_token(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    target: &Target,
    token: &SecretString,
    scopes: Vec<Scope>,
    asked: Option<&str>,
) -> Result<()> {
    let key = &target.key;
    crate::runtime::block_on(async move {
        let entry = HostEntry::from_input(&target.url)?;
        let client = common::client_for(
            &setup.hosts,
            &entry,
            token.expose_secret(),
            TokenSource::Flag,
            &target.connection,
        )?;
        // The one call that makes this command trustworthy.
        let me = common::whoami(&client).await?;

        say_whose(asked, &me.login, key, Proof::Token);

        let mut creds =
            setup.credentials(key, EnvSecrets::default()).insecure_storage(args.insecure_storage);
        setup.hosts.logged_in(key, &me.login);
        let source = creds.store(&mut setup.hosts, key, &me.login, token, Grant::pat(scopes))?;

        setup.hosts.set_active(key)?;
        setup.hosts.select_login(key, &me.login)?;
        setup.hosts.save_if_dirty()?;

        // Printed after the store attempt, so a keyring that could not be reached is reported
        // together with the fallback that was used instead of it.
        common::warn_of(&mut creds, key);

        let mut out = Emit::plain(globals);
        out.line(&format!("Logged in to {key} as {}", me.login))?;
        out.line(&format!("Token stored in {}", common::stored_in(&source)))
    })
}

/// The interactive host question.
///
/// `codeberg.org` is offered as the default because it is the largest public Forgejo and the
/// answer for anyone trying `fjo` out; a self-hosted user types over it.
fn ask_host() -> Result<String> {
    support::interact::ask_with_help(
        support::interact::Needed::Flag("--host"),
        "Forgejo instance:",
        Some("codeberg.org"),
        Some("a hostname, host:port, or a URL for a subpath install"),
    )
}

/// `--token`, then `--with-token` from stdin, then a masked prompt, then a usage error.
fn read_token(args: &Args, settings_url: &str, interactive: bool, term: &Term) -> Result<String> {
    if let Some(t) = &args.token {
        let t = t.trim();
        if t.is_empty() {
            return Err(support::usage("--token was empty"));
        }
        support::note(
            term,
            "note: --token puts the secret in your shell history and in `ps` output; \
             --with-token reads it from stdin instead",
        );
        return Ok(t.to_owned());
    }

    if args.with_token {
        return read_stdin_token();
    }

    if !interactive {
        return Err(support::usage(format!(
            "no token available: pipe one in with `--with-token` (or pass `--token`), because \
             fjo cannot prompt for one ({})",
            support::interact::why_not_asked(None)
        )));
    }

    // The hint is the whole reason this path is not just a bare prompt: Forgejo's scope names are
    // not GitHub's, and a user hunting for `repo` will not find it.
    let mut err = crate::output::stderr();
    let _ = writeln!(err, "Create a token at {settings_url}");
    let _ = writeln!(
        err,
        "Select the required scopes (read:<area> or write:<area>). They cannot be changed later. Common scopes: {}",
        SUGGESTED_SCOPES.join(", ")
    );
    drop(err);

    let t = support::interact::secret_with_help(
        support::interact::Needed::Flag("--token"),
        "Paste your token:",
        Some("input is masked"),
    )?;
    let t = t.trim().to_owned();
    if t.is_empty() {
        return Err(support::usage("no token was entered"));
    }
    Ok(t)
}

/// The whole of stdin, reduced to the first non-empty line.
///
/// `gh auth login --with-token` accepts a file with a trailing newline, and so must this: the
/// natural way to produce one is `fjo ... --with-token < token.txt`, and a token carrying a
/// `\n` fails authentication with a 401 that says nothing about whitespace.
fn read_stdin_token() -> Result<String> {
    let buf = support::read_stdin("--with-token", &mut std::io::stdin())?;
    match buf.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(t) => Ok(t.to_owned()),
        None => Err(support::usage("--with-token: stdin was empty")),
    }
}

/// Say it when a verified credential is not for the account `--login` named, or is saved under
/// another spelling of it. Not fatal: the credential is good and we know whose it is. Silence
/// would be worse: the user would later wonder why `--login` names an account that is not there.
pub(super) fn say_whose(asked: Option<&str>, actual: &str, host: &HostKey, with: Proof) {
    let Some(asked) = asked.filter(|asked| *asked != actual) else { return };
    if forgejo_core::types::same_name_ci(asked, actual) {
        support::warn(&format!("note: this login is saved as {actual}, as the server spells it"));
    } else {
        common::warn(&forgejo_core::Error::new(login_ignored(asked, actual, host, with)));
    }
}

/// The warning for `--login asked` given a credential that authenticates as `actual`: it is filed
/// under `actual`, and a login filed under `asked` needs a credential of `asked`'s.
pub(crate) fn login_ignored(asked: &str, actual: &str, host: &HostKey, with: Proof) -> ErrorKind {
    let what = with.noun();
    ErrorKind::Warning {
        problem: format!(
            "--login {asked} was ignored: this {what} belongs to {actual}, and a login is always \
             filed under the account it actually authenticates as"
        ),
        fix: WarningFix::LogInAs { asked: asked.to_owned(), host: host.to_string(), with },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a trailing newline surviving into the `Authorization` header, so
    /// `fjo auth login --with-token < token.txt` fails with a 401 that blames the token rather
    /// than the whitespace.
    #[test]
    fn a_token_from_stdin_loses_its_trailing_newline() {
        // `read_stdin_token` reads the real stdin, so the trimming rule is exercised through the
        // same expression it uses.
        let pick =
            |raw: &str| raw.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned);
        assert_eq!(pick("tok\n").as_deref(), Some("tok"));
        assert_eq!(pick("\n  tok  \nignored\n").as_deref(), Some("tok"));
        assert_eq!(pick("   \n"), None);
    }

    /// Bug this prevents: a non-interactive login hanging on a prompt nobody can answer, or
    /// failing with a message that does not name the flag to use instead.
    #[test]
    fn a_non_interactive_login_with_no_token_names_with_token() {
        let args = Args {
            with_token: false,
            token: None,
            insecure_storage: false,
            scopes: Vec::new(),
            web: false,
            with_password: false,
            create_token: false,
            token_name: None,
            ssh_key: None,
            ssh_agent_key: None,
            no_browser: false,
            client_id: None,
            timeout: 120,
            ca_file: None,
            client_cert: None,
            client_key: None,
            headers: Vec::new(),
        };
        let e = read_token(&args, "https://h/user/settings/applications", false, &Term::piped())
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--with-token"), "{e}");
    }

    /// Forgejo's scopes are not GitHub's, and the suggested set must be spelled in Forgejo's
    /// vocabulary or the hint sends people looking for scopes that do not exist.
    #[test]
    fn suggested_scopes_are_forgejo_scopes() {
        for s in SUGGESTED_SCOPES {
            let scope = Scope::from(*s);
            assert!(scope.parts().is_some(), "{s} is not read:<area> / write:<area>");
        }
        assert!(!SUGGESTED_SCOPES.contains(&"repo"), "that is GitHub's name");
        assert!(!SUGGESTED_SCOPES.contains(&"read:org"), "Forgejo spells it read:organization");
    }
}
