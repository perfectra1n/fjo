//! `fjo auth status` — who you are on each host, and whether the token still works.
//!
//! Two properties are load-bearing and both are pinned by tests:
//!
//! * **No token, ever, in any form.** This is the output people paste into bug reports and
//!   screenshots. There is deliberately no `--show-token`; `fjo auth token` is the scripting
//!   exit, and it warns when it is about to write a secret into scrollback.
//! * **`--json` exits 0 even when a host fails.** That is `gh`'s behaviour and scripts depend on
//!   it: a machine-readable report of a *failure* is a successful report. Without `--json` the
//!   command reports the failure through the taxonomy, so a shell `if` still works.

use std::io::Write;

use clap::Args as ClapArgs;
use forgejo_core::config::secrets::CredentialStore;
use forgejo_core::config::{EnvSecrets, HostEntry, HostKey};
use forgejo_core::error::{Error, ErrorKind, KeyringCause, Result, TokenSource, render};
use forgejo_core::http::Client;
use serde_json::{Value, json};

use super::common::{self, Setup};
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::output::{Term, project::FieldKind, project::FieldSpec};

/// `--json` selectable fields.
///
/// Hand-written because this command reports *fjo's* state rather than an API resource, so there
/// is no generated table in `forgejo_client::fields` to borrow. Names are snake_case for the same
/// reason every other `--json` name is (see `docs/output.md`).
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "host", kind: FieldKind::Str, doc: "host key as fjo stores it" },
    FieldSpec { name: "url", kind: FieldKind::Str, doc: "instance base URL" },
    FieldSpec { name: "login", kind: FieldKind::Str, doc: "account name on that host" },
    FieldSpec { name: "active", kind: FieldKind::Bool, doc: "the login fjo uses by default" },
    FieldSpec {
        name: "chosen_by",
        kind: FieldKind::Str,
        doc: "the variable that makes commands there act as this login, or null",
    },
    FieldSpec { name: "active_host", kind: FieldKind::Bool, doc: "the host fjo uses by default" },
    FieldSpec {
        name: "credential_store",
        kind: FieldKind::Enum(CredentialStore::VALUES),
        doc: "where the token is kept",
    },
    FieldSpec {
        name: "token_source",
        kind: FieldKind::Str,
        doc: "the exact keyring entry, file or variable; never the token",
    },
    FieldSpec {
        name: "authenticated",
        kind: FieldKind::Bool,
        doc: "whether GET /user succeeded just now",
    },
    FieldSpec { name: "scopes", kind: FieldKind::Array(&FieldKind::Str), doc: "recorded at login" },
    FieldSpec {
        name: "credential_kind",
        kind: FieldKind::Enum(&["pat", "oauth2", common::SIGNED_KIND]),
        doc: "a personal access token, an OAuth session, or an SSH key that signs requests",
    },
    FieldSpec {
        name: "ssh_key",
        kind: FieldKind::Str,
        doc: "the SSH key that signs requests: its fingerprint and where it is; else null",
    },
    FieldSpec {
        name: "expires_at",
        kind: FieldKind::Str,
        doc: "when an OAuth access token lapses; null for a token",
    },
    FieldSpec {
        name: "web_session",
        kind: FieldKind::Str,
        doc: "the web session for fjo web and fjo project: where it is kept, when it lapses, and why it \
              cannot be read",
    },
    FieldSpec { name: "is_admin", kind: FieldKind::Bool, doc: "site administrator" },
    FieldSpec { name: "error", kind: FieldKind::Str, doc: "why authentication failed, or null" },
];

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Show saved accounts and check their tokens.

Returns a nonzero exit code if any host fails authentication. With --json, returns
0 and includes authentication failures in the report.

Shows token locations, never token values. Use `fjo auth token` to print a token.";

/// How many hosts `status` checks at once.
///
/// Bounded rather than "all of them" for a reason the single-host loops do not have: each check is
/// a *different* server, so a wide fan-out is a wide fan-out of TLS handshakes from one CLI
/// process. Eight covers every realistic `hosts.toml` in one wave without behaving like a scanner.
const HOSTS_AT_ONCE: usize = 8;

