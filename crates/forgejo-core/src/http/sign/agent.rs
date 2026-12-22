//! A signer that asks ssh-agent: the way an RSA key, or any key whose private half should never
//! be read by fjo, signs requests.
//!
//! Only the two messages it needs from the agent protocol (draft-miller-ssh-agent):
//! `REQUEST_IDENTITIES` (11) answered by `IDENTITIES_ANSWER` (12), and `SIGN_REQUEST` (13)
//! answered by `SIGN_RESPONSE` (14), with the `SSH_AGENT_RSA_SHA2_512` flag (4) for an RSA key so
//! the agent signs with SHA-512 rather than SHA-1. Each frame is a big-endian `u32` length, a
//! type byte, then the payload; strings inside are `u32` length then bytes. Unix only: the agent
//! is reached over `SSH_AUTH_SOCK`.

use std::path::PathBuf;

use ssh_key::{Algorithm, PublicKey};

use super::{KeyId, SshSigner};
use crate::config::Env;
use crate::error::{Error, ErrorKind, Result, SignFailure};

const REQUEST_IDENTITIES: u8 = 11;
const IDENTITIES_ANSWER: u8 = 12;
const SIGN_REQUEST: u8 = 13;
const SIGN_RESPONSE: u8 = 14;
const RSA_SHA2_512: u32 = 4;

/// How long the agent may take to answer, before fjo gives up on it rather than hang every
/// command: long enough for a key added with `ssh-add -c` to be confirmed, short enough that a
/// wedged or forwarded-and-gone agent is an error, not a stall.
#[cfg(unix)]
const AGENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The signatures Forgejo verifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigAlgorithm {
    Ed25519,
    /// RSA PKCS#1 v1.5 over SHA-512, which ssh-agent makes as `rsa-sha2-512`.
    RsaSha512,
}

/// A key held by ssh-agent.
#[derive(Debug)]
pub struct AgentSigner {
    socket: PathBuf,
    blob: Vec<u8>,
    id: KeyId,
    algorithm: SigAlgorithm,
    /// The instance the signatures are for, named in a signing failure.
    host: String,
}

impl AgentSigner {
    /// Connect to the agent at `$SSH_AUTH_SOCK` and pick the key `fingerprint` names, or the
    /// only usable one (ed25519 or RSA) when it names none. A named key of a type Forgejo cannot
    /// verify is reported as such, not as missing. `host` is the instance, for later errors.
    ///
    /// Where fjo cannot speak to an agent at all (not unix), that is the answer, whatever
    /// `SSH_AUTH_SOCK` holds: never "start ssh-agent", which would not help.
    pub fn connect(
        env: &dyn Env,
        fingerprint: Option<&KeyId>,
        host: &str,
    ) -> std::result::Result<Self, SignFailure> {
        if cfg!(not(unix)) {
            return Err(SignFailure::AgentUnsupported);
        }
        let socket =
            env.get_os("SSH_AUTH_SOCK").map(PathBuf::from).ok_or(SignFailure::AgentUnavailable)?;
        let keys = identities(&socket)?;
        let mut usable: Vec<(Vec<u8>, KeyId, SigAlgorithm)> = Vec::new();
        for blob in keys {
            let Ok(public) = PublicKey::from_bytes(&blob) else { continue };
            let id = KeyId::of(&public);
            let algorithm = match public.algorithm() {
                Algorithm::Ed25519 => SigAlgorithm::Ed25519,
                Algorithm::Rsa { .. } => SigAlgorithm::RsaSha512,
                other => {
                    if fingerprint == Some(&id) {
                        return Err(SignFailure::UnsupportedKeyType(other.as_str().to_owned()));
                    }
                    continue;
                }
            };
            usable.push((blob, id, algorithm));
        }
        let chosen = match fingerprint {
            Some(want) => usable.into_iter().find(|(_, id, _)| id == want),
            None => match usable.len() {
                1 => usable.into_iter().next(),
                0 => None,
                _ => {
                    let ids = usable.iter().map(|(_, id, _)| id.to_string()).collect();
                    return Err(SignFailure::AgentKeyAmbiguous(ids));
                }
            },
        };
        let (blob, id, algorithm) = chosen.ok_or(SignFailure::KeyNotInAgent)?;
        Ok(Self { socket, blob, id, algorithm, host: host.to_owned() })
    }
}

