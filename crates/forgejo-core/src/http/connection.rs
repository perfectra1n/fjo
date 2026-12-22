//! [`Connection`]: everything about *how* to reach one instance that is not the credential.
//!
//! Certificate checks ([`TlsPolicy`]), extra trusted roots (`ca_file`), a client identity
//! (`client_cert`, `client_key`), extra headers, the stall timeout (`http_timeout`), and the same
//! TLS settings as git needs them ([`GitTls`]). Every client the binary builds for an instance —
//! API, web, and the git processes — takes one, so a setting can never reach one of them and not
//! the others.
//!
//! # reqwest 0.13 names
//!
//! Recorded because they changed across releases: extra roots are
//! `ClientBuilder::tls_certs_merge` (`add_root_certificate` is deprecated), parsed with
//! `Certificate::from_pem_bundle`; the client identity is `Identity::from_pem` (one buffer holding
//! the certificate chain and an unencrypted PKCS#8, PKCS#1 or SEC1 key) given to
//! `ClientBuilder::identity`; certificate checks off is `tls_danger_accept_invalid_certs`;
//! redirects are `ClientBuilder::redirect(redirect::Policy)`. The stall timeout is none of these:
//! the transport keeps it ([`ReqwestTransport`](super::transport::ReqwestTransport)), because
//! `ClientBuilder::read_timeout` runs while a body is being sent and cuts off a moving upload.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use zeroize::Zeroizing;

use crate::config::{
    Env, HeaderValueSpec, HostKey, Insecure, InstanceKey, InstanceSettings, PemPath,
};
use crate::context::git::GitTls;
use crate::error::{Error, ErrorKind, Result, WarningFix};
use crate::types::HttpTimeout;

/// Why certificate checks are off, so the warning can name what to undo.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InsecureSource {
    /// `--insecure-skip-tls-verify`, for this one command.
    Flag,
    /// `insecure = true` on the host's entry in `hosts.toml`.
    Setting { host: HostKey },
}

/// Whether the production transport verifies TLS certificates.
///
/// # Why this exists at all
///
/// The honest answer to a self-signed certificate is to trust the instance's CA — in the
/// operating system's store, or with `ca_file` on the host — and that stays the advice. But "I am
/// standing up a Forgejo instance on my laptop behind a certificate I generated ten seconds ago" is
/// a real first-five-minutes experience, and a client that cannot be talked into connecting sends
/// people to `curl`.
///
/// # Why it is not a `bool`
///
/// A named variant is greppable, and the variant says *why* verification is off, so the warning
/// can name the flag or the setting that turned it off.
///
/// This disables verification **entirely**, including hostname checking: anything on the path
/// can read the token. It is never a default and never inferred.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TlsPolicy {
    /// Verify certificates against the system's roots and any `ca_file`. Always the default.
    #[default]
    Verify,
    /// Accept any certificate, valid or not. See the warning above.
    AcceptInvalidCerts(InsecureSource),
}

impl TlsPolicy {
    /// Whether certificate checks are off.
    pub fn accepts_invalid_certs(&self) -> bool {
        matches!(self, Self::AcceptInvalidCerts(_))
    }
}

/// The inputs to [`Connection::resolve`], gathered by the binary.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectionSpec<'a> {
    /// The host the settings belong to, named in errors and warnings. `None` for a connection
    /// to no configured host (`fjo nodeinfo` against an arbitrary URL).
    pub host: Option<&'a HostKey>,
    /// `--insecure-skip-tls-verify`.
    pub flag_insecure: bool,
    /// The host's settings; `None` for an unconfigured host.
    pub settings: Option<&'a InstanceSettings>,
    /// `http_timeout` for the host.
    pub timeout: HttpTimeout,
}

/// Something worth saying about a connection that still works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionWarning {
    /// A header's value is `$NAME` and the variable is unset or empty, so it is not sent.
    EnvHeaderUnset { host: String, header: String, var: String },
}

impl From<ConnectionWarning> for ErrorKind {
    /// The warning as the one shape every warning takes, its fix typed.
    fn from(w: ConnectionWarning) -> Self {
        match w {
            ConnectionWarning::EnvHeaderUnset { host, header, var } => ErrorKind::Warning {
                problem: format!("header {header} for {host} is not sent: ${var} is not set"),
                fix: WarningFix::SetOrDropHeader { var, header, host },
            },
        }
    }
}

