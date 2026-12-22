//! The checks that ask the selected host: whether it answers, whether the credential works, and
//! whether the repository a command here would act on is there. Nothing else is asked, and no
//! other host is.

use std::future::Future;
use std::time::Duration;

use forgejo_core::config::{HostEntry, Unsaveable};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Phase, Result, SignFailure, TokenSource};
use forgejo_core::http::{Client, RetryPolicy};

use super::check::{Check, CheckName, Fix, Status, one_line};
use crate::cmd::auth::{common, probe};
use crate::cmd::nodeinfo::Software;
use crate::global::GlobalOpts;
use crate::runtime::{About, CredentialState, Inspect, Runtime, Warned};

/// The longest any one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How the doctor's runtime reaches the instance: one attempt per request, none slower than
/// [`REQUEST_TIMEOUT`].
fn how() -> Inspect {
    Inspect { request_timeout: REQUEST_TIMEOUT, retry: RetryPolicy::none() }
}

/// `instance`, `account`, `repository`, each skipped with `why`.
pub fn skipped(why: &str) -> [Check; 3] {
    [CheckName::Instance, CheckName::Account, CheckName::Repository].map(|n| Check::skipped(n, why))
}

/// What the account check leaves the repository check to work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usable {
    /// The credential works (or there is none to check, which the account check failed on).
    Yes,
    /// An OAuth access token past its expiry that the next command renews: the repository is
    /// still worth asking about, though the server may refuse the lapsed token.
    UntilRenewed,
    No,
}

/// The three checks, against the host a command here would use, and what the runtime would have
/// warned about (for [`absorb`]). Requests go out through a runtime that only looks
/// ([`Runtime::inspect`]): one attempt each, nothing written. `refused` is whether git would not
/// read the checkout.
pub fn checks(globals: &GlobalOpts, refused: bool) -> ([Check; 3], Vec<Warned>) {
    let mut rt = match Runtime::inspect(globals, how()) {
        Ok(rt) => rt,
        Err(e) => return (unbuilt(globals, &e), Vec::new()),
    };
    let host = rt.host().to_string();
    let mut checks = crate::runtime::block_on_value(async {
        // Without the credential first: what is wrong with it says nothing of the instance.
        let instance = instance(&rt.client().anonymous(), Some(rt.client()), &host).await;
        let (account, usable) = match instance.status {
            Status::Failed => {
                (Check::skipped(CheckName::Account, "the instance did not answer"), Usable::No)
            }
            Status::Ok | Status::Warning | Status::Skipped => {
                let (mut account, usable) = account(&rt, globals).await;
                name_the_chosen(&rt, globals, &mut account);
                (account, usable)
            }
        };
        let repository = match (usable, instance.status) {
            (_, Status::Failed) => {
                Check::skipped(CheckName::Repository, "the instance did not answer")
            }
            (Usable::No, _) => {
                Check::skipped(CheckName::Repository, "the account check did not pass")
            }
            (Usable::Yes | Usable::UntilRenewed, _) => {
                repository(&rt, globals, usable, refused).await
            }
        };
        [instance, account, repository]
    });
    web_session(&mut rt, &mut checks[1]);
    // After the requests: the client's own warnings are among them.
    (checks, rt.take_warnings())
}

/// What a failure to build the runtime is about, and so which check reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Broke {
    /// The connection settings (a CA or client certificate that will not load): the connection
    /// check says so already, and nothing can reach the instance.
    Connection,
    /// The login or the credential (`--login` naming none, a keyring that refused): the instance
    /// can still be asked who it is, anonymously.
    Account,
    /// Anything else: reported on the instance check.
    Other,
}

impl Broke {
    fn of(e: &Error) -> Self {
        match e.kind() {
            ErrorKind::ConnectionSetting { .. } => Self::Connection,
            ErrorKind::NotAuthenticated { .. }
            | ErrorKind::UnknownLogin { .. }
            | ErrorKind::KeyringUnavailable { .. }
            | ErrorKind::JobTokenElsewhere { .. }
            | ErrorKind::SshSigning { .. }
            | ErrorKind::CredFilePermissions { .. } => Self::Account,
            _ => Self::Other,
        }
    }
}