impl SshSigner for AgentSigner {
    fn key_id(&self) -> &KeyId {
        &self.id
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let flags = match self.algorithm {
            SigAlgorithm::RsaSha512 => RSA_SHA2_512,
            SigAlgorithm::Ed25519 => 0,
        };
        let mut payload = Vec::new();
        put_string(&mut payload, &self.blob);
        put_string(&mut payload, data);
        payload.extend_from_slice(&flags.to_be_bytes());
        let failed = |failure: SignFailure| {
            Error::new(ErrorKind::SshSigning {
                host: self.host.clone(),
                key: self.id.to_string(),
                failure,
            })
        };
        let reply = exchange(&self.socket, SIGN_REQUEST, &payload).map_err(failed)?;
        let (kind, body) = reply.split_first().ok_or_else(|| failed(SignFailure::AgentRefused))?;
        if *kind != SIGN_RESPONSE {
            return Err(failed(SignFailure::AgentRefused));
        }
        // string signature = string format, string blob.
        let mut rest = body;
        let wrapped = take_string(&mut rest).ok_or_else(|| failed(SignFailure::AgentRefused))?;
        let mut inner = wrapped;
        let format = take_string(&mut inner).ok_or_else(|| failed(SignFailure::AgentRefused))?;
        // An agent that ignores the SHA-512 flag signs RSA with SHA-1 (`ssh-rsa`), which the
        // signature header does not claim and Forgejo would reject; refuse rather than send it.
        let wanted: &[u8] = match self.algorithm {
            SigAlgorithm::RsaSha512 => b"rsa-sha2-512",
            SigAlgorithm::Ed25519 => b"ssh-ed25519",
        };
        if format != wanted {
            return Err(failed(match self.algorithm {
                SigAlgorithm::RsaSha512 => SignFailure::AgentNoRsaSha512,
                SigAlgorithm::Ed25519 => SignFailure::AgentRefused,
            }));
        }
        let raw = take_string(&mut inner).ok_or_else(|| failed(SignFailure::AgentRefused))?;
        Ok(raw.to_vec())
    }
}

/// The key blobs the agent holds.
fn identities(socket: &std::path::Path) -> std::result::Result<Vec<Vec<u8>>, SignFailure> {
    let reply = exchange(socket, REQUEST_IDENTITIES, &[])?;
    let (kind, mut rest) = reply.split_first().ok_or(SignFailure::AgentRefused)?;
    if *kind != IDENTITIES_ANSWER {
        return Err(SignFailure::AgentRefused);
    }
    let count = take_u32(&mut rest).ok_or(SignFailure::AgentRefused)?;
    let mut keys = Vec::new();
    for _ in 0..count {
        let blob = take_string(&mut rest).ok_or(SignFailure::AgentRefused)?;
        let _comment = take_string(&mut rest).ok_or(SignFailure::AgentRefused)?;
        keys.push(blob.to_vec());
    }
    Ok(keys)
}

/// Send one message and read the reply's type byte and payload.
#[cfg(unix)]
fn exchange(
    socket: &std::path::Path,
    kind: u8,
    payload: &[u8],
) -> std::result::Result<Vec<u8>, SignFailure> {
    exchange_within(socket, kind, payload, AGENT_TIMEOUT)
}

/// [`exchange`], giving the agent `timeout` for each read and write.
#[cfg(unix)]
fn exchange_within(
    socket: &std::path::Path,
    kind: u8,
    payload: &[u8],
    timeout: std::time::Duration,
) -> std::result::Result<Vec<u8>, SignFailure> {
    use std::io::{Read, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|_| SignFailure::AgentUnavailable)?;
    stream.set_read_timeout(Some(timeout)).map_err(|_| SignFailure::AgentUnavailable)?;
    stream.set_write_timeout(Some(timeout)).map_err(|_| SignFailure::AgentUnavailable)?;
    let len = u32::try_from(payload.len() + 1).map_err(|_| SignFailure::AgentRefused)?;
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    stream.write_all(&frame).map_err(|_| SignFailure::AgentUnavailable)?;
    // A read the timeout cut short is an agent that did not answer, not one that refused.
    let unanswered = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => SignFailure::AgentNoAnswer,
        _ => SignFailure::AgentRefused,
    };
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).map_err(unanswered)?;
    let len = usize::try_from(u32::from_be_bytes(len)).map_err(|_| SignFailure::AgentRefused)?;
    if len > 256 * 1024 {
        return Err(SignFailure::AgentRefused);
    }
    let mut reply = vec![0u8; len];
    stream.read_exact(&mut reply).map_err(unanswered)?;
    Ok(reply)
}