/// `fjo auth <words>` for the account a stanza describes: `status` lists every saved instance, so
/// a command without `--host` and `--login` would act on whichever one is active. An account
/// known only from a credential in the environment is saved nowhere for `--login` to name.
fn command(row: &Row, words: &str) -> render::Command {
    let cmd = render::Command::new(&format!("auth {words}")).with_host(&row.host.to_string());
    let from_env = matches!(row.source, Some(TokenSource::Env { .. }));
    if row.login.is_empty() || from_env { cmd.for_another() } else { cmd.with_login(&row.login) }
}

/// How an OAuth session's remaining life reads in the human output.
///
/// `status` reports; it does not renew. An expired session showing as expired is the correct
/// answer to "is my login working?", and a diagnostic that silently mutates the thing it is
/// describing is a worse tool than one that does not.
fn session_line(expires_at: &str, renew: &render::Command) -> String {
    let Ok(at) = expires_at.parse::<jiff::Timestamp>() else {
        return format!("access token expires {expires_at}");
    };
    let secs = at.duration_since(jiff::Timestamp::now()).as_secs();
    if secs <= 0 {
        return format!("expired; run `{renew}` to renew it");
    }
    // Forgejo issues hour-long access tokens by default, but the lifetime is an instance
    // setting, and "expires in 38018984 minutes" is not a sentence anybody should read.
    let left = match secs {
        s if s < 60 * 60 => format!("{} minutes", s / 60),
        s if s < 60 * 60 * 48 => format!("{} hours", s / 3600),
        s => format!("{} days", s / 86_400),
    };
    format!("renews automatically; access token expires in {left}")
}

/// One (host, login) pair, checked.
struct Row {
    host: HostKey,
    url: String,
    login: String,
    active: bool,
    /// `$FJO_USER` or `$FORGEJO_USER`, when it names this login and so outranks the active one.
    chosen_by: Option<&'static str>,
    active_host: bool,
    store: CredentialStore,
    source: Option<TokenSource>,
    scopes: Vec<String>,
    kind: Option<&'static str>,
    expires_at: Option<String>,
    /// `SHA256:… (path or ssh-agent)`, for a login that signs its requests.
    ssh_key: Option<String>,
    /// The web session filed beside the API token, if any.
    ///
    /// A login may hold a token, a session, both, or neither — they authenticate different
    /// transports and neither substitutes for the other (see `forgejo_core::web`). Reporting
    /// only the token would leave someone whose `fjo project` commands started failing with
    /// nothing to look at, which is the question `auth status` exists to answer.
    ///
    /// Read from the store and never checked over the network: a session is verified by being
    /// used, and asking a status question should not mint one as a side effect.
    web: Option<WebSession>,
    /// `Ok(is_admin)` on success; the classified failure otherwise.
    outcome: std::result::Result<bool, Error>,
}

/// What is known of a login's web session.
struct WebSession {
    /// Where it lives; `None` when the keyring that may hold one did not say.
    source: Option<TokenSource>,
    /// The date its remember token lapses, or why the session cannot be read.
    until: std::result::Result<String, String>,
}

/// The web session of `login`, read as stored. `unheard` when the keyring did not answer for the
/// token, after which it is not asked again.
fn web_session(
    setup: &mut Setup,
    key: &HostKey,
    login: Option<&str>,
    which: &Which<'_>,
    unheard: bool,
) -> Option<WebSession> {
    let mut creds = setup.credentials(key, which.env_secrets_for.clone());
    let slot = forgejo_core::config::Slot::Web;
    let found = creds.secret(&mut setup.hosts, key, login.unwrap_or_default(), slot);
    common::warn_of(&mut creds, key);
    let (source, read) = match found {
        Ok(None) if !unheard => return None,
        Ok(None) => {
            let why = "not known, since the OS keyring did not answer";
            return Some(WebSession { source: None, until: Err(why.to_owned()) });
        }
        Ok(Some(t)) => {
            let read = crate::runtime::web_credential(&t, key);
            // What makes a saved one anew is in the error; one in the environment is cleared.
            let unset = forgejo_core::error::remedy::unset("FJO_WEB_SESSION", cfg!(windows));
            let read = read.map_err(|e| match t.is_from_env() {
                true => crate::cmd::support::usage(format!(
                    "{}; clear it: `{unset}`",
                    render::error_headline(&e)
                )),
                false => e,
            });
            (Some(t.source().clone()), read)
        }
        Err(e) => (None, Err(e)),
    };
    let until = match read {
        Ok(cred) => Ok(cred.remember_expires_at.strftime("%Y-%m-%d").to_string()),
        Err(e) => Err(render::error_headline(&e)),
    };
    Some(WebSession { source, until })
}