/// The three checks when the runtime could not be built, each failure on the check it is about.
fn unbuilt(globals: &GlobalOpts, e: &Error) -> [Check; 3] {
    match Broke::of(e) {
        Broke::Connection => skipped("the connection settings did not load"),
        Broke::Account => [
            anonymous_instance(globals),
            Check::from_error(CheckName::Account, None, e),
            Check::skipped(CheckName::Repository, "the account check did not pass"),
        ],
        Broke::Other => {
            let [_, account, repository] = skipped("the instance check failed");
            [Check::from_error(CheckName::Instance, None, e), account, repository]
        }
    }
}

/// [`unbuilt`], for the command-level tests.
#[cfg(test)]
pub(super) fn unbuilt_for_test(globals: &GlobalOpts, e: &Error) -> [Check; 3] {
    unbuilt(globals, e)
}

/// The instance check with no credential, for when none could be read: `GET /version` is public
/// on a default instance.
fn anonymous_instance(globals: &GlobalOpts) -> Check {
    let (host, client) = match crate::runtime::anonymous_client(globals, REQUEST_TIMEOUT) {
        Ok(found) => found,
        Err(e) => return Check::from_error(CheckName::Instance, None, &e),
    };
    crate::runtime::block_on_value(instance(&client, None, &host))
}

/// Add to the report what the runtime warned about and no check already says: a keyring that
/// would not answer, an `http://` instance that redirects to `https://`. What the local checks
/// read themselves (`hosts.toml`, the connection settings) is theirs and left out. It goes on the
/// account check (the connection check when the account was skipped), which becomes a warning if
/// it was ok, with the warning's own fix.
pub fn absorb(checks: &mut [Check], warnings: &[Warned]) {
    for warning in warnings.iter().filter(|w| w.about != About::Local) {
        let headline = &warning.headline;
        if checks.iter().any(|c| c.detail.contains(headline.as_str())) {
            continue;
        }
        let target = match checks.iter().position(|c| c.name == CheckName::Account) {
            Some(i) if checks[i].status != Status::Skipped => Some(i),
            _ => checks.iter().position(|c| c.name == CheckName::Connection),
        };
        let Some(check) = target.and_then(|i| checks.get_mut(i)) else { continue };
        add(check, headline, warning.remedy.clone().map(Fix::rendered));
    }
}

/// `fut`, or a timeout naming `host` once [`REQUEST_TIMEOUT`] has passed.
async fn bounded<T>(host: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(REQUEST_TIMEOUT, fut).await.unwrap_or_else(|_| {
        Err(Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: REQUEST_TIMEOUT,
            phase: Phase::Headers,
            stalled: false,
        }))
    })
}

/// `GET /version`, with no credential, and `signed_in` when that is refused: an instance may
/// require signing in for everything. Refused again, it answered, and the rest is the account
/// check's to report.
async fn instance(anonymous: &Client, signed_in: Option<&Client>, host: &str) -> Check {
    let closed = |found: &Result<probe::Instance>| {
        found.as_ref().is_err_and(|e| matches!(e.ctx.status, Some(401 | 403)))
    };
    let mut found = bounded(host, probe::instance(anonymous)).await;
    if let Some(client) = signed_in.filter(|_| closed(&found)) {
        found = bounded(host, probe::instance(client)).await.or(found);
    }
    match found {
        Ok(found) => answered(host, &found),
        Err(e) if matches!(e.ctx.status, Some(401 | 403)) => {
            Check::ok(CheckName::Instance, format!("{host} answers, and asks for a login first"))
        }
        // Which of the two it is only its reader knows, so there is no command to give.
        Err(e) if e.is_not_found() => Check::failed(
            CheckName::Instance,
            format!(
                "{host} answers, but has no {}/api/v1/version: it may not be a Forgejo server, or \
                 the URL may be missing a path",
                anonymous.web_base()
            ),
            None,
        ),
        Err(e) => Check::from_error(CheckName::Instance, None, &e.on_instance(host)),
    }
}

