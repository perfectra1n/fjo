//! "Does this login work?", asked once: the requests `fjo auth status` makes for every saved
//! login and `fjo doctor` makes for the selected one, so the two can never answer differently.

use std::time::{Duration, Instant};

use forgejo_core::error::Result;
use forgejo_core::http::Client;

/// What `GET /user` said about the account a client authenticates as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    /// The account's login, as the server spells it.
    pub login: String,
    /// Whether it is a site administrator.
    pub is_admin: bool,
}

/// `GET /user`, which is the only honest test of a credential.
pub async fn account(client: &Client) -> Result<Probed> {
    let user = super::common::whoami(client).await?;
    Ok(Probed { login: user.login, is_admin: user.is_admin })
}

/// What `GET /version` said, and how long it took to say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The server's version string as sent (`17.0.3+gitea-1.22.0`).
    pub version: String,
    pub latency: Duration,
}

/// `GET /version`: whether the instance answers at all, and as what.
pub async fn instance(client: &Client) -> Result<Instance> {
    let started = Instant::now();
    let version = forgejo_client::ops::Misc::new(client).get_version().await?.version;
    Ok(Instance { version, latency: started.elapsed() })
}