impl Row {
    fn to_json(&self) -> Value {
        json!({
            "host": self.host.to_string(),
            "url": self.url,
            "login": self.login,
            "active": self.active,
            "chosen_by": self.chosen_by,
            "active_host": self.active_host,
            "credential_store": self.store.as_str(),
            "token_source": self.source.as_ref().map(common::source_label),
            "authenticated": self.outcome.is_ok(),
            "scopes": self.scopes,
            "credential_kind": self.kind,
            "ssh_key": self.ssh_key,
            "expires_at": self.expires_at,
            "web_session": self.web.as_ref().map(|web| json!({
                "source": web.source.as_ref().map(common::source_label),
                "expires_at": web.until.as_ref().ok(),
                "error": web.until.as_ref().err(),
            })),
            "is_admin": self.outcome.as_ref().ok().copied().unwrap_or(false),
            "error": self.outcome.as_ref().err().map(render::error_headline),
        })
    }
}

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    // Field discovery first: asking what `--json` can select must not need a configured host.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };

    let mut setup = Setup::load()?;

    // Resolved first because that is what makes a host only the environment names (a job's
    // instance, `FORGEJO_HOST`) a known one, listed like the rest. No default host is no error.
    let chosen = match globals.host {
        Some(_) => Some(setup.choose(globals)?),
        None => crate::runtime::resolve_host(None, &mut setup.hosts, common::env()).ok(),
    };
    if let Some(chosen) = &chosen {
        common::same_host(globals, &setup.hosts, &chosen.host)?;
    }
    crate::runtime::spell_hosts(&setup.hosts);
    let default = match &globals.host {
        Some(_) => crate::runtime::resolve_host(None, &mut setup.hosts, common::env()).ok(),
        None => chosen.clone(),
    };
    let selected: Vec<HostKey> = match (&globals.host, &chosen) {
        (Some(_), Some(chosen)) => vec![chosen.host.clone()],
        _ => setup.hosts.keys(),
    };
    let which = Which {
        login: globals.login.as_deref(),
        default: default.map(|chosen| chosen.host),
        env_secrets_for: chosen.map(|chosen| chosen.env_secrets_for).unwrap_or_default(),
    };
    let mut emit = emit.bind(&Term::detect());

    if selected.is_empty() {
        // `[]` and exit 0 under a machine flag, for the same reason an empty list is not an error
        // anywhere else in fjo. Without one, the taxonomy's own remedy ("run fjo auth login")
        // is exactly the message this situation wants, so do not paraphrase it.
        if emit.machine() {
            return emit.json(&Value::Array(Vec::new()));
        }
        return Err(Error::new(ErrorKind::NoHostConfigured));
    }

    // Every command there stops on it, and the rows alone would not say why.
    if let Some(host) = which.default.as_ref().filter(|_| which.login.is_none())
        && let Err(e) = setup.hosts.login_for(host, None, common::env())
    {
        common::warn(&e.on_instance(host.as_str()));
    }

    // Phase 1, serial and deliberately so. `Credentials::token` takes `&mut setup.hosts` because
    // it records which store actually answered, and `take_warnings` drains onto stderr — both are
    // order-sensitive, and neither touches the network, so there is nothing here to overlap.
    let mut pending: Vec<Pending> = Vec::new();
    for key in &selected {
        pending.extend(plan_host(&mut setup, key, &which, globals));
    }

    // Phase 2, concurrent. This is the only part that talks to a server, and it is the one loop in
    // fjo where every iteration targets a *different* host: `common::client_for` builds with the
    // default `RetryPolicy`, so one decommissioned instance still in `hosts.toml` used to burn its
    // whole connect-timeout × retry budget before the next host was even tried — which is why a
    // stale entry made `fjo auth status` look hung rather than slow.
    //
    // `rows` is filled by reference rather than returned: `runtime::block_on` is typed
    // `Future<Output = Result<()>>` and borrows nothing, so a plain `&mut` out-parameter is the
    // whole adaptation needed.
    let mut rows: Vec<Row> = Vec::new();
    crate::runtime::block_on(async {
        rows = check_all(pending).await;
        Ok(())
    })?;

    // Records which credential store answered, so the next invocation does not repeat a D-Bus
    // round trip that will not work. Failing the command over it would be absurd.
    crate::runtime::remember_store(&mut setup.hosts);

    show(&mut emit, &rows)?;
    if emit.machine() {
        // Exit 0 even when a host failed: the user asked for a report and got a correct one.
        return Ok(());
    }

    // Report the first real failure through the taxonomy rather than inventing an exit code, so
    // the "what to do" block the renderer attaches to a `TokenRejected` survives. Note this is
    // exit 4 (authentication required), not `gh`'s 1 — see `docs/output.md`'s table, which fjo
    // scripts are written against.
    match rows.into_iter().find_map(|r| Some(r.outcome.err()?.on_instance(r.host.to_string()))) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The report: every row as a JSON array under machine output, otherwise the human view, drawn
