//! `fjo auth git-credential` — git's credential-helper protocol.
//!
//! `git` runs this; a human never does. The protocol is documented in `gitcredentials(7)`: a
//! verb as `argv[1]`, then `key=value` lines on stdin terminated by a blank line or EOF, and for
//! `get` a `key=value` reply on stdout.
//!
//! # Every failure is silent success
//!
//! Nothing here returns an error. That is not laziness — it is the protocol:
//!
//! * On `get`, a helper that cannot answer is expected to say **nothing** and exit 0, so git moves
//!   on to the next helper or prompts. Exiting non-zero makes `git push` fail outright, so a host
//!   `fjo` happens not to know about would break pushes that used to work.
//! * git can name the account it wants (`https://bot@host/…`). It gets that one's token or nothing,
//!   never the active login's: see `login_for`.
//! * `store` is ignored, because git would otherwise hand us a password a *user* typed and we
//!   would silently overwrite the token `auth login` verified.
//! * `erase` is ignored, and this one matters most: git erases credentials after a 401. Honouring
//!   it would mean one expired-token push silently logged the user out of `fjo` itself, and the
//!   next `fjo pr list` would report "you are not logged in" with no connection to the push.
//!
//! Silent on stdout, that is. A failure worth knowing about — an OAuth session that could not be
//! renewed — is still said on stderr, which git shows the user and does not parse.

use std::io::{BufRead, Write};

use clap::Args as ClapArgs;
use forgejo_core::ErrorKind;
use forgejo_core::Result;
use forgejo_core::config::hosts::split_segments;
use forgejo_core::config::{EnvSecrets, HostEntry, HostKey, HostPart, Hosts};
use forgejo_core::error::TlsProblem;
use forgejo_core::error::render::Command;

use super::common::{self, Setup};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// `get`, `store` or `erase`, as git passes it
    #[arg(value_name = "OPERATION")]
    pub operation: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Not `--output`: git reads this process's stdout.
    run_with(globals, args, &mut std::io::stdin().lock(), &mut crate::output::stdout())
}

/// The testable core. Streams are parameters so a test never touches the process's real stdin —
/// which under `cargo test` may be a terminal, and a helper that blocks on it would hang the
/// suite.
fn run_with(
    globals: &GlobalOpts,
    args: &Args,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    // Read the request even for `store` and `erase`: git writes the whole block and a helper that
    // exits without draining it makes git see EPIPE and complain.
    let request = read_request(input)?;
    if args.operation != "get" {
        return Ok(());
    }
    let Some((login, credential)) = lookup(globals, &request) else { return Ok(()) };
    let Some(secret) = credential.secret() else { return Ok(()) };

    // Echoing protocol and host back is not required, but it lets git check that the helper
    // answered the question it was asked rather than a cached different one.
    if let Some(p) = request.get("protocol") {
        writeln!(out, "protocol={p}")?;
    }
    if let Some(h) = request.get("host") {
        writeln!(out, "host={h}")?;
    }
    writeln!(out, "username={login}")?;
    writeln!(out, "password={secret}")?;
    out.flush()?;
    Ok(())
}

/// The `key=value` lines git wrote, up to the blank line or EOF.
///
/// A `Vec` rather than a map because git may legally repeat a key (`wwwauth[]` in newer versions),
/// and dropping duplicates would be a silent change of meaning. `get` looks keys up by first
/// occurrence, which is what the protocol specifies.
type Request = Vec<(String, String)>;

trait Lookup {
    fn get(&self, key: &str) -> Option<&str>;
}

impl Lookup for Request {
    fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

fn read_request(input: &mut dyn BufRead) -> Result<Request> {
    let mut out = Request::new();
    for line in input.lines() {
        let line = line?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    Ok(out)
}

/// The instance git is asking about, in the form `hosts.toml` keeps one, with git's scheme: that
/// is what says which port `host` means when it names none.
///
/// `None` when the request does not say how the answer would travel, which git always does, and
/// when `host` is more than a host and a port: whatever a reader of URLs would take for something
/// else in it is a way to have a token answered for one instance and sent to another.
fn asked_for(request: &Request) -> Option<(&str, HostKey)> {
    let protocol = request.get("protocol")?;
    let host = request.get("host").filter(|h| !h.contains(['/', '?', '#', '@', '\\']))?;
    Some((protocol, HostKey::parse(&format!("{protocol}://{host}")).ok()?))
}

/// Whether git will send what it is given where fjo itself would send it: `url`'s scheme, host and
/// port. A token stored for `https://host` is not for a `http://host` remote, which would put it
/// on the wire in the clear, nor for whatever answers on another port.
fn same_origin(url: &str, protocol: &str, asked: &HostKey) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(protocol))
        && HostKey::parse(url).is_ok_and(|key| key.authority() == asked.authority())
}

