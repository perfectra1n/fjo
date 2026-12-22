//! Renewing an OAuth session before a command uses it.
//!
//! # Why this runs on its own thread
//!
//! [`Runtime::new`](crate::runtime::Runtime::new) is called from **both** sides of
//! [`block_on`](crate::runtime::block_on): from inside an async body in most commands, and
//! synchronously from `raw.rs`'s `best_effort_slug` and `nodeinfo.rs`'s `connect`. Building a
//! tokio runtime inside another one panics, so a refresh cannot simply `block_on`, and making
//! `Runtime::new` async would put `.await` in about forty files and still leave those two
//! synchronous callers to restructure.
//!
//! A fresh thread carries no tokio thread-local, so it is correct from either side. This is the
//! same shape, and the same reasoning, as `forgejo_core::config::secrets`'s keyring timeout.
//!
//! # When the instance moved to `https`
//!
//! A session keeps the address it was renewed at. One made over `http` is renewed, and from then on
//! kept, at the same path of the instance's `https` address: the refresh token goes to the instance
//! it came from, and no longer unencrypted. Here and not at a login, so that every login of a host
//! is covered, and a host whose `url` was edited too.
//!
//! # When the new session cannot be saved
//!
//! It is saved before it is used, so that a command stopped partway loses nothing. If that fails
//! (`hosts.toml` can be a link to a file a secrets manager renders), it is used all the same, for
//! this command, with a warning. Forgejo has made the new refresh token by then, and with
//! `INVALIDATE_REFRESH_TOKENS` ended the old one: going on with the old session would save nothing
//! and fail a command that has what it needs.

use std::time::Duration;

use forgejo_core::config::{Credentials, Grant, HostKey, Hosts};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::{Connection, Credentials as HttpCredentials};
use forgejo_core::oauth::{self, StoredOauth};

/// How long before expiry a session is renewed.
///
/// Five minutes, not thirty seconds. It costs 8% of an hour-long token and buys immunity to
/// clock drift between this machine and the server, plus the whole duration of whatever command
/// is about to run — a release upload can outlast a token that looked comfortable at the start.
pub const SKEW: Duration = Duration::from_secs(300);

/// Refresh `stored`, persist the result, and hand back the renewed session, with the reason if it
/// was not saved.
///
/// Synchronous. See the module comment for why it is a thread rather than a `block_on`.
pub fn refresh_blocking(
    stored: &StoredOauth,
    hosts: &mut Hosts,
    host: &HostKey,
    login: &str,
    creds: &mut Credentials<'_>,
    base_url: &str,
    conn: &Connection,
) -> Result<(StoredOauth, Option<Error>)> {
    let token_endpoint = stored.token_endpoint.clone();
    let client_id = stored.client_id.clone();
    let refresh_token = stored.refresh_token.clone();
    let base_url = base_url.to_owned();
    let known = &*hosts;

    let (tokens, token_endpoint) = std::thread::scope(|s| {
        s.spawn(move || {
            // Credential upkeep, sent even under `--dry-run`: the dry run's own reads need a
            // live token, and any read-only command would refresh it just the same.
            let client = crate::runtime::upkeep_client_builder(
                known,
                &base_url,
                HttpCredentials::default(),
                conn,
            )
            .build()?;
            let endpoint = client.endpoint_now(&token_endpoint);
            let asked = oauth::refresh(&client, &endpoint, &client_id, &refresh_token);
            Ok((crate::runtime::block_on_value(asked)?, endpoint))
        })
        .join()
        // A panic in that thread is our bug, and the join error carries nothing useful. Report
        // it as a refresh failure so the caller's warn-and-continue path handles it.
        .unwrap_or_else(|_| {
            Err(Error::new(forgejo_core::ErrorKind::OauthRefreshFailed {
                host: host.to_string(),
                login: login.to_owned(),
                reason: Some("the refresh thread did not finish".to_owned()),
            }))
        })
    })?;

    let fresh = StoredOauth::from_response(
        &tokens,
        &stored.client_id,
        &token_endpoint,
        jiff::Timestamp::now(),
    );
    let doc = fresh.to_json()?;
    let saved = creds.store(hosts, host, login, &doc, Grant::OAUTH2);
    let unsaved = saved.err().map(|e| {
        let login = Command::new("auth login").with_host(host.as_str());
        e.with_hint(format!(
            "the renewed session is used for this command alone; if a later one is refused, log \
             in again (`{login}`)"
        ))
    });
    Ok((fresh, unsaved))
}