/// The instance check once `/version` answered: its software and version, and a warning when it
/// is not Forgejo, or is a major version behind what fjo was built for.
fn answered(host: &str, found: &probe::Instance) -> Check {
    let software = Software::of(&found.version);
    let detail =
        format!("{host} · {} · {} ms", one_line(&software.to_string()), found.latency.as_millis());
    let problem = match software {
        Software::Other { .. } => {
            "this does not say it is Forgejo, which fjo is made for, so some commands may not work"
                .to_owned()
        }
        Software::Forgejo { version } if older_than_spec(version) => format!(
            "a major version older than the Forgejo API fjo was built for ({}), so some commands \
             may not work there",
            crate::spec_version()
        ),
        Software::Forgejo { .. } => return Check::ok(CheckName::Instance, detail),
    };
    // Nothing the user can run on their machine changes what the server is.
    Check::warning(CheckName::Instance, format!("{detail}; {problem}"), None)
}

/// Whether `version`, a Forgejo's own, is a whole major version older than the API fjo was built
/// for: the boundary at which commands fjo offers may be missing there. Forgejo's minor versions
/// do not change the API.
fn older_than_spec(version: &str) -> bool {
    let major = |v: &str| v.trim().split(['.', '-', '+']).next()?.parse::<u64>().ok();
    matches!((major(version), major(crate::spec_version())), (Some(there), Some(built)) if there < built)
}

/// The credential, read as stored (an OAuth session is reported, never renewed), then
/// `GET /user`; and whether the credential can be used for the repository check.
async fn account(rt: &Runtime, globals: &GlobalOpts) -> (Check, Usable) {
    let host = rt.host().to_string();
    let source = match rt.credential() {
        CredentialState::None => return (nobody(rt), Usable::No),
        CredentialState::Locked => return (locked(), Usable::No),
        CredentialState::Oauth { expires_at, renewable, .. }
            if *expires_at <= jiff::Timestamp::now() =>
        {
            let usable = if *renewable { Usable::UntilRenewed } else { Usable::No };
            return (expired(&host, *renewable), usable);
        }
        other => other.source().cloned(),
    };
    let kind = match rt.credential() {
        CredentialState::Oauth { .. } => "OAuth session".to_owned(),
        CredentialState::Signed { signer, .. } => {
            format!("SSH key {} ({})", signer.key_id, signer.describe())
        }
        CredentialState::Token { .. } | CredentialState::None | CredentialState::Locked => {
            "access token".to_owned()
        }
    };
    let from = source.as_ref().map(common::source_label).unwrap_or_default();
    match bounded(&host, probe::account(rt.client())).await {
        Ok(found) => {
            // A token from the environment is not filed under the saved login, so a different
            // account behind it says nothing about the saved one.
            let from_env = matches!(source, Some(TokenSource::Env { .. }));
            let mut detail = format!("{} ({from}) · {kind}", found.login);
            if let Some(var) = named_by(rt, globals).filter(|_| !from_env) {
                detail.push_str(&format!(" · chosen by ${var}"));
            }
            if found.is_admin {
                detail.push_str(" · site admin");
            }
            let saved = rt.login().and_then(|login| saved_host(rt)?.login(login));
            let scopes =
                saved.filter(|_| !from_env).map(|l| l.scopes.as_slice()).unwrap_or_default();
            if !scopes.is_empty() {
                let scopes: Vec<String> = scopes.iter().map(ToString::to_string).collect();
                detail.push_str(&format!(" · scopes: {}", scopes.join(", ")));
            }
            let check = match rt.login().filter(|_| !from_env) {
                Some(saved) if !crate::cmd::support::resolve::same_name_ci(saved, &found.login) => {
                    Check::warning(
                        CheckName::Account,
                        format!(
                            "{detail}; saved as login {saved}, but the server says {}",
                            found.login
                        ),
                        None,
                    )
                }
                Some(_) | None => match unrenewable(rt, source.as_ref()) {
                    Some(why) => {
                        Check::warning(CheckName::Account, format!("{detail}; {why}"), None)
                    }
                    None => Check::ok(CheckName::Account, detail),
                },
            };
            (check, Usable::Yes)
        }
        // Works from a terminal, which this never asks.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::SshSigning { failure: SignFailure::EncryptedKeyNoPrompt, .. }
            ) =>
        {
            let detail = format!(
                "{from} · {kind}; not checked: the key is encrypted, so each command asks for its \
                 passphrase, and fails where nobody can be asked"
            );
            (Check::warning(CheckName::Account, detail, None), Usable::No)
        }
        // A token made for a job seldom may read who it is for, and works for what it is for.
        Err(e) if matches!(e.kind(), ErrorKind::InsufficientScope { .. }) => {
            let detail = format!(
                "{from} · {kind}; the token has no read:user scope, so whose it is cannot be read, \
                 and commands that ask for it fail"
            );
            (Check::warning(CheckName::Account, detail, None), Usable::Yes)
        }
        Err(e) => {
            let refused = matches!(e.kind(), ErrorKind::TokenRejected { .. });
            let mut check =
                Check::from_error(CheckName::Account, Some(&from), &e.on_instance(host));
            // Where the environment's token is used, a login may not be: only its owner can say.
            if let Some(TokenSource::Env { var }) = source.as_ref().filter(|_| refused) {
                check.fix = None;
                check.detail.push_str(&format!("; export a valid token in ${var}"));
            }
            (check, Usable::No)
        }
    }
}

