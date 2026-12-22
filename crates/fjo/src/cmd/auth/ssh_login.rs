//! `fjo auth login --ssh-key FILE | --ssh-agent-key [FINGERPRINT]`: a login that signs its API
//! requests with an SSH key instead of sending a token. See [`forgejo_core::http::sign`].
//!
//! The signer is made first, so an unreadable key, one of a type Forgejo does not verify, or no
//! agent is reported before any request. Then a signed `GET /user` says whose the key is: Forgejo
//! goes on as nobody when it does not accept a signature, so nothing less proves anything. Only
//! then is the login stored: where the key is and its fingerprint, in the slot a token would have.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use forgejo_core::config::{EnvSecrets, Grant, HostEntry, HostKey, SignerKey, StoredSigner};
use forgejo_core::error::{Error, ErrorKind, Proof, Result, SignFailure};
use forgejo_core::http::sign::key::LoadError;
use forgejo_core::http::sign::{AgentSigner, FileSigner, KeyId, SshSigner};
use forgejo_core::http::{Auth, Credentials as HttpCredentials};

use super::common::{self, Setup};
use super::login::{Args, Target, say_whose};
use crate::args::Refusal;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;

/// `--ssh-agent-key`'s value: none (the agent's only usable key), or a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentChoice {
    Only,
    Fingerprint(KeyId),
}

impl FromStr for AgentChoice {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.is_empty() {
            return Ok(Self::Only);
        }
        KeyId::parse(s).map(Self::Fingerprint).map_err(|e| Refusal::new(e.to_string()))
    }
}

/// The key the login signs with.
pub(super) enum KeyChoice {
    File(PathBuf),
    Agent(AgentChoice),
}

impl KeyChoice {
    pub(super) fn from_args(args: &Args) -> Option<Self> {
        match (&args.ssh_key, &args.ssh_agent_key) {
            (Some(path), _) => Some(Self::File(path.clone())),
            (None, Some(choice)) => Some(Self::Agent(choice.clone())),
            (None, None) => None,
        }
    }

    /// The signer for `target`'s instance, and where its key is, for later runs.
    fn signer(self, target: &Target) -> Result<(Arc<dyn SshSigner>, SignerKey)> {
        let fail = |key: String, failure: SignFailure| {
            Error::new(ErrorKind::SshSigning { host: target.key.to_string(), key, failure })
        };
        match self {
            Self::File(path) => {
                let path = absolute(&path)?;
                let signer = FileSigner::load(&path, || common::key_passphrase(target.interactive))
                    .map_err(|e| match e {
                        LoadError::Key(f) => fail(path.display().to_string(), f),
                        LoadError::Other(e) => e,
                    })?;
                Ok((Arc::new(signer), SignerKey::File { path }))
            }
            Self::Agent(choice) => {
                let want = match &choice {
                    AgentChoice::Only => None,
                    AgentChoice::Fingerprint(id) => Some(id),
                };
                let signer = AgentSigner::connect(common::env(), want, target.key.as_str())
                    .map_err(|f| {
                        fail(want.map_or_else(|| "ssh-agent".to_owned(), ToString::to_string), f)
                    })?;
                Ok((Arc::new(signer), SignerKey::Agent))
            }
        }
    }
}