/// The host fjo knows that the repository git is asking about is on, by the longest path prefix.
///
/// Several Forgejo instances can sit behind one authority, so the authority alone is an answer
/// only while fjo knows one there; `setup-git` has git send the path (`credential.useHttpPath`)
/// when it knows more. With the path, what follows the instance has to be a repository, or this
/// is about an instance fjo does not know. Anything looser hands one instance's token to another.
fn instance<'a>(hosts: &'a Hosts, asked: &HostKey, path: &str) -> Option<&'a HostEntry> {
    let sharing: Vec<String> = hosts
        .hosts()
        .iter()
        .filter(|h| h.name.same_host(asked.authority(), HostPart::Authority))
        .map(|h| format!("`{}`", Command::new("auth setup-git").with_host(&h.name.to_string())))
        .collect();
    if split_segments(path).is_empty() && sharing.len() > 1 {
        let host = asked.authority();
        crate::cmd::support::warn(&format!(
            "warning: more than one instance fjo knows is on {host}, and git did not say which it \
             is asking about; for each one you use, run {}",
            sharing.join(" or ")
        ));
        return None;
    }
    // One saved under two names is answered with nothing, and the reason goes to stderr, where the
    // user sees why git is asking for a password.
    let (entry, rest) = match hosts.match_prefix(asked.authority(), path) {
        Ok(found) => found?,
        Err(e) => {
            common::warn(&e);
            return None;
        }
    };
    let is_repo = match split_segments(&rest).as_slice() {
        // The instance itself.
        [] => true,
        // `info` is git-lfs, which asks about `owner/name.git/info/lfs`.
        [_, name] | [_, name, "info", ..] => !name.contains('\\'),
        _ => false,
    };
    is_repo.then_some(entry)
}

/// The credential for the host git is asking about, or `None`, renewing an OAuth session first.
///
/// # Why the refresh belongs here and not only in `Runtime`
///
/// `git` invokes this helper whenever it needs a password, which is typically hours after
/// `auth login` and never through `Runtime`. An OAuth access token lives an hour, so without
/// this every `git push` after the first would hand git a token the server has already stopped
/// accepting.
///
/// # Why a failed refresh is a warning, not an error
///
/// The module contract above: on `get`, a helper that cannot answer says nothing on stdout and
/// exits 0. Returning an error here would make one lapsed session break `git push` outright
/// instead of letting git fall through to the next helper or prompt. So the old token is
/// answered — it may have minutes left — and the failure goes to stderr, where the user sees why
/// a push is about to be refused.
fn lookup(globals: &GlobalOpts, request: &Request) -> Option<(String, common::Credential)> {
    let (protocol, asked) = asked_for(request)?;
    let path = request.get("path").unwrap_or("");
    let mut setup = Setup::load().ok()?;
    // First, because it is what makes a host only the environment names a known one. git asks
    // about whatever a remote or a submodule points at, so the environment's token is given only
    // for the host the environment itself names, and not for the active host in `hosts.toml`.
    let token = crate::runtime::environment_host(&mut setup.hosts, common::env());
    let env_secrets_for = EnvSecrets { token, web_session: None };

    let entry = instance(&setup.hosts, &asked, path)?;
    let (key, url) = (entry.name.clone(), entry.url.clone());
    if !same_origin(&url, protocol, &asked) {
        return None;
    }

    let login = login_for(&setup, globals, &key, request.get("username")).ok()?;
    let mut creds = setup.credentials(&key, env_secrets_for);
    let token =
        crate::runtime::read_token(&mut creds, &mut setup.hosts, &key, login.as_deref()).ok()??;
    // Forgejo identifies a token by itself and ignores the name beside it, but git insists on
    // one: whatever it already has, or a placeholder.
    let login = login
        .or_else(|| request.get("username").map(str::to_owned))
        .unwrap_or_else(|| "fjo".to_owned());
    let from_env = token.is_from_env();
    let credential = common::Credential::new(token);
    if let common::Credential::Signed(_) = credential {
        // git goes on to its next helper, or asks; this says why it has to.
        crate::cmd::support::warn(&signed_line(&key));
        return None;
    }

    // Renew before answering, if it is an OAuth session that is about to lapse. A failure is a
    // one-line warning on stderr, not an error (see above): the old access token may still have
    // minutes left, and if it does not, git's own 401 handling beats a failed push.
    let credential = match credential.session() {
        Some(s)
            // Renewing writes the new session to a store; see `Token::is_from_env`.
            if !from_env
                && s.can_refresh()
                && s.is_expiring(crate::oauth_refresh::SKEW, jiff::Timestamp::now()) =>
        {
            // The host's own settings (its CA, client certificate, headers) apply; the global
            // `--insecure-skip-tls-verify` cannot reach here: see `certificate_limit`.
            let conn = crate::runtime::connection_unsaid(
                &GlobalOpts { insecure_skip_tls_verify: false, ..globals.clone() },
                &setup.config,
                setup.hosts.get(&key),
            )
            .map(|(conn, warnings)| {
                // One line each, like everything this helper says (see the module docs).
                let insecure = conn.tls().accepts_invalid_certs().then(|| {
                    ErrorKind::TlsVerificationDisabled {
                        source: forgejo_core::http::InsecureSource::Setting { host: key.clone() },
                    }
                });
                for kind in warnings.into_iter().map(ErrorKind::from).chain(insecure) {
                    crate::cmd::support::warn(&one_line(&kind));
                }
                conn
            });
            let refreshed = conn.and_then(|conn| {
                crate::oauth_refresh::refresh_blocking(
                    s,
                    &mut setup.hosts,
                    &key,
                    &login,
                    &mut creds,
                    &url,
                    &conn,
                )
            });
            match refreshed {
                Ok((fresh, unsaved)) => {
                    if let Some(e) = unsaved {
                        crate::cmd::support::warn(&format!(
                            "warning: {}",
                            forgejo_core::error::render::error_line(&e)
                        ));
                    }
                    common::Credential::Oauth(Box::new(fresh))
                }
                Err(e) => {
                    warn_refresh_failed(&e, &key);
                    credential
                }
            }
        }
        _ => credential,
    };

    // Deliberately not saving `hosts.toml` here: git can invoke a helper many times during one
    // fetch, and rewriting the file under a `git` process's feet buys nothing. A refresh is the
    // exception and saves itself, because a rotated refresh token that is not recorded is a
    // session that cannot be renewed again.
    Some((login, credential))
}