/// for where it goes ([`Emit::term`]): the terminal, or a pipe for `--output`'s file.
fn show(emit: &mut Emit, rows: &[Row]) -> Result<()> {
    if emit.machine() {
        return emit.json(&Value::Array(rows.iter().map(Row::to_json).collect()));
    }
    let drawn = *emit.term();
    emit.render_text(|out| write_human(rows, &drawn, out))
}

/// A [`Row`] with its `GET /user` still outstanding.
///
/// Exists only to carry phase 1's result across into phase 2. `Row` cannot do that job itself: its
/// `outcome` is precisely the thing phase 2 produces, and the credential work that fills the other
/// fields interleaves borrowed data (`setup.hosts`) with owned data in a way that will not survive
/// being held across an `.await` in a concurrent stream. Everything here is therefore owned.
struct Pending {
    host: HostKey,
    url: String,
    login: String,
    active: bool,
    /// `$FJO_USER` or `$FORGEJO_USER`, when it names this login and so outranks the active one.
    chosen_by: Option<&'static str>,
    active_host: bool,
    store: CredentialStore,
    source: Option<TokenSource>,
    scopes: Vec<String>,
    /// Which kind of credential is filed, read from the credential store rather than from
    /// `hosts.toml`'s advisory `kind` — the store is the source of truth.
    kind: Option<&'static str>,
    /// When an OAuth access token lapses, RFC 3339. `None` for a personal access token.
    expires_at: Option<String>,
    /// `SHA256:… (path or ssh-agent)`, for a login that signs its requests.
    ssh_key: Option<String>,
    /// The web session filed beside the API token, if any.
    ///
    /// A login may hold a token, a session, both, or neither — they authenticate different
    /// transports and neither substitutes for the other (see `forgejo_core::web`). Reporting
    /// only the token would leave someone whose `fjo project` commands started failing with
    /// nothing to look at, which is the question `auth status` exists to answer.
    ///
    /// Read from the store and never checked over the network: a session is verified by being
    /// used, and asking a status question should not mint one as a side effect.
    web: Option<WebSession>,
    /// The client to ask `GET /user` with, or the failure that already settled this row — no
    /// token, an unusable URL. An `Err` here becomes the row's `outcome` untouched, so phase 2
    /// never has to re-derive a diagnosis phase 1 already made.
    check: std::result::Result<Client, Error>,
}

/// Every pending row's `GET /user`, concurrently, answering in the order they were planned.
///
/// `buffered`, never `buffer_unordered`, and the exit code is the reason rather than tidiness:
/// `run` takes the *first* failing row's error as the process's error, and `write_human` groups
/// stanzas by host. Under `buffer_unordered` the row that answered first would become the row that
/// decides both — so a script's exit code would depend on which of two broken hosts was slower,
/// and the human report would interleave hosts. `buffered` yields in input order, which is
/// `hosts.toml` order, which is what both of those behaviours were already promising.
async fn check_all(pending: Vec<Pending>) -> Vec<Row> {
    use futures::StreamExt;

    futures::stream::iter(pending)
        .map(|p| async move {
            let Pending {
                host,
                url,
                login,
                active,
                chosen_by,
                active_host,
                store,
                source,
                scopes,
                kind,
                expires_at,
                ssh_key,
                web,
                check,
            } = p;
            let (login, outcome) = match check {
                Ok(client) => match common::whoami(&client).await {
                    // With no login recorded, the server says whose token it is.
                    Ok(u) => (if login.is_empty() { u.login } else { login }, Ok(u.is_admin)),
                    Err(e) => (login, Err(e)),
                },
                Err(e) => (login, Err(e)),
            };
            Row {
                host,
                url,
                login,
                active,
                chosen_by,
                active_host,
                store,
                source,
                scopes,
                kind,
                expires_at,
                ssh_key,
                web,
                outcome,
            }
        })
        .buffered(HOSTS_AT_ONCE)
        .collect()
        .await
}