/// How to reach one instance. Cheap to clone (`Arc`s inside). See the module docs.
#[derive(Clone, Default)]
pub struct Connection {
    tls: TlsPolicy,
    roots: Arc<[reqwest::Certificate]>,
    identity: Option<Arc<reqwest::Identity>>,
    headers: Arc<HeaderMap>,
    stall: Option<Duration>,
    git: GitTls,
}

impl fmt::Debug for Connection {
    /// Names and counts only: never a header value or key material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("tls", &self.tls)
            .field("roots", &self.roots.len())
            .field("identity", &self.identity.is_some())
            .field("headers", &self.header_names().map(HeaderName::as_str).collect::<Vec<_>>())
            .field("stall", &self.stall)
            .finish()
    }
}

impl Connection {
    /// Read the PEM files and resolve `$NAME` header values. An unset variable drops its header
    /// with a warning; an unreadable or unparsable file, or a header the configuration may not
    /// carry, is [`ErrorKind::ConnectionSetting`].
    pub fn resolve(
        spec: ConnectionSpec<'_>,
        env: &dyn Env,
    ) -> Result<(Self, Vec<ConnectionWarning>)> {
        let host_name = spec.host.map_or_else(String::new, HostKey::to_string);
        let defaults = InstanceSettings::default();
        let settings = spec.settings.unwrap_or(&defaults);
        let fail = |key: InstanceKey, path: Option<&PemPath>, reason: String| {
            Error::new(ErrorKind::ConnectionSetting {
                host: host_name.clone(),
                key,
                header: None,
                path: path.map(|p| p.as_path().to_owned()),
                reason,
            })
        };

        let tls = if spec.flag_insecure {
            TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)
        } else {
            match (settings.insecure, spec.host) {
                (Insecure::SkipVerification, Some(host)) => {
                    TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: host.clone() })
                }
                (Insecure::SkipVerification, None) | (Insecure::Verify, _) => TlsPolicy::Verify,
            }
        };

        let roots: Arc<[reqwest::Certificate]> = match &settings.ca_file {
            Some(ca) => load_roots(ca.as_path())
                .map_err(|reason| fail(InstanceKey::CaFile, Some(ca), reason))?
                .into(),
            None => Arc::new([]),
        };

        let identity = match (&settings.client_cert, &settings.client_key) {
            (Some(cert), key) => Some(Arc::new(
                load_identity(cert.as_path(), key.as_ref().map(PemPath::as_path)).map_err(|e| {
                    match e.key {
                        InstanceKey::ClientKey => fail(e.key, key.as_ref(), e.reason),
                        _ => fail(InstanceKey::ClientCert, Some(cert), e.reason),
                    }
                })?,
            )),
            (None, Some(key)) => {
                return Err(fail(
                    InstanceKey::ClientKey,
                    Some(key),
                    "client_key is set without client_cert".to_owned(),
                ));
            }
            (None, None) => None,
        };

        let mut headers = HeaderMap::new();
        let mut warnings = Vec::new();
        for (key, spec_value) in settings.headers.iter() {
            let fail = |reason: String| {
                Error::new(ErrorKind::ConnectionSetting {
                    host: host_name.clone(),
                    key: InstanceKey::Headers,
                    header: Some(key.to_string()),
                    path: None,
                    reason,
                })
            };
            key.check().map_err(|e| fail(e.to_string()))?;
            let name =
                HeaderName::from_bytes(key.as_str().as_bytes()).map_err(|e| fail(e.to_string()))?;
            let text = match spec_value {
                HeaderValueSpec::Literal(v) => Zeroizing::new(v.clone()),
                HeaderValueSpec::Env(var) => match env.get(var.as_str()) {
                    Some(v) => Zeroizing::new(v),
                    None => {
                        warnings.push(ConnectionWarning::EnvHeaderUnset {
                            host: host_name.clone(),
                            header: key.to_string(),
                            var: var.as_str().to_owned(),
                        });
                        continue;
                    }
                },
            };
            let mut value = HeaderValue::from_str(&text)
                .map_err(|_| fail("its value is not a valid header value".to_owned()))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }

        let insecure =
            if tls.accepts_invalid_certs() { Insecure::SkipVerification } else { Insecure::Verify };
        let git = GitTls::for_settings(settings, insecure);

        let conn = Self {
            tls,
            roots,
            identity,
            headers: Arc::new(headers),
            stall: spec.timeout.get(),
            git,
        };
        Ok((conn, warnings))
    }

    /// A connection with `tls` and nothing else, for tests of the transport.
    #[cfg(test)]
    pub(crate) fn with_tls(tls: TlsPolicy) -> Self {
        let git = GitTls {
            insecure: if tls.accepts_invalid_certs() {
                Insecure::SkipVerification
            } else {
                Insecure::Verify
            },
            ..GitTls::default()
        };
        Self { tls, git, ..Self::default() }
    }

    /// A connection that adds `headers` and nothing else, for tests of the client.
    #[cfg(test)]
    pub(crate) fn with_headers<const N: usize>(headers: [(&'static str, &'static str); N]) -> Self {
        let headers = headers.into_iter().map(|(name, value)| {
            let mut value = HeaderValue::from_static(value);
            value.set_sensitive(true);
            (HeaderName::from_static(name), value)
        });
        Self { headers: Arc::new(headers.collect()), ..Self::default() }
    }

    /// Whether some of this is what no other host may be shown or vouched for by: the instance's
    /// own CA, or a client certificate.
    pub(crate) fn for_instance_only(&self) -> bool {
        self.has_roots() || self.has_identity()
    }

    /// Whether another host may be reached this way too: nothing in it is about the instance.
    pub(crate) fn fits_anywhere(&self) -> bool {
        !self.for_instance_only() && self.headers.is_empty() && !self.tls.accepts_invalid_certs()
    }

    /// This connection as a hop that left the instance has it: no CA of the instance's, no client
    /// certificate, no header. Certificate checks stay as they are, because with them off no
    /// redirect to another origin is followed at all.
    pub(crate) fn elsewhere(&self) -> Self {
        Self { tls: self.tls.clone(), stall: self.stall, ..Self::default() }
    }

    /// This connection to the same instance, without the configured headers.
    pub(crate) fn without_headers(&self) -> Self {
        Self { headers: Arc::default(), ..self.clone() }
    }

    /// [`Connection::elsewhere`] for a host of its own, named in a URL: certificates verified.
    pub(crate) fn verified_elsewhere(&self) -> Self {
        Self { stall: self.stall, ..Self::default() }
    }

    /// Certificate checks, and why they are off when they are.
    pub fn tls(&self) -> &TlsPolicy {
        &self.tls
    }

    /// The same settings as git needs them.
    pub fn git(&self) -> &GitTls {
        &self.git
    }

    /// The configured headers' names, for `--debug` and for stripping on a cross-origin
    /// redirect; never their values.
    pub fn header_names(&self) -> impl Iterator<Item = &HeaderName> {
        self.headers.keys()
    }

    /// Whether the instance's own CA is configured.
    pub(crate) fn has_roots(&self) -> bool {
        !self.roots.is_empty()
    }

    /// Whether a client identity is configured.
    pub fn has_identity(&self) -> bool {
        self.identity.is_some()
    }

    /// The stall timeout, if any.
    pub fn stall_timeout(&self) -> Option<Duration> {
        self.stall
    }

    /// Apply the TLS settings to a reqwest builder.
    pub(crate) fn configure(&self, b: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        let mut b = b.tls_certs_merge(self.roots.iter().cloned());
        if let Some(id) = &self.identity {
            b = b.identity(id.as_ref().clone());
        }
        if self.tls.accepts_invalid_certs() {
            b = b.tls_danger_accept_invalid_certs(true);
        }
        b
    }

    /// Add the configured headers. A header already in `headers` is replaced: call this after
    /// the credential and before the request's own headers, so a `-H` on `fjo api` still wins.
    pub(crate) fn apply_headers(&self, headers: &mut HeaderMap) {
        for (name, value) in self.headers.iter() {
            headers.insert(name.clone(), value.clone());
        }
    }
}