/// The account check with no credential: not logged in, or logged in where nothing looks.
fn nobody(rt: &Runtime) -> Check {
    const STORE: &str = forgejo_core::config::secrets::STORE_VAR;
    let e = Error::new(ErrorKind::NotAuthenticated { host: rt.host().to_string() });
    let mut check = Check::from_error(CheckName::Account, None, &e);
    if rt.reads_only_the_environment() {
        let set = crate::env::var(STORE).is_some();
        let setting = if set { format!("${STORE}") } else { "credential_store".to_owned() };
        check.detail.push_str(&format!(
            "; {setting} is env, so only $FJO_TOKEN and $FORGEJO_TOKEN are read, and no saved login"
        ));
        check.fix = None;
        if set && saved_host(rt).is_some_and(|h| !h.logins.is_empty()) {
            check.detail.push_str("; clear it in your shell to use the saved login");
        }
    }
    check
}

/// The account check with a locked keyring, which this does not ask to unlock.
fn locked() -> Check {
    let said = "OS keyring is unavailable: it is locked, so whether you are logged in is not known; \
                unlock it and run this again";
    Check::warning(CheckName::Account, said, None)
}

/// The variable that chose the login, if one did.
fn named_by(rt: &Runtime, globals: &GlobalOpts) -> Option<&'static str> {
    let chosen = rt.known_hosts().login_variable(rt.host(), &crate::env::PROCESS);
    chosen.filter(|_| globals.login.is_none()).map(|(var, _)| var)
}

/// Say which login a problem of the account check is of, when one was chosen: the fix is about
/// that one too. An account that answered is named first already.
fn name_the_chosen(rt: &Runtime, globals: &GlobalOpts, check: &mut Check) {
    let by = match named_by(rt, globals) {
        Some(var) => format!("${var}"),
        None if globals.login.is_some() => "--login".to_owned(),
        None => return,
    };
    let from_env = matches!(rt.credential().source(), Some(TokenSource::Env { .. }));
    let Some(login) = rt.login().filter(|l| !from_env && !check.detail.starts_with(l)) else {
        return;
    };
    check.detail.push_str(&format!("; that is login {login}, chosen by {by}"));
}

/// The saved host the requests go to.
fn saved_host(rt: &Runtime) -> Option<&HostEntry> {
    rt.known_hosts().get(rt.host())
}

/// Why an OAuth session will not outlive its access token, though it could be renewed: each
/// renewal replaces what is stored, and `hosts.toml` is not fjo's to change.
fn unrenewable(rt: &Runtime, source: Option<&TokenSource>) -> Option<String> {
    let session = matches!(rt.credential(), CredentialState::Oauth { renewable: true, .. });
    let in_file = matches!(source, Some(TokenSource::File { .. }));
    if !session || !in_file {
        return None;
    }
    let why = match rt.known_hosts().unsaveable()? {
        Unsaveable::Managed { target } => format!("{} is not fjo's to change", target.display()),
        Unsaveable::Directory { dir } => format!("{} is read-only", dir.display()),
    };
    Some(format!(
        "the session cannot be renewed, since {why}: it ends with its access token. An access \
         token there, or in $FJO_TOKEN, needs no renewing"
    ))
}