/// What [`plan_host`] needs to know beyond the host it plans.
struct Which<'a> {
    /// `--login`: only this one.
    login: Option<&'a str>,
    /// The host a command with no `--host` would use.
    default: Option<HostKey>,
    /// The only host the environment's token may be sent to: the one this command would use.
    /// Every other host is checked with what is stored for it.
    env_secrets_for: EnvSecrets,
}

/// The host's connection error once more, for each of its logins' rows. `Error` is not `Clone`;
/// the one error building a connection raises is rebuilt in full, anything else as its headline.
fn again(e: &Error) -> Error {
    match e.kind() {
        ErrorKind::ConnectionSetting { host, key, header, path, reason } => {
            Error::new(ErrorKind::ConnectionSetting {
                host: host.clone(),
                key: *key,
                header: header.clone(),
                path: path.clone(),
                reason: reason.clone(),
            })
        }
        other => crate::cmd::support::usage(render::headline(other)),
    }
}

/// Every login on one host, resolved down to "which client would check this row".
///
/// Synchronous on purpose — see the phase-1 comment in [`run`]. The network call this used to make
/// inline is now the `check` field, handed to [`check_all`].
///
/// Each host gets its own connection, built from its own settings: one host's CA, client
/// certificate and headers must never reach another.
fn plan_host(
    setup: &mut Setup,
    key: &HostKey,
    which: &Which<'_>,
    globals: &GlobalOpts,
) -> Vec<Pending> {
    let only = which.login;
    let Some(entry) = setup.hosts.get(key) else { return Vec::new() };
    // An error here — a CA file that went missing — fails this host's rows, not the others'.
    let conn = crate::runtime::connection(globals, &setup.config, Some(entry));
    let url = entry.url.clone();
    let active_login = entry.active_login.clone();
    let active_host = which.default.as_ref() == Some(key);
    let named = setup.hosts.login_variable(key, common::env()).filter(|_| only.is_none());
    let mut logins: Vec<(Option<String>, Vec<String>)> = entry
        .logins
        .iter()
        .filter(|l| only.is_none_or(|u| u == l.user))
        .map(|l| (Some(l.user.clone()), l.scopes.iter().map(ToString::to_string).collect()))
        .collect();
    // A host with no login recorded may still be usable, with a token from the environment.
    if entry.logins.is_empty() && only.is_none() {
        logins.push((None, Vec::new()));
    }

    let mut rows = Vec::new();
    for (login, scopes) in logins {
        let mut creds = setup.credentials(key, which.env_secrets_for.clone());
        let store = creds.effective_store(&setup.hosts, key);
        let token = crate::runtime::read_token(&mut creds, &mut setup.hosts, key, login.as_deref());
        // One that holds nothing for a machine without a keyring is no loss.
        let unheard = creds.warnings().iter().any(|kind| {
            matches!(kind, ErrorKind::KeyringUnavailable { cause } if *cause != KeyringCause::NoBackend)
        });
        common::warn_of(&mut creds, key);

        // Deliberately read after the API token, and deliberately not network-checked; see the
        // field's comment on `Pending`.
        let web = web_session(setup, key, login.as_deref(), which, unheard);

        let (source, kind, expires_at, ssh_key, check) = match token {
            Err(e) => (None, None, None, None, Err(e)),
            Ok(None) => (None, None, None, None, Err(setup.hosts.not_logged_in(key))),
            Ok(Some(t)) => {
                let source = t.source().clone();
                // The credential is read here and never outlives this expression: what crosses
                // into phase 2 is a built `Client` with the header already in it, so `Pending`
                // carries no secret a `Debug` or a panic message could reach. That holds for an
                // OAuth session too, which is why only the expiry — not the document — is kept.
                let credential = common::Credential::new(t);
                let session = credential.session();
                let kind = Some(credential.kind());
                let expires_at = session.map(|s| s.expires_at.to_string());
                let ssh_key = match &credential {
                    common::Credential::Signed(s) => {
                        Some(format!("{} ({})", s.key_id, s.describe()))
                    }
                    common::Credential::Pat(_) | common::Credential::Oauth(_) => None,
                };
                let may_prompt = crate::cmd::support::interact::may_prompt_for(
                    &setup.config,
                    Some(key.as_str()),
                );
                let check = match &conn {
                    Ok(conn) => HostEntry::from_input(&url).and_then(|e| {
                        common::client_for_kind(
                            &setup.hosts,
                            &e,
                            &credential,
                            source.clone(),
                            conn,
                            may_prompt,
                        )
                    }),
                    Err(e) => Err(again(e)),
                };
                (Some(source), kind, expires_at, ssh_key, check)
            }
        };

        rows.push(Pending {
            host: key.clone(),
            url: url.clone(),
            // With no login recorded, the one account the token is for is the active one.
            active: active_login == login,
            chosen_by: named.as_ref().filter(|(_, n)| login.as_ref() == Some(n)).map(|(v, _)| *v),
            login: login.unwrap_or_default(),
            active_host,
            store,
            source,
            scopes,
            kind,
            expires_at,
            ssh_key,
            web,
            check,
        });
    }

    if rows.is_empty() {
        rows.push(Pending {
            host: key.clone(),
            url,
            login: only.unwrap_or_default().to_owned(),
            active: false,
            chosen_by: None,
            active_host,
            store: setup.hosts.cached_store(key).unwrap_or_default(),
            source: None,
            scopes: Vec::new(),
            kind: None,
            expires_at: None,
            ssh_key: None,
            web: None,
            check: Err(setup.hosts.not_logged_in(key)),
        });
    }
    rows
}