/// The names a URL has where the token is what counts: `git` from an SSH address, and those that
/// scripts, Forgejo's own migrations (`oauth2`) and the checkout action (`x-access-token`) write.
const PLACEHOLDERS: [&str; 5] = ["oauth2", "x-access-token", "git", "token", "fjo"];

/// The login to answer with when git asks for `name`'s credential on `host`: the saved one of that
/// name. The active one is only for a name that is nobody's; for somebody else it would push as
/// the wrong account, where git should ask. `Ok(None)` leaves the environment's token, which
/// carries its own identity.
fn login_for(
    setup: &Setup,
    globals: &GlobalOpts,
    host: &HostKey,
    name: Option<&str>,
) -> Result<Option<String>> {
    let named = name.filter(|n| !n.is_empty());
    let is = |login: &str| named.is_some_and(|n| n.eq_ignore_ascii_case(login));
    let anybodys = named.is_none() || PLACEHOLDERS.into_iter().any(is);
    if let Some(asked) = &globals.login {
        let login = setup.login(host, Some(asked))?;
        return match anybodys || is(asked) {
            true => Ok(login),
            false => Err(crate::cmd::support::usage("git asks for another login")),
        };
    }
    let logins = setup.hosts.get(host).map(|h| h.logins.as_slice()).unwrap_or_default();
    match logins.iter().find(|l| is(&l.user)) {
        Some(saved) => Ok(Some(saved.user.clone())),
        None if anybodys => setup.login(host, None),
        None => Ok(None),
    }
}

/// Why the helper has no answer for a login on `host` that signs its requests: git over HTTPS
/// takes a token or a password and nothing else.
fn signed_line(host: &HostKey) -> String {
    format!(
        "warning: the login on {host} signs API requests with an SSH key, which git over HTTPS \
         cannot use: use SSH remotes (`{}`), or {}",
        Command::new("config set git_protocol ssh").with_host(host.as_str()),
        common::token_instead(host)
    )
}

/// Said when the helper's OAuth refresh fails on the instance's certificate.
///
/// The helper uses the host's settings from `hosts.toml` — its `ca_file`, client certificate and
/// `insecure` — but never the global flag. git runs it, not fjo, so `--insecure-skip-tls-verify`
/// given to the fjo command that ran git never reaches it, and there is no channel for that
/// permission that the environment cannot forge. The old token is still handed to git.
fn certificate_limit(host: &HostKey) -> String {
    let to = |words: &str| Command::new(words).with_host(&host.to_string());
    format!(
        "warning: could not renew the OAuth session: the instance's TLS certificate is not \
         trusted, and --insecure-skip-tls-verify cannot reach the git credential helper. Trust \
         the instance's CA (`{}`), or log in with a token instead of OAuth (`{}`).",
        to("config set ca_file /path/to/ca.pem"),
        to("auth login --with-token"),
    )
}