pub(super) fn run(
    globals: &GlobalOpts,
    args: &Args,
    mut setup: Setup,
    mut target: Target,
    choice: KeyChoice,
) -> Result<()> {
    let exposed = "each signed request, and use its signature for a few seconds on any instance \
                   that has the key";
    let (signer, at) = target.before_sending(&mut setup, exposed, |t| choice.signer(t))?;
    let key = &target.key;
    let stored = StoredSigner { key: at, key_id: signer.key_id().clone() };

    crate::runtime::block_on(async move {
        let entry = HostEntry::from_input(&target.url)?;
        let client = crate::runtime::client_builder(
            &setup.hosts,
            &entry.url,
            HttpCredentials::new(Auth::Signed(signer)),
            &target.connection,
        )
        .build()?;
        let me = common::whoami(&client).await?;
        say_whose(globals.login.as_deref(), &me.login, key, Proof::SshKey);

        let mut creds =
            setup.credentials(key, EnvSecrets::default()).insecure_storage(args.insecure_storage);
        let grant = Grant { scopes: Vec::new(), kind: Some(common::SIGNED_KIND) };
        let doc = stored.to_json()?;
        setup.hosts.logged_in(key, &me.login);
        let source = creds.store(&mut setup.hosts, key, &me.login, &doc.into(), grant)?;
        setup.hosts.set_active(key)?;
        setup.hosts.select_login(key, &me.login)?;
        setup.hosts.save_if_dirty()?;
        for kind in creds.take_warnings() {
            common::warn(&Error::new(kind));
        }

        let mut out = Emit::plain(globals);
        out.line(&format!("Logged in to {key} as {}", me.login))?;
        out.line(&format!("Signing with {} ({})", stored.key_id, stored.describe()))?;
        out.line(&format!("Login recorded in {}", common::stored_in(&source)))?;
        let Reuse { shared, unread } = also_signs_for(&mut setup, key, &stored.key_id);
        support::warn(&if shared.is_empty() {
            format!(
                "note: use a key that is only on {key}: a server you log in to with a key can use \
                 its signatures on any other instance that has the key, as you, or as anyone where \
                 you are a site administrator"
            )
        } else {
            format!(
                "warning: this key also signs for {}: each of these servers can use a signature \
                 it is sent on the others, as you, or as anyone where you are a site \
                 administrator; use a key of its own for each",
                shared.join(", ")
            )
        });
        if !unread.is_empty() {
            support::warn(&format!(
                "warning: the login on {} signs with an SSH key too, and which one could not be \
                 read; it must not be this one",
                unread.join(", ")
            ));
        }
        Ok(())
    })
}

/// The other hosts with a login that signs with an SSH key.
#[derive(Default)]
struct Reuse {
    /// With the same key.
    shared: Vec<String>,
    /// With one that cannot be read, in a locked keyring for example.
    unread: Vec<String>,
}

/// The other hosts with a login that signs with the key `id`, by what is stored for them.
fn also_signs_for(setup: &mut Setup, key: &HostKey, id: &KeyId) -> Reuse {
    let signing: Vec<(HostKey, String)> = setup
        .hosts
        .keys()
        .iter()
        .filter(|host| *host != key)
        .filter_map(|host| setup.hosts.get(host))
        .flat_map(|entry| entry.logins.iter().map(|login| (entry.name.clone(), login)))
        .filter(|(_, login)| login.kind.as_deref() == Some(common::SIGNED_KIND))
        .map(|(host, login)| (host, login.user.clone()))
        .collect();
    let mut reuse = Reuse::default();
    for (host, login) in signing {
        let stored =
            setup.credentials(&host, EnvSecrets::default()).token(&mut setup.hosts, &host, &login);
        let signer = stored.ok().flatten().and_then(|t| StoredSigner::parse(t.expose()));
        let hosts = match signer {
            None => &mut reuse.unread,
            Some(s) if s.key_id == *id => &mut reuse.shared,
            Some(_) => continue,
        };
        let host = host.to_string();
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    reuse
}

/// A path as typed, against the shell's directory (not `--cwd`), absolute for later runs.
fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::env::current_dir()?.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_agent_choice_is_the_only_key_and_a_value_must_be_a_fingerprint() {
        assert_eq!("".parse::<AgentChoice>().unwrap(), AgentChoice::Only);
        let Ok(AgentChoice::Fingerprint(id)) = "SHA256:abc".parse() else { panic!("one key") };
        assert_eq!(id.as_str(), "SHA256:abc");
        let e = "id_rsa".parse::<AgentChoice>().unwrap_err().to_string();
        assert!(e.contains("ssh-add -l"), "{e}");
    }
}
