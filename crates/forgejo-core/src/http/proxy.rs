//! Keeping an instance's own TLS settings from a proxy.
//!
//! A proxy addressed as `https://…` is reached over a TLS connection of its own, and reqwest has
//! one TLS configuration for both: the instance's `ca_file` would vouch for the proxy, its client
//! certificate would be offered to it, and `insecure` would leave it unchecked. Those are the
//! instance's alone, so such a request is refused before anything is sent. A proxy addressed as
//! `http://…` has no TLS of its own, and is not affected.

use std::sync::Arc;

use hyper_util::client::proxy::matcher::Matcher;
use reqwest::Url;

use super::connection::{Connection, InsecureSource, TlsPolicy};
use super::redact;
use crate::config::InstanceKey;
use crate::error::{Result, usage};

/// The proxies in effect, for a connection with TLS settings of the instance's own.
#[derive(Clone)]
pub(crate) struct ProxyGuard {
    /// Read as reqwest reads it: the environment, then the system's settings.
    proxies: Arc<Matcher>,
    settings: Vec<InstanceKey>,
}

impl ProxyGuard {
    /// `None` when `connection` has nothing to keep from a proxy. `--insecure-skip-tls-verify`
    /// is no setting of the instance's: it was given for this command, and says it covers the
    /// proxy.
    pub(crate) fn of(connection: &Connection) -> Option<Self> {
        let insecure = matches!(
            connection.tls(),
            TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { .. })
        );
        let settings: Vec<InstanceKey> = [
            (InstanceKey::CaFile, connection.has_roots()),
            (InstanceKey::ClientCert, connection.has_identity()),
            (InstanceKey::Insecure, insecure),
        ]
        .into_iter()
        .filter_map(|(key, set)| set.then_some(key))
        .collect();
        (!settings.is_empty()).then(|| Self { proxies: Arc::new(Matcher::from_system()), settings })
    }

    /// An error when a request to `url` would go through a proxy reached over TLS.
    ///
    /// `url` is the one sent, and is read as reqwest reads it for its own proxies. One it could
    /// not read would not be sent either, so it is refused rather than let past unjudged.
    pub(crate) fn check(&self, url: &Url) -> Result<()> {
        let uri = url.as_str().parse::<http::Uri>().map_err(|e| {
            usage(format!("{} cannot be requested: {e}", redact::url(url.as_str()))).unsent()
        })?;
        let Some(via) = self.proxies.intercept(&uri) else { return Ok(()) };
        if via.uri().scheme_str() != Some("https") {
            return Ok(());
        }
        // Host and port alone: a proxy's address can hold its password.
        let address = |uri: &http::Uri| match (uri.host(), uri.port_u16()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (host, _) => host.unwrap_or_default().to_owned(),
        };
        let (host, proxy) = (address(&uri), address(via.uri()));
        let settings: Vec<&str> = self.settings.iter().map(|k| k.as_str()).collect();
        Err(usage(format!(
            "{host} has {} set, which would also apply to the proxy https://{proxy}: fjo has one \
             TLS configuration for both. Reach the proxy by an http:// address, or list the \
             host in NO_PROXY to go without it",
            settings.join(" and "),
        ))
        .unsent())
    }
}