/// Add the login's web session to the account check: the pages Forgejo has no API for (boards)
/// are reached with one. Read as stored and not tried, since trying one signs in.
fn web_session(rt: &mut Runtime, account: &mut Check) {
    let cred = match rt.load_web_credential() {
        Ok(Some(cred)) => cred,
        Ok(None) => return,
        // Kept with the runtime's warnings: the environment check says it of its variable.
        Err(e) => {
            let unread = matches!(e.kind(), ErrorKind::Usage(_));
            let again = Command::new("auth login --with-password").with_host(rt.host().as_str());
            return rt.keep(Warned {
                about: About::Credential,
                headline: forgejo_core::error::render::error_headline(&e),
                remedy: unread.then(|| again.to_string()),
            });
        }
    };
    if account.status == Status::Skipped {
        return;
    }
    if cred.remember_expires_at <= jiff::Timestamp::now() {
        let host = rt.host().to_string();
        let again = Command::new("auth login --with-password").with_host(&host);
        return add(account, "the web session has expired", Some(Fix::fjo(again)));
    }
    let until = cred.remember_expires_at.strftime("%Y-%m-%d");
    account.detail.push_str(&format!(" · web session until {until}"));
}

/// A problem found beside what `check` is about: it becomes a warning if it was fine.
fn add(check: &mut Check, problem: &str, fix: Option<Fix>) {
    check.detail = match check.status {
        Status::Skipped => problem.to_owned(),
        Status::Ok | Status::Warning | Status::Failed => format!("{}; {problem}", check.detail),
    };
    if matches!(check.status, Status::Ok | Status::Skipped) {
        check.status = Status::Warning;
        check.fix = fix;
    }
}

/// An OAuth session past its expiry: the next command renews it when it can (reported,
/// never renewed here), otherwise it needs a new login.
fn expired(host: &str, renewable: bool) -> Check {
    if renewable {
        return Check::warning(
            CheckName::Account,
            "the OAuth access token has expired; the next command renews it",
            None,
        );
    }
    let login = Command::new("auth login --web").with_host(host);
    Check::failed(
        CheckName::Account,
        "the OAuth session has expired and cannot be renewed",
        Some(Fix::fjo(login)),
    )
}

/// The repository a command here would act on, `GET /repos/{owner}/{repo}`. Skipped only when
/// nothing names one (no `-R`, no `$FJO_REPO`, no work tree); a checkout whose repository cannot
/// be resolved (its remote on a host fjo does not know) fails.
async fn repository(rt: &Runtime, globals: &GlobalOpts, usable: Usable, refused: bool) -> Check {
    let ctx = match rt.repo(globals) {
        Ok(ctx) => ctx,
        Err(_) if refused && names_no_repository(rt, globals) => {
            return Check::skipped(CheckName::Repository, "git refuses this checkout (see git)");
        }
        Err(_) if names_no_repository(rt, globals) => {
            return Check::skipped(
                CheckName::Repository,
                format!("none: not in a checkout of a repository on {}", rt.host()),
            );
        }
        Err(e) => return Check::from_error(CheckName::Repository, None, &e),
    };
    let slug = &ctx.slug;
    let api = crate::cmd::support::api(rt);
    match bounded(rt.host().as_str(), api.repo().get(&slug.owner, &slug.name)).await {
        Ok(repo) => {
            let permission = repo.permissions.as_ref().map_or("none", |p| {
                if p.admin {
                    "admin"
                } else if p.push {
                    "write"
                } else if p.pull {
                    "read"
                } else {
                    "none"
                }
            });
            let detail = format!(
                "{slug} (via {}) · default branch {} · permission {permission}",
                ctx.source,
                one_line(&repo.default_branch)
            );
            let state = match (repo.archived, repo.mirror) {
                (true, _) => Some("archived"),
                (false, true) => Some("a mirror"),
                (false, false) => None,
            };
            match state {
                Some(state) => Check::warning(
                    CheckName::Repository,
                    format!("{detail}; it is {state}, so writes will be refused"),
                    None,
                ),
                None => Check::ok(CheckName::Repository, detail),
            }
        }
        // The access token has lapsed and nothing renews it here: the server's refusal says
        // nothing about the repository.
        Err(e) if usable == Usable::UntilRenewed && matches!(e.ctx.status, Some(401 | 403)) => {
            Check::warning(
                CheckName::Repository,
                format!(
                    "{slug} (via {}) not checked: the expired access token renews on the next command",
                    ctx.source
                ),
                None,
            )
        }
        Err(e) => {
            Check::from_error(CheckName::Repository, None, &e.on_instance(rt.host().as_str()))
        }
    }
}