#[cfg(not(unix))]
fn exchange(
    _socket: &std::path::Path,
    _kind: u8,
    _payload: &[u8],
) -> std::result::Result<Vec<u8>, SignFailure> {
    Err(SignFailure::AgentUnsupported)
}

fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    // A frame this module builds is a key blob or a signing string: far below 4 GiB.
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn take_u32(rest: &mut &[u8]) -> Option<u32> {
    let (head, tail) = rest.split_first_chunk::<4>()?;
    *rest = tail;
    Some(u32::from_be_bytes(*head))
}

fn take_string<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = usize::try_from(take_u32(rest)?).ok()?;
    if rest.len() < len {
        return None;
    }
    let (s, tail) = rest.split_at(len);
    *rest = tail;
    Some(s)
}

/// Bug this prevents: on Windows, `--ssh-agent-key` with no `SSH_AUTH_SOCK` told to start
/// ssh-agent and add the key, when fjo cannot use an agent there at all.
#[cfg(test)]
#[cfg(not(unix))]
mod not_unix_tests {
    use super::*;

    #[test]
    fn an_agent_is_unsupported_whatever_the_environment_says() {
        for env in [
            crate::config::MapEnv::new(),
            crate::config::MapEnv::new().with("SSH_AUTH_SOCK", r"\\.\pipe\openssh-ssh-agent"),
        ] {
            let e = AgentSigner::connect(&env, None, "git.example.org").unwrap_err();
            assert_eq!(e, SignFailure::AgentUnsupported);
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    use ssh_key::private::Ed25519Keypair;

    use super::*;
    use crate::config::MapEnv;
    use crate::http::sign::FileSigner;

    /// Bug this prevents: an agent that takes the request and never answers (a wedged forwarded
    /// socket, a confirm-only key with nobody to confirm) hanging every command for good.
    #[test]
    fn a_silent_agent_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // Accepts, reads nothing, answers nothing; holds the connection open until the test ends.
        let held = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let started = std::time::Instant::now();
        let got = exchange_within(&path, REQUEST_IDENTITIES, &[], Duration::from_millis(200));
        assert_eq!(got, Err(SignFailure::AgentNoAnswer));
        assert!(started.elapsed() < AGENT_TIMEOUT, "{:?}", started.elapsed());
        drop(held);
    }

    /// A one-key-per-seed fake agent on a Unix socket in a temporary directory, answering
    /// `REQUEST_IDENTITIES` with `keys` and signing with the first of them.
    fn fake_agent(seeds: &'static [u8]) -> (tempfile::TempDir, MapEnv) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let signers: Vec<FileSigner> = seeds
                .iter()
                .map(|s| FileSigner::from_keypair(Ed25519Keypair::from_seed(&[*s; 32])))
                .collect();
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut len = [0u8; 4];
                if stream.read_exact(&mut len).is_err() {
                    continue;
                }
                let mut msg = vec![0u8; u32::from_be_bytes(len) as usize];
                stream.read_exact(&mut msg).unwrap();
                let mut body = Vec::new();
                match msg[0] {
                    REQUEST_IDENTITIES => {
                        body.push(IDENTITIES_ANSWER);
                        let extra = usize::from(seeds.contains(&77));
                        body.extend_from_slice(&((signers.len() + extra) as u32).to_be_bytes());
                        for s in &signers {
                            put_string(&mut body, &s.public().to_bytes().unwrap());
                            put_string(&mut body, b"comment");
                        }
                        if extra == 1 {
                            put_string(&mut body, &security_key_blob());
                            put_string(&mut body, b"a security key");
                        }
                    }
                    SIGN_REQUEST => {
                        let mut rest = &msg[1..];
                        let _blob = take_string(&mut rest).unwrap();
                        let data = take_string(&mut rest).unwrap();
                        let raw = signers[0].sign(data).unwrap();
                        let mut sig = Vec::new();
                        put_string(
                            &mut sig,
                            if seeds.contains(&99) {
                                b"ssh-rsa".as_slice()
                            } else {
                                b"ssh-ed25519".as_slice()
                            },
                        );
                        put_string(&mut sig, &raw);
                        body.push(SIGN_RESPONSE);
                        put_string(&mut body, &sig);
                    }
                    _ => body.push(5),
                }
                let mut frame = (body.len() as u32).to_be_bytes().to_vec();
                frame.extend_from_slice(&body);
                let _ = stream.write_all(&frame);
            }
        });
        let env = MapEnv::new().with_os("SSH_AUTH_SOCK", path.into_os_string());
        (dir, env)
    }

    #[test]
    fn agent_protocol_round_trip() {
        let (_dir, env) = fake_agent(&[9]);
        let agent = AgentSigner::connect(&env, None, "h").unwrap();
        let file = FileSigner::from_keypair(Ed25519Keypair::from_seed(&[9; 32]));
        assert_eq!(agent.key_id(), file.key_id());
        assert_eq!(agent.algorithm, SigAlgorithm::Ed25519);
        assert_eq!(agent.sign(b"data").unwrap(), file.sign(b"data").unwrap());
    }

    #[test]
    fn agent_choice_with_two_keys_and_no_fingerprint_lists_them() {
        let (_dir, env) = fake_agent(&[1, 2]);
        match AgentSigner::connect(&env, None, "h") {
            Err(SignFailure::AgentKeyAmbiguous(ids)) => assert_eq!(ids.len(), 2),
            other => panic!("{other:?}"),
        }
        let second = FileSigner::from_keypair(Ed25519Keypair::from_seed(&[2; 32]));
        let chosen = AgentSigner::connect(&env, Some(second.key_id()), "h").unwrap();
        assert_eq!(chosen.key_id(), second.key_id());
        let absent = KeyId::parse("SHA256:nothere").unwrap();
        assert!(matches!(
            AgentSigner::connect(&env, Some(&absent), "h"),
            Err(SignFailure::KeyNotInAgent)
        ));
    }

    #[test]
    fn no_agent_is_said_plainly() {
        assert!(matches!(
            AgentSigner::connect(&MapEnv::new(), None, "h"),
            Err(SignFailure::AgentUnavailable)
        ));
    }

    /// Bug this prevents: sending a signature made in another format than the one claimed (an
    /// old agent answering `ssh-rsa`, SHA-1, to a request for `rsa-sha2-512`).
    #[test]
    fn a_signature_in_the_wrong_format_is_refused() {
        let (_dir, env) = fake_agent(&[99]);
        let agent = AgentSigner::connect(&env, None, "h").unwrap();
        let e = agent.sign(b"data").unwrap_err();
        assert!(
            matches!(e.kind(), ErrorKind::SshSigning { failure: SignFailure::AgentRefused, .. }),
            "{e:?}"
        );
    }

    /// A security-key (`sk-ssh-ed25519@openssh.com`) public key blob: a type Forgejo cannot verify.
    fn security_key_blob() -> Vec<u8> {
        let mut blob = Vec::new();
        put_string(&mut blob, b"sk-ssh-ed25519@openssh.com");
        put_string(&mut blob, &[5u8; 32]);
        put_string(&mut blob, b"ssh:");
        blob
    }

    /// Bug this prevents: naming a key the agent holds, of a type Forgejo cannot verify, and
    /// being told the agent does not hold it.
    #[test]
    fn a_named_key_of_an_unsupported_type_says_so() {
        let (_dir, env) = fake_agent(&[77]);
        let id = KeyId::of(&PublicKey::from_bytes(&security_key_blob()).unwrap());
        match AgentSigner::connect(&env, Some(&id), "h") {
            Err(SignFailure::UnsupportedKeyType(t)) => assert!(t.contains("sk-"), "{t}"),
            other => panic!("{other:?}"),
        }
        // The usable key is still found.
        assert!(AgentSigner::connect(&env, None, "h").is_ok());
    }

    #[test]
    fn a_signing_failure_names_the_host() {
        let (_dir, env) = fake_agent(&[99]);
        let agent = AgentSigner::connect(&env, None, "git.example.org").unwrap();
        let e = agent.sign(b"data").unwrap_err();
        assert!(
            matches!(e.kind(), ErrorKind::SshSigning { host, .. } if host == "git.example.org"),
            "{e:?}"
        );
    }
}