/// The human block, one stanza per host. Shaped like `gh auth status` so the layout transfers.
fn write_human(rows: &[Row], term: &Term, out: &mut dyn Write) -> std::io::Result<()> {
    use crate::output::color::paint;
    let ok_mark = paint(term, anstyle::AnsiColor::Green.on_default(), "✓");
    let bad_mark = paint(term, anstyle::AnsiColor::Red.on_default(), "X");

    let mut current: Option<&HostKey> = None;
    for row in rows {
        if current != Some(&row.host) {
            if current.is_some() {
                writeln!(out)?;
            }
            writeln!(out, "{} ({})", row.host, row.url)?;
            current = Some(&row.host);
        }
        match &row.outcome {
            Ok(is_admin) => {
                writeln!(
                    out,
                    "  {ok_mark} Logged in to {} account {}{}",
                    row.host,
                    row.login,
                    if *is_admin { " (site administrator)" } else { "" }
                )?;
            }
            Err(e) => {
                writeln!(
                    out,
                    "  {bad_mark} Failed to log in to {}{}",
                    row.host,
                    match row.login.as_str() {
                        "" => String::new(),
                        login => format!(" account {login}"),
                    }
                )?;
                writeln!(out, "  - Reason: {}", render::error_headline(e))?;
            }
        }
        writeln!(out, "  - Active account: {}", row.active && row.active_host)?;
        if let Some(var) = row.chosen_by {
            writeln!(out, "  - Chosen by: ${var}, so commands for {} act as it", row.host)?;
        }
        writeln!(out, "  - Credential store: {}", common::store_label(row.store))?;
        let credential = if row.ssh_key.is_some() { "SSH key recorded" } else { "Token kept" };
        match &row.source {
            Some(s) => writeln!(out, "  - {credential} in: {}", common::source_label(s))?,
            None => writeln!(out, "  - Token kept in: nowhere fjo can find one")?,
        }
        match &row.web {
            Some(WebSession { source, until: Ok(until) }) => writeln!(
                out,
                "  - Web session: {} (for fjo web and fjo project; lapses {until})",
                source.as_ref().map(common::source_label).unwrap_or_default()
            )?,
            Some(WebSession { until: Err(why), .. }) => writeln!(out, "  - Web session: {why}")?,
            // Said explicitly rather than omitted: "no line about it" and "no session" render
            // identically, and only one of them is a fact the reader can act on.
            None => writeln!(
                out,
                "  - Web session: none (run `{}` for fjo project)",
                command(row, "login --with-password")
            )?,
        }
        if let Some(key) = &row.ssh_key {
            writeln!(out, "  - SSH key: {key}; it signs each request, and no token is sent")?;
            continue;
        }
        // Never the token. `fjo auth token` is the way to get the value, and this line says so
        // rather than leaving a reader to look for a flag that does not exist.
        writeln!(out, "  - Token: hidden; use `{}` to print it", command(row, "token"))?;
        if let Some(at) = &row.expires_at {
            writeln!(out, "  - OAuth session: {}", session_line(at, &command(row, "login --web")))?;
        }
        if row.kind == Some("oauth2") {
            // Not "unknown": Forgejo does not implement OAuth2 scopes at all, so an OAuth token
            // can do whatever the user can. Offering `--scopes` here would be advice for a
            // restriction that does not exist, which is worse than saying nothing.
            writeln!(
                out,
                "  - Token scopes: not applicable (Forgejo does not scope OAuth tokens)"
            )?;
        } else if row.scopes.is_empty() {
            writeln!(
                out,
                "  - Token scopes: unknown (Forgejo does not report them; record them with \
                 `{}`)",
                command(row, "login --scopes SCOPES")
            )?;
        } else {
            writeln!(out, "  - Token scopes: {}", row.scopes.join(", "))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a login that signs shown as one with a token to print and scopes.
    #[test]
    fn a_signing_login_is_shown_with_its_key() {
        let mut r = row(true);
        r.kind = Some(common::SIGNED_KIND);
        r.ssh_key = Some("SHA256:abc (ssh-agent)".to_owned());
        r.scopes = Vec::new();
        let json = r.to_json();
        assert_eq!(json["ssh_key"], "SHA256:abc (ssh-agent)");
        assert_eq!(json["credential_kind"], "ssh-signature");
        let mut out = Vec::new();
        write_human(&[r], &Term::piped(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("SSH key: SHA256:abc (ssh-agent)"), "{text}");
        assert!(!text.contains("Token"), "{text}");
    }

    fn row(ok: bool) -> Row {
        Row {
            host: HostKey::parse("git.example.org").unwrap(),
            url: "https://git.example.org".to_owned(),
            login: "perf3ct".to_owned(),
            active: true,
            chosen_by: None,
            active_host: true,
            store: CredentialStore::Keyring,
            source: Some(TokenSource::Keyring { entry: "fjo:perf3ct@git.example.org".to_owned() }),
            scopes: vec!["read:repository".to_owned(), "write:issue".to_owned()],
            kind: Some("pat"),
            expires_at: None,
            ssh_key: None,
            web: None,
            outcome: if ok {
                Ok(false)
            } else {
                Err(Error::new(ErrorKind::TokenRejected {
                    host: "git.example.org".to_owned(),
                    login: Some("perf3ct".to_owned()),
                    settings_url: "https://git.example.org/user/settings/applications".to_owned(),
                }))
            },
        }
    }

    /// The bug this prevents: `auth status` reading an OAuth credential — a document holding
    /// *both* tokens — and letting any part of it reach a row, and from there the output that
    /// people paste into bug reports. The row keeps the expiry and nothing else.
    #[test]
    fn a_status_row_carries_an_expiry_but_never_the_credential() {
        let mut r = row(true);
        r.kind = Some("oauth2");
        r.expires_at = Some("2026-09-18T12:00:00Z".to_owned());
        let json = r.to_json().to_string();
        assert!(json.contains("\"credential_kind\":\"oauth2\""), "{json}");
        assert!(json.contains("2026-09-18T12:00:00Z"), "{json}");
        for forbidden in ["access_token", "refresh_token", "eyJ"] {
            assert!(!json.contains(forbidden), "{forbidden} reached a status row: {json}");
        }
    }

    /// A lapsed session must say so rather than report a negative countdown.
    #[test]
    fn an_expired_session_says_how_to_renew_it() {
        let renew = command(&row(true), "login --web");
        let expired = session_line("2000-01-01T00:00:00Z", &renew);
        assert!(expired.contains("`fjo auth login --web --host git.example.org"), "{expired}");
        assert!(session_line("not a timestamp", &renew).contains("not a timestamp"));
    }

    /// Bug this prevents: "expires in 38018984 minutes". Forgejo's access tokens are hour-long
    /// by default, but the lifetime is an instance setting and the unit has to keep up.
    #[test]
    fn a_long_lived_session_is_not_reported_in_minutes() {
        let far = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * 400)).to_string();
        let line = session_line(&far, &command(&row(true), "login --web"));
        assert!(line.contains("days"), "{line}");
        assert!(!line.contains("minutes"), "{line}");
    }

    /// Forgejo does not implement OAuth2 scopes, so an OAuth row must not offer `--scopes` as a
    /// remedy for a restriction that will never be applied.
    #[test]
    fn an_oauth_row_does_not_suggest_recording_scopes() {
        let mut r = row(true);
        r.kind = Some("oauth2");
        r.scopes.clear();
        let out = rendered(&[r]);
        assert!(out.contains("not applicable"), "{out}");
        assert!(!out.contains("--scopes"), "{out}");
    }

    /// Bug this prevents: the report drawn for the terminal the command runs on into
    /// `--output`'s file, which then holds colour escape codes a program reading it trips on.
    #[test]
    fn a_report_saved_to_a_file_has_no_escape_codes() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("status.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::Local(FIELDS)) else {
            panic!("prepared")
        };
        let colour = Term { color: true, hyperlinks: true, ..Term::tty(100) };
        let mut emit = emit.bind(&colour);
        show(&mut emit, &[row(true), row(false)]).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("Logged in to git.example.org"), "{saved}");
        assert!(!saved.contains('\x1b'), "{saved:?}");
    }

    fn rendered(rows: &[Row]) -> String {
        let mut buf = Vec::new();
        write_human(rows, &Term::tty(100), &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// Bug this prevents: `--json` and the discovery table drifting apart, which shows up as
    /// `--json <name>` rejecting a field the payload actually has (or projecting away one it
    /// does not). It also pins the security property structurally: the emitted object's keys are
    /// exactly the declared ones, and none of them is a token value.
    #[test]
    fn the_json_row_emits_exactly_the_declared_fields() {
        let v = row(true).to_json();
        let keys: Vec<&str> =
            v.as_object().expect("an object").keys().map(String::as_str).collect();
        let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
        for forbidden in ["token", "password", "secret"] {
            assert!(!declared.contains(&forbidden), "{forbidden} must not be selectable");
        }
    }

    /// The whole reason `--show-token` does not exist: this output is what people paste into
    /// issues. `Row` carries no token at all, so the guarantee is structural; what the renderer
    /// still owes the reader is a line saying where the value can be had instead.
    #[test]
    fn status_says_where_a_token_is_and_never_what_it_is() {
        for ok in [true, false] {
            let out = rendered(&[row(ok)]);
            assert!(out.contains("Token: hidden"), "{out}");
            assert!(out.contains("fjo auth token"), "{out}");
            assert!(out.contains("Token kept in: keyring entry"), "{out}");
            assert!(
                out.contains("Web session: none"),
                "a login with no web session must say so rather than omit the line: {out}"
            );
        }
    }

    /// Bug this prevents: a web session in a keyring that did not answer reported as none, with a
    /// login to make as the way out.
    #[test]
    fn a_web_session_a_locked_keyring_may_hold_is_not_none() {
        let why = "not known, since the OS keyring did not answer";
        let mut r = row(true);
        r.web = Some(WebSession { source: None, until: Err(why.to_owned()) });
        assert_eq!(r.to_json()["web_session"]["error"], why);
        let out = rendered(&[r]);
        assert!(out.contains(&format!("Web session: {why}\n")), "{out}");
    }

    /// Bug this prevents: reporting a failure as though nothing were wrong. The reason line has
    /// to come from the taxonomy so the server's own message survives.
    #[test]
    fn a_failing_host_says_why() {
        let out = rendered(&[row(false)]);
        assert!(out.contains("Failed to log in"), "{out}");
        assert!(out.contains("refused your token (HTTP 401)"), "{out}");
    }

    #[test]
    fn a_working_host_reports_the_store_and_the_scopes() {
        let out = rendered(&[row(true)]);
        assert!(out.contains("Logged in to git.example.org account perf3ct"), "{out}");
        assert!(out.contains("operating system keyring"), "{out}");
        assert!(out.contains("read:repository, write:issue"), "{out}");
    }

    /// Bug this prevents: an unknown scope list rendering as an empty field, which reads as "this
    /// token has no scopes" — a very different and alarming claim.
    #[test]
    fn unknown_scopes_say_unknown_rather_than_nothing() {
        let mut r = row(true);
        r.scopes.clear();
        let out = rendered(&[r]);
        assert!(out.contains("Token scopes: unknown"), "{out}");
    }
}