/// Whether nothing names a repository here: no `-R`, no `$FJO_REPO`/`$FORGEJO_REPO`, and no work
/// tree to read a remote from.
fn names_no_repository(rt: &Runtime, globals: &GlobalOpts) -> bool {
    let env_repo = ["FJO_REPO", "FORGEJO_REPO"].iter().any(|v| crate::env::var(v).is_some());
    globals.repo.is_none() && !env_repo && matches!(rt.git().git_dir(), Ok(None))
}

/// `fjo doctor` again, with the flags that chose the host and repository.
pub fn rerun(globals: &GlobalOpts, offline: bool) -> Command {
    // `--login`, `--sudo` and `--cwd` every printed command carries itself.
    let mut cmd = Command::new("doctor");
    if let Some(h) = globals.host.as_deref() {
        cmd = cmd.with_host(h);
    }
    if let Some(r) = &globals.repo {
        cmd = cmd.flag_value("-R", &r.to_string());
    }
    if offline {
        cmd = cmd.flag("--offline");
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_older_than_the_spec_is_noticed() {
        let major: u64 = crate::spec_version().split('.').next().unwrap().parse().unwrap();
        assert!(older_than_spec(&format!("{}.0.5", major - 1)));
        assert!(!older_than_spec(&format!("{major}.0.0")));
        assert!(!older_than_spec(&format!("{}.0.0-dev-12-abc", major + 1)));
        assert!(!older_than_spec("built-by-hand"), "nothing to compare");

        let said = |version: &str| {
            let latency = Duration::from_millis(3);
            answered("forge.test", &probe::Instance { version: version.to_owned(), latency })
        };
        let now = said(&format!("{major}.0.3+gitea-1.22.0"));
        assert_eq!(now.status, Status::Ok, "{now:?}");
        assert!(now.detail.contains(&format!("Forgejo {major}.0.3")), "{now:?}");
        // The `1.22.0` that every Forgejo has is no version of its own.
        assert_eq!(said("1.0.0+gitea-99.0.0").status, Status::Warning);
        assert!(said("1.24.2").detail.contains("does not say it is Forgejo"));
    }

    /// The rerun names everything that chose the host, the login and the checkout.
    #[test]
    fn the_rerun_carries_the_flags_that_chose_what_was_checked() {
        let globals = GlobalOpts {
            host: Some("forge.test".into()),
            repo: "o/r".parse().ok(),
            ..GlobalOpts::default()
        };
        assert_eq!(
            rerun(&globals, true).to_string(),
            "fjo doctor --host forge.test -R o/r --offline"
        );
        assert_eq!(rerun(&GlobalOpts::default(), false).to_string(), "fjo doctor");
    }

    /// A runtime that cannot be built is reported on the check its failure is about.
    #[test]
    fn a_failure_to_build_the_runtime_goes_to_the_check_it_is_about() {
        let login = Error::new(ErrorKind::UnknownLogin {
            host: "forge.test".into(),
            login: "bob".into(),
            var: None,
            known: vec![],
        });
        assert_eq!(Broke::of(&login), Broke::Account);
        let conn = Error::new(ErrorKind::ConnectionSetting {
            host: "forge.test".into(),
            key: forgejo_core::config::InstanceKey::CaFile,
            header: None,
            path: None,
            reason: "unreadable".into(),
        });
        assert_eq!(Broke::of(&conn), Broke::Connection);
        let [instance, account, repository] = unbuilt(&GlobalOpts::default(), &conn);
        assert_eq!(
            [instance.status, account.status, repository.status],
            [Status::Skipped, Status::Skipped, Status::Skipped]
        );
        let other = Error::new(ErrorKind::NoHostConfigured);
        assert_eq!(Broke::of(&other), Broke::Other);
    }

    #[test]
    fn an_expired_session_that_can_renew_is_a_warning_and_one_that_cannot_fails() {
        assert_eq!(expired("forge.test", true).status, Status::Warning);
        let c = expired("forge.test", false);
        assert_eq!(c.status, Status::Failed);
        assert!(c.fix.unwrap().to_string().contains("auth login --web --host forge.test"));
    }
}
