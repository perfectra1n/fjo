//! A signer over an OpenSSH private key file: ed25519 only, encrypted or not.
//!
//! RSA keys sign through ssh-agent instead ([`super::AgentSigner`]): signing RSA from a file
//! would need the `rsa` crate, whose unfixed timing advisory (RUSTSEC-2023-0071) this project
//! refuses. ECDSA, DSA and security-key types are refused because Forgejo does not verify them.

use std::path::Path;

use secrecy::{ExposeSecret, SecretString};
use ssh_key::private::Ed25519Keypair;
use ssh_key::{Algorithm, PrivateKey, PublicKey};
use zeroize::Zeroizing;

use super::{KeyId, SshSigner};
use crate::error::{Result, SignFailure, local_failure};

/// An ed25519 key read from a file, held in memory for the life of the process.
pub struct FileSigner {
    keypair: Ed25519Keypair,
    public: PublicKey,
    id: KeyId,
}

impl std::fmt::Debug for FileSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FileSigner({})", self.id)
    }
}

impl FileSigner {
    /// Read `path`. `passphrase` is asked only for an encrypted key; `Ok(None)` from it means
    /// nobody can be asked.
    pub fn load(
        path: &Path,
        passphrase: impl FnOnce() -> Result<Option<SecretString>>,
    ) -> std::result::Result<Self, LoadError> {
        // Wiped when read: an unencrypted key is the private key itself.
        let text = std::fs::read(path)
            .map(Zeroizing::new)
            .map_err(|e| SignFailure::Unreadable(format!("cannot read it: {e}")))?;
        let key = PrivateKey::from_openssh(&text).map_err(|e| {
            SignFailure::Unreadable(format!("it is not an OpenSSH private key: {e}"))
        })?;
        refuse_unsupported(&key.algorithm())?;
        let key = if key.is_encrypted() {
            let Some(secret) = passphrase().map_err(LoadError::Other)? else {
                return Err(SignFailure::EncryptedKeyNoPrompt.into());
            };
            key.decrypt(secret.expose_secret().as_bytes())
                .map_err(|_| SignFailure::Unreadable("the passphrase is wrong".to_owned()))?
        } else {
            key
        };
        let keypair =
            key.key_data().ed25519().cloned().ok_or_else(|| {
                SignFailure::UnsupportedKeyType(key.algorithm().as_str().to_owned())
            })?;
        Ok(Self::from_keypair(keypair))
    }

    pub(crate) fn from_keypair(keypair: Ed25519Keypair) -> Self {
        let public = PublicKey::from(ssh_key::public::KeyData::Ed25519(keypair.public));
        let id = KeyId::of(&public);
        Self { keypair, public, id }
    }

    /// The public half: what is on the account.
    pub fn public(&self) -> &PublicKey {
        &self.public
    }
}

/// Why a key file could not become a signer.
#[derive(Debug)]
pub enum LoadError {
    /// Something about the key itself.
    Key(SignFailure),
    /// The passphrase prompt failed.
    Other(crate::error::Error),
}

impl From<SignFailure> for LoadError {
    fn from(f: SignFailure) -> Self {
        Self::Key(f)
    }
}

/// Refuse a key type Forgejo cannot verify, or one only ssh-agent can sign with here.
pub(crate) fn refuse_unsupported(algorithm: &Algorithm) -> std::result::Result<(), SignFailure> {
    match algorithm {
        Algorithm::Ed25519 => Ok(()),
        Algorithm::Rsa { .. } => Err(SignFailure::RsaFile),
        other => Err(SignFailure::UnsupportedKeyType(other.as_str().to_owned())),
    }
}

impl SshSigner for FileSigner {
    fn key_id(&self) -> &KeyId {
        &self.id
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let sig: ssh_key::Signature = signature::Signer::try_sign(&self.keypair, data)
            .map_err(|e| local_failure("could not sign the request with the SSH key", e))?;
        Ok(sig.as_bytes().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, name: &str, key: &PrivateKey) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, key.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();
        path
    }

    fn ed25519() -> PrivateKey {
        PrivateKey::from(Ed25519Keypair::from_seed(&[3u8; 32]))
    }

    #[test]
    fn an_unencrypted_ed25519_key_loads_and_names_its_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "id", &ed25519());
        let s = FileSigner::load(&path, || panic!("not encrypted: no passphrase")).unwrap();
        assert!(s.key_id().as_str().starts_with("SHA256:"));
        assert_eq!(s.key_id(), &KeyId::of(ed25519().public_key()));
        assert_eq!(s.sign(b"x").unwrap().len(), 64);
    }

    /// `tests/fixtures/ssh/encrypted_ed25519`: made with `ssh-keygen -t ed25519 -N pw`, a test
    /// key that protects nothing.
    #[test]
    fn an_encrypted_key_asks_once_and_refuses_without_a_prompt() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ssh/encrypted_ed25519");
        assert!(matches!(
            FileSigner::load(&path, || Ok(None)),
            Err(LoadError::Key(SignFailure::EncryptedKeyNoPrompt))
        ));
        assert!(matches!(
            FileSigner::load(&path, || Ok(Some("nope".into()))),
            Err(LoadError::Key(SignFailure::Unreadable(_)))
        ));
        assert!(FileSigner::load(&path, || Ok(Some("pw".into()))).is_ok());
    }

    #[test]
    fn ecdsa_and_file_rsa_keys_are_refused_with_the_agent_hint() {
        assert!(matches!(
            refuse_unsupported(&Algorithm::Rsa { hash: None }),
            Err(SignFailure::RsaFile)
        ));
        let ecdsa = Algorithm::Ecdsa { curve: ssh_key::EcdsaCurve::NistP256 };
        match refuse_unsupported(&ecdsa) {
            Err(SignFailure::UnsupportedKeyType(t)) => assert!(t.contains("ecdsa"), "{t}"),
            other => panic!("{other:?}"),
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("junk"), "not a key").unwrap();
        assert!(matches!(
            FileSigner::load(&dir.path().join("junk"), || Ok(None)),
            Err(LoadError::Key(SignFailure::Unreadable(_)))
        ));
    }
}