/// The certificates in a PEM bundle, or why there are none.
pub fn load_roots(path: &Path) -> std::result::Result<Vec<reqwest::Certificate>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("cannot read it: {e}"))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|e| format!("it is not a PEM certificate bundle: {e}"))?;
    if certs.is_empty() {
        return Err("it holds no PEM certificate".to_owned());
    }
    Ok(certs)
}

/// Why a client certificate and key make no identity, and which setting is at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityError {
    /// The setting whose file is at fault.
    pub key: InstanceKey,
    /// Why, said of that file.
    pub reason: String,
    /// What kind of failure: a key that does not fit the certificate, or a file that could not
    /// be used at all.
    pub fault: IdentityFault,
}

/// What kind of failure an [`IdentityError`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityFault {
    /// Both files read and parse, but the key does not belong to the certificate: what a
    /// certificate renewed in place does to the key stored for the old one.
    Mismatch,
    /// A file could not be read, is encrypted, or is not PEM.
    Unusable,
}

/// A client identity from a certificate file and, when given, a separate key file. The error
/// names which of the two settings is at fault, and whether the key merely does not fit.
pub fn load_identity(
    cert: &Path,
    key: Option<&Path>,
) -> std::result::Result<reqwest::Identity, IdentityError> {
    let unusable = |key: InstanceKey, reason: String| IdentityError {
        key,
        reason,
        fault: IdentityFault::Unusable,
    };
    let read = |k: InstanceKey, p: &Path| {
        std::fs::read(p)
            .map(Zeroizing::new)
            .map_err(|e| unusable(k, format!("cannot read it: {e}")))
    };
    let mut pem = read(InstanceKey::ClientCert, cert)?;
    let key_owner = match key {
        Some(key) => {
            let key_pem = read(InstanceKey::ClientKey, key)?;
            pem.push(b'\n');
            pem.extend_from_slice(&key_pem);
            InstanceKey::ClientKey
        }
        None => InstanceKey::ClientCert,
    };
    if pem.windows(b"ENCRYPTED".len()).any(|w| w == b"ENCRYPTED") {
        return Err(unusable(
            key_owner,
            "the key is encrypted, and rustls needs an unencrypted PEM key; convert it with: \
             openssl pkey -in key.pem -out key-plain.pem"
                .to_owned(),
        ));
    }
    let identity = reqwest::Identity::from_pem(&pem).map_err(|e| {
        unusable(key_owner, format!("it is not a PEM certificate with its private key: {e}"))
    })?;
    // Parsing does not check that the key belongs to the certificate; building a TLS
    // configuration does, and costs no I/O.
    reqwest::Client::builder().tls_certs_only([]).identity(identity.clone()).build().map_err(
        |e| IdentityError {
            key: key_owner,
            reason: format!("the key does not fit the certificate: {e}"),
            fault: IdentityFault::Mismatch,
        },
    )?;
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MapEnv, PemPath};

    pub(crate) const CA: &str = include_str!("../../tests/fixtures/tls/ca.pem");
    pub(crate) const CLIENT: &str = include_str!("../../tests/fixtures/tls/client.pem");
    pub(crate) const CLIENT_KEY: &str = include_str!("../../tests/fixtures/tls/client.key");

    fn host() -> HostKey {
        HostKey::parse("git.example.org").unwrap()
    }

    fn file(dir: &tempfile::TempDir, name: &str, text: &str) -> PemPath {
        std::fs::write(dir.path().join(name), text).unwrap();
        PemPath::resolve(Path::new(name), dir.path()).unwrap()
    }

    fn resolve(
        settings: &InstanceSettings,
        flag: bool,
    ) -> Result<(Connection, Vec<ConnectionWarning>)> {
        let host = host();
        let spec = ConnectionSpec {
            host: Some(&host),
            flag_insecure: flag,
            settings: Some(settings),
            timeout: HttpTimeout::NONE,
        };
        Connection::resolve(spec, &MapEnv::new().with("PRESENT", "v"))
    }

    #[test]
    fn flag_beats_setting_and_names_its_source() {
        let settings =
            InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
        let (c, _) = resolve(&settings, true).unwrap();
        assert_eq!(c.tls(), &TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag));
        let (c, _) = resolve(&settings, false).unwrap();
        assert_eq!(
            c.tls(),
            &TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: host() })
        );
        assert_eq!(c.git().insecure, Insecure::SkipVerification);
        let (c, _) = resolve(&InstanceSettings::default(), false).unwrap();
        assert_eq!(c.tls(), &TlsPolicy::Verify);
        assert!(c.git().is_default());
    }

    #[test]
    fn an_unset_env_header_is_dropped_with_a_warning() {
        let mut settings = InstanceSettings::default();
        settings.headers.set("X-Here: $PRESENT".parse().unwrap());
        settings.headers.set("X-Gone: $ABSENT".parse().unwrap());
        let (c, warnings) = resolve(&settings, false).unwrap();
        let names: Vec<&str> = c.header_names().map(HeaderName::as_str).collect();
        assert_eq!(names, ["x-here"]);
        assert_eq!(warnings.len(), 1);
        let shown = crate::error::render::headline(&ErrorKind::from(warnings[0].clone()));
        assert!(shown.contains("$ABSENT") && shown.contains("x-gone"), "{shown}");
    }

    #[test]
    fn an_unreadable_ca_file_is_a_connection_setting_error_naming_the_host_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let ca = file(&dir, "ca.pem", CA);
        std::fs::remove_file(ca.as_path()).unwrap();
        let settings = InstanceSettings { ca_file: Some(ca), ..Default::default() };
        let e = resolve(&settings, false).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        match e.kind() {
            ErrorKind::ConnectionSetting { host, key, path, .. } => {
                assert_eq!(host, "git.example.org");
                assert_eq!(*key, InstanceKey::CaFile);
                assert!(path.as_ref().is_some_and(|p| p.ends_with("ca.pem")));
            }
            other => panic!("{other:?}"),
        }
        let not_pem = file(&dir, "junk.pem", "hello");
        let settings = InstanceSettings { ca_file: Some(not_pem), ..Default::default() };
        assert!(matches!(
            resolve(&settings, false).unwrap_err().kind(),
            ErrorKind::ConnectionSetting { .. }
        ));
    }

    #[test]
    fn a_key_inside_the_cert_file_is_used_when_client_key_is_unset() {
        let dir = tempfile::tempdir().unwrap();
        let both = file(&dir, "both.pem", &format!("{CLIENT}\n{CLIENT_KEY}"));
        let settings = InstanceSettings { client_cert: Some(both.clone()), ..Default::default() };
        let (c, _) = resolve(&settings, false).unwrap();
        assert!(c.has_identity());
        assert_eq!(c.git().client_cert.as_deref(), Some(both.as_path()));

        let cert_only = file(&dir, "cert.pem", CLIENT);
        let settings =
            InstanceSettings { client_cert: Some(cert_only.clone()), ..Default::default() };
        let e = resolve(&settings, false).unwrap_err();
        assert!(
            matches!(e.kind(), ErrorKind::ConnectionSetting { key: InstanceKey::ClientCert, .. }),
            "{e:?}"
        );

        let key = file(&dir, "key.pem", CLIENT_KEY);
        let settings = InstanceSettings {
            client_cert: Some(cert_only),
            client_key: Some(key),
            ..Default::default()
        };
        assert!(resolve(&settings, false).unwrap().0.has_identity());
    }

    #[test]
    fn an_encrypted_key_names_the_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let cert = file(&dir, "cert.pem", CLIENT);
        let key = file(
            &dir,
            "key.pem",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        );
        let settings = InstanceSettings {
            client_cert: Some(cert),
            client_key: Some(key),
            ..Default::default()
        };
        let e = resolve(&settings, false).unwrap_err();
        match e.kind() {
            ErrorKind::ConnectionSetting { key, reason, .. } => {
                assert_eq!(*key, InstanceKey::ClientKey);
                assert!(reason.contains("openssl pkey"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn debug_never_prints_header_values_or_key_material() {
        let dir = tempfile::tempdir().unwrap();
        let both = file(&dir, "both.pem", &format!("{CLIENT}\n{CLIENT_KEY}"));
        let mut settings = InstanceSettings { client_cert: Some(both), ..Default::default() };
        settings.headers.set("X-Secret: hunter2".parse().unwrap());
        let (c, _) = resolve(&settings, false).unwrap();
        let shown = format!("{c:?}");
        assert!(shown.contains("x-secret"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
    }
}