/// Say once per helper process, on one line, why the session was not renewed. git reads the
/// helper's stderr straight to the user, in the middle of its own output, so a multi-line
/// diagnosis — or the same one per request — would bury the push it interrupts.
fn warn_refresh_failed(e: &forgejo_core::Error, host: &HostKey) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| crate::cmd::support::warn(&refresh_failed_line(e, host)));
}

/// `kind` as the helper says a warning: its headline, on one line.
fn one_line(kind: &ErrorKind) -> String {
    format!("warning: {}", forgejo_core::error::render::headline(kind))
}

fn refresh_failed_line(e: &forgejo_core::Error, host: &HostKey) -> String {
    match e.kind() {
        ErrorKind::Tls {
            problem: TlsProblem::UntrustedIssuer | TlsProblem::Certificate, ..
        } => certificate_limit(host),
        _ => format!(
            "warning: could not renew the OAuth session ({}); git gets the old token",
            forgejo_core::error::render::error_headline(e)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limit is stated with both ways out, since the flag cannot help here.
    #[test]
    fn the_certificate_limit_names_both_remedies() {
        let host = HostKey::parse("git.example.org").unwrap();
        let limit = certificate_limit(&host);
        assert!(limit.contains("config set ca_file /path/to/ca.pem --host git.example.org"));
        assert!(limit.contains("auth login --with-token --host git.example.org"), "{limit}");
        let tls = ErrorKind::Tls {
            host: "git.example.org".into(),
            cause: "UnknownIssuer".into(),
            problem: TlsProblem::UntrustedIssuer,
        };
        assert_eq!(refresh_failed_line(&tls.into(), &host), limit);
        // A handshake the two ends cannot agree on is no certificate's fault.
        let handshake = ErrorKind::Tls {
            host: "git.example.org".into(),
            cause: "received fatal alert: ProtocolVersion".into(),
            problem: TlsProblem::Handshake,
        };
        assert!(!refresh_failed_line(&handshake.into(), &host).contains("certificate"));
        assert!(!limit.contains('\n'), "one line");
    }

    /// Bug this prevents: the helper printing a connection's multi-line warning blocks (checks
    /// off, a header's unset variable) in the middle of git's progress output.
    #[test]
    fn connection_warnings_are_one_line_each() {
        let host = forgejo_core::config::HostKey::parse("git.example.org").unwrap();
        let kinds = [
            ErrorKind::TlsVerificationDisabled {
                source: forgejo_core::http::InsecureSource::Setting { host: host.clone() },
            },
            ErrorKind::from(forgejo_core::http::ConnectionWarning::EnvHeaderUnset {
                host: host.to_string(),
                header: "x-proxy".into(),
                var: "PROXY_TOKEN".into(),
            }),
        ];
        for kind in &kinds {
            let line = one_line(kind);
            assert!(line.starts_with("warning: ") && !line.contains('\n'), "{line}");
        }
    }

    /// Any other failure is one line too, naming the cause.
    #[test]
    fn a_refresh_failure_is_one_line() {
        let e = forgejo_core::Error::new(ErrorKind::OauthRefreshFailed {
            host: "git.example.org".into(),
            login: "ada".into(),
            reason: Some("invalid_grant".into()),
        });
        let line = refresh_failed_line(&e, &HostKey::parse("git.example.org").unwrap());
        assert!(!line.contains('\n'), "{line}");
        assert!(line.contains("old token"), "{line}");
    }

    #[test]
    fn a_request_is_read_up_to_the_blank_line() {
        let mut input = "protocol=https\nhost=git.example.org\n\nignored=yes\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("protocol"), Some("https"));
        assert_eq!(req.get("host"), Some("git.example.org"));
        assert_eq!(req.get("ignored"), None);
    }

    /// Bug this prevents: splitting on the last `=` (or on every `=`), which mangles a value that
    /// legitimately contains one — git sends `wwwauth[]=Basic realm="x=y"` on a 401.
    #[test]
    fn a_value_may_contain_an_equals_sign() {
        let mut input = "wwwauth[]=Basic realm=\"a=b\"\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("wwwauth[]"), Some("Basic realm=\"a=b\""));
    }

    /// Bug this prevents: honouring `erase`. git erases credentials after a 401, so one expired
    /// token during `git push` would silently log the user out of fjo, and the next `fjo`
    /// command would report "you are not logged in" with nothing linking it to the push.
    #[test]
    fn store_and_erase_do_nothing_at_all() {
        for op in ["store", "erase"] {
            let args = Args { operation: op.to_owned() };
            let mut input =
                "protocol=https\nhost=git.example.org\npassword=typed-by-a-human\n".as_bytes();
            let mut out = Vec::new();
            run_with(&GlobalOpts::default(), &args, &mut input, &mut out).unwrap();
            assert!(out.is_empty(), "{op} answered with {:?}", String::from_utf8_lossy(&out));
        }
    }
}
