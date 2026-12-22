//! The credential-store document for a login that signs its requests with an SSH key.
//!
//! It sits in the login's API slot, where a token would, and is told apart the way
//! [`crate::oauth::StoredOauth`] is: a JSON object with a `kind`, which no token ever parses as.
//! fjo 0.3.5 and older know no such document: one that shares the store sends it to the login's own
//! host as a token, or gives it to git as the password, and is refused there. That gives nothing
//! away, since nothing in it is secret: a key file's path, or the fact that ssh-agent holds the key, and
//! the key's fingerprint.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::Env;
use crate::error::{Error, ErrorKind, Result, SignFailure, local_failure};
use crate::http::sign::{AgentSigner, FileSigner, KeyId, SshSigner, UnusableKey, key::LoadError};

const KIND: &str = "ssh-signature";
const VERSION: u32 = 1;

/// Where the signing key lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignerKey {
    /// An OpenSSH ed25519 key file, read (and, when encrypted, unlocked) each run.
    File { path: PathBuf },
    /// A key held by ssh-agent, found again by its fingerprint.
    Agent,
}

/// A login that signs its requests with an SSH key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSigner {
    pub key: SignerKey,
    pub key_id: KeyId,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    v: u32,
    kind: String,
    key: SignerKey,
    key_id: KeyId,
}

impl StoredSigner {
    /// The document, or `None` for anything else (a token, an OAuth session).
    pub fn parse(raw: &str) -> Option<Self> {
        if !raw.trim_start().starts_with('{') {
            return None;
        }
        let w: Wire = serde_json::from_str(raw).ok()?;
        (w.v == VERSION && w.kind == KIND).then_some(Self { key: w.key, key_id: w.key_id })
    }

    pub fn to_json(&self) -> Result<String> {
        let w = Wire {
            v: VERSION,
            kind: KIND.to_owned(),
            key: self.key.clone(),
            key_id: self.key_id.clone(),
        };
        serde_json::to_string(&w).map_err(|e| local_failure("cannot record the SSH signer", e))
    }

    /// How the key is named in messages: its file, or ssh-agent.
    pub fn describe(&self) -> String {
        match &self.key {
            SignerKey::File { path } => path.display().to_string(),
            SignerKey::Agent => "ssh-agent".to_owned(),
        }
    }

    /// The signer, for `host`. A key file is read now; `passphrase` is asked only when it is
    /// encrypted (`Ok(None)` means nobody can be asked). An agent key is found by fingerprint.
    pub fn signer(
        &self,
        host: &str,
        env: &dyn Env,
        passphrase: impl FnOnce() -> Result<Option<secrecy::SecretString>>,
    ) -> Result<Arc<dyn SshSigner>> {
        let fail = |failure: SignFailure| {
            Error::new(ErrorKind::SshSigning {
                host: host.to_owned(),
                key: match &self.key {
                    SignerKey::File { path } => path.display().to_string(),
                    SignerKey::Agent => self.key_id.to_string(),
                },
                failure,
            })
        };
        match &self.key {
            SignerKey::File { path } => match FileSigner::load(path, passphrase) {
                Ok(s) if s.key_id() == &self.key_id => Ok(Arc::new(s)),
                Ok(_) => Err(fail(SignFailure::Unreadable(format!(
                    "the key in it is no longer {}; log in again",
                    self.key_id
                )))),
                Err(LoadError::Key(f)) => Err(fail(f)),
                Err(LoadError::Other(e)) => Err(e),
            },
            SignerKey::Agent => AgentSigner::connect(env, Some(&self.key_id), host)
                .map(|s| Arc::new(s) as Arc<dyn SshSigner>)
                .map_err(fail),
        }
    }
}

impl StoredSigner {
    /// [`Self::signer`], or one that fails each request with why the key cannot be used: for a
    /// command that may not ask the API anything.
    pub fn signer_for_requests(
        &self,
        host: &str,
        env: &dyn Env,
        passphrase: impl FnOnce() -> Result<Option<secrecy::SecretString>>,
    ) -> Result<Arc<dyn SshSigner>> {
        self.signer(host, env, passphrase).or_else(|e| match e.kind() {
            ErrorKind::SshSigning { host, key, failure } => Ok(Arc::new(UnusableKey {
                key_id: self.key_id.clone(),
                host: host.clone(),
                key: key.clone(),
                failure: failure.clone(),
            })
                as Arc<dyn SshSigner>),
            _ => Err(e),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a login whose key is gone reading as nobody, so a listing comes back
    /// with less in it and exit 0.
    #[test]
    fn a_key_that_cannot_be_used_fails_what_it_would_sign() {
        let gone =
            StoredSigner { key: SignerKey::File { path: "/nonexistent/id".into() }, ..agent() };
        let env = crate::config::MapEnv::new();
        for (stored, why) in [(gone, "/nonexistent/id"), (agent(), "SHA256:abc")] {
            let s = stored.signer_for_requests("h", &env, || Ok(None)).unwrap();
            let e = s.sign(b"x").unwrap_err();
            assert!(matches!(e.kind(), ErrorKind::SshSigning { key, .. } if key == why), "{e:?}");
        }
    }

    fn agent() -> StoredSigner {
        StoredSigner { key: SignerKey::Agent, key_id: KeyId::parse("SHA256:abc").unwrap() }
    }

    #[test]
    fn a_signer_document_round_trips() {
        let file = StoredSigner {
            key: SignerKey::File { path: "/home/u/.ssh/id_ed25519".into() },
            key_id: KeyId::parse("SHA256:abc").unwrap(),
        };
        for s in [agent(), file] {
            assert_eq!(StoredSigner::parse(&s.to_json().unwrap()), Some(s));
        }
    }

    /// Bug this prevents: a token, or an OAuth session, read as a signer (or the reverse), so
    /// a login authenticates the wrong way.
    #[test]
    fn a_signer_document_is_never_parsed_as_oauth_or_pat() {
        let doc = agent().to_json().unwrap();
        assert!(crate::oauth::StoredOauth::parse(&doc).is_none());
        assert!(StoredSigner::parse("abcdef0123456789abcdef0123456789abcdef01").is_none());
        assert!(StoredSigner::parse(r#"{"v":1,"kind":"oauth2"}"#).is_none());
    }
}
