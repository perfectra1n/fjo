//! Instance settings: how to reach one Forgejo instance, as opposed to how the user likes fjo to
//! behave.
//!
//! Preferences (`editor`, `pager`, `http_timeout`, …) live in `config.toml`, which is safe to
//! paste into a bug report. These live on the host's entry in `hosts.toml`, beside its logins,
//! because they describe the instance itself: the CA that signed its certificate, the client
//! certificate it demands, headers an access proxy in front of it wants. Both kinds are edited
//! with `fjo config set KEY VALUE --host H`; [`InstanceKey`] names the ones that live here.
//!
//! # Checked when set; left out, never refused, when loaded
//!
//! A setting a hand edit got wrong must not lock the user out of `fjo config unset`, which has
//! to load `hosts.toml` to fix it, nor fail every command that reaches the host. So loading
//! leaves out, with a warning naming the setting and how to set it again, any setting no request
//! could use, and a save writes it back as it was ([`Unread`]): a value of the wrong type, a relative path, an `ssh_host` that is not a host, a
//! `client_key` with no `client_cert`, and a header with an invalid or reserved name or a
//! literal value no request can carry. `fjo config set` refuses bad input. What only a run can tell (a file gone
//! or unparsable, a `$NAME` header value) is reported by building a connection
//! ([`crate::http::Connection::resolve`]) with the command that removes it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Error, ErrorKind, Result, WarningFix, usage};

// ---------------------------------------------------------------------------- InstanceKey

/// A setting stored on a host's entry in `hosts.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InstanceKey {
    /// PEM CA certificate(s) trusted for this instance, on top of the system's.
    CaFile,
    /// PEM client certificate for an instance that requires one.
    ClientCert,
    /// Unencrypted PEM key for `client_cert`; without it the key is read from `client_cert`.
    ClientKey,
    /// Extra headers sent with every API and web request to this instance.
    Headers,
    /// Skip certificate verification for this instance.
    Insecure,
    /// The name the instance goes by in SSH remotes: an `~/.ssh/config` alias, or the SSH host
    /// when it differs from the web host.
    SshHost,
}

impl InstanceKey {
    /// Every instance key, in the order `config list` shows them.
    pub const ALL: &'static [Self] = &[
        Self::CaFile,
        Self::ClientCert,
        Self::ClientKey,
        Self::Headers,
        Self::Insecure,
        Self::SshHost,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CaFile => "ca_file",
            Self::ClientCert => "client_cert",
            Self::ClientKey => "client_key",
            Self::Headers => "headers",
            Self::Insecure => "insecure",
            Self::SshHost => "ssh_host",
        }
    }

    /// Whether the value is a path to a PEM file.
    pub const fn is_pem(self) -> bool {
        matches!(self, Self::CaFile | Self::ClientCert | Self::ClientKey)
    }
}

impl fmt::Display for InstanceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InstanceKey {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, ()> {
        Self::ALL.iter().copied().find(|k| k.as_str() == s.trim()).ok_or(())
    }
}

// ---------------------------------------------------------------------------- settings

/// How to reach one instance: stored on its [`super::HostEntry`], edited with
/// `fjo config set KEY VALUE --host H`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PemPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<PemPath>,
    /// Without it, the key is read from `client_cert` (one PEM holding both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<PemPath>,
    #[serde(default, skip_serializing_if = "Insecure::is_verify")]
    pub insecure: Insecure,
    #[serde(default, skip_serializing_if = "Headers::is_empty")]
    pub headers: Headers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<SshHost>,
}

impl InstanceSettings {
    /// Whether nothing is set.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// `key`'s value as `config get` prints it, or `None` when unset. Header values never
    /// appear: a literal prints as `<set>`, an environment reference as `$NAME`.
    pub fn display(&self, key: InstanceKey) -> Option<String> {
        let path = |p: &Option<PemPath>| p.as_ref().map(|p| p.as_path().display().to_string());
        match key {
            InstanceKey::CaFile => path(&self.ca_file),
            InstanceKey::ClientCert => path(&self.client_cert),
            InstanceKey::ClientKey => path(&self.client_key),
            InstanceKey::Insecure => {
                (!self.insecure.is_verify()).then(|| self.insecure.to_string())
            }
            InstanceKey::Headers => (!self.headers.is_empty()).then(|| {
                self.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n")
            }),
            InstanceKey::SshHost => self.ssh_host.as_ref().map(ToString::to_string),
        }
    }
}

// ---------------------------------------------------------------------------- loading

/// Make every host's instance settings in a freshly parsed `hosts.toml` loadable, so one bad
/// hand-edited value cannot lock the user out of every command (`fjo config unset` included).
///
/// `insecure` is a bool, or the strings `"true"`/`"false"`; a path is an absolute one; a
/// `client_key` has its `client_cert`; `headers` is a table of strings a request can carry.
/// Anything else is taken out, with a warning naming the setting and the way back: set it again,
/// set the certificate first, or nothing for a header that cannot be configured. Returns what was
/// taken out, by the host's place in the file.
pub(crate) fn repair(
    file: &mut toml::Table,
    warnings: &mut Vec<ErrorKind>,
) -> Vec<(usize, Unread)> {
    let mut unread = Vec::new();
    let Some(toml::Value::Array(hosts)) = file.get_mut("hosts") else { return unread };
    for (at, host) in hosts.iter_mut().enumerate() {
        let Some(host) = host.as_table_mut() else { continue };
        let name = host.get("name").and_then(toml::Value::as_str).unwrap_or("?").to_owned();
        let again = |k: InstanceKey| WarningFix::SetAgain { key: k, host: name.clone() };
        // A name a hand edit put a password in is said masked.
        let shown = crate::http::redact::typed(&name);
        let mut drop = |table: &mut toml::Table, key: &str, k: InstanceKey, reason: &str, fix| {
            let Some(value) = table.remove(key) else { return };
            let header = (k == InstanceKey::Headers && key != k.as_str()).then(|| key.to_owned());
            unread.push((at, Unread { key: k, header, value }));
            warnings.push(ErrorKind::Warning {
                problem: format!("the {k} setting for {shown} in hosts.toml is ignored: {reason}"),
                fix,
            });
        };
        let insecure = InstanceKey::Insecure;
        let neither = "it is neither true nor false";
        match host.get("insecure").cloned() {
            None | Some(toml::Value::Boolean(_)) => {}
            Some(toml::Value::String(s)) => match s.trim().parse::<Insecure>() {
                Ok(i) => {
                    host.insert("insecure".to_owned(), toml::Value::Boolean(bool::from(i)));
                }
                Err(_) => drop(host, "insecure", insecure, neither, again(insecure)),
            },
            Some(_) => drop(host, "insecure", insecure, neither, again(insecure)),
        }
        // `config set` stores a path absolute; a relative one, hand-written, would be read
        // against wherever fjo runs, and by git against the checkout: two different files.
        // Each goes alone: a bad key leaves the certificate waiting for one, as `config set
        // client_cert` does, and a bad certificate leaves its key alone, taken out below.
        for k in [InstanceKey::CaFile, InstanceKey::ClientCert, InstanceKey::ClientKey] {
            let why = match host.get(k.as_str()).map(toml::Value::as_str) {
                None => continue,
                Some(Some(p)) if Path::new(p).is_absolute() => continue,
                Some(Some(_)) => "it is not an absolute path",
                Some(None) => "it is not a file path",
            };
            drop(host, k.as_str(), k, why, again(k));
        }
        // A key with no certificate is no identity, and fails every request to the host;
        // without it the host is reached with no client certificate. A certificate without a
        // key stays: it is how `config set client_cert` leaves it until `client_key` is set,
        // and the connection names the key it waits for.
        let key = InstanceKey::ClientKey;
        if host.contains_key(key.as_str()) && !host.contains_key(InstanceKey::ClientCert.as_str()) {
            let fix = WarningFix::SetCertFirst { host: name.clone() };
            drop(host, key.as_str(), key, "it is set without client_cert", fix);
        }
        let ssh_host = InstanceKey::SshHost;
        if host
            .get(ssh_host.as_str())
            .is_some_and(|v| v.as_str().is_none_or(|s| s.parse::<SshHost>().is_err()))
        {
            drop(host, ssh_host.as_str(), ssh_host, "it is not a host[:port]", again(ssh_host));
        }
        let headers_key = InstanceKey::Headers;
        match host.get_mut("headers") {
            None => {}
            Some(toml::Value::Table(headers)) => {
                let bad: Vec<(String, HeaderProblem)> = headers
                    .iter()
                    .filter_map(|(n, v)| header_problem(n, v).map(|why| (n.clone(), why)))
                    .collect();
                for (header, problem) in bad {
                    let (why, again) = match problem {
                        HeaderProblem::NotText => ("is not text".to_owned(), true),
                        HeaderProblem::Value => (
                            "has a value no request can carry (a control character)".to_owned(),
                            true,
                        ),
                        HeaderProblem::Name(why) => (format!("cannot be sent: {why}"), false),
                    };
                    let (header_name, host) = (header.clone(), name.clone());
                    let fix = WarningFix::RemoveHeader { header: header_name, host, again };
                    drop(headers, &header, headers_key, &format!("header {header} {why}"), fix);
                }
            }
            Some(_) => {
                let why = "it is not a table of headers";
                drop(host, "headers", headers_key, why, again(headers_key));
            }
        }
    }
    unread
}

/// A setting of a host as `hosts.toml` has it, which no request could use. Another setting, a
/// login or a logout is no reason to delete it, so it stays until it is set or unset.
pub(crate) struct Unread {
    pub(crate) key: InstanceKey,
    /// The one header of [`InstanceKey::Headers`] it is, or `None` for the whole setting.
    header: Option<String>,
    value: toml::Value,
}

/// Without the value: a header's can be a secret.
impl fmt::Debug for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.key)
    }
}

impl Unread {
    /// Whether setting `key` to `value` replaces it: a header, only the one that is set.
    pub(crate) fn replaced_by(&self, key: InstanceKey, value: &str) -> bool {
        let named = value.split_once(':').map_or(value, |(name, _)| name).trim();
        self.key == key && self.header.as_ref().is_none_or(|h| h.eq_ignore_ascii_case(named))
    }

    /// Put it back in `host`, a host as it is saved, unless what it was is set there now.
    pub(crate) fn restore(&self, host: &mut toml::Table) {
        let key = self.key.as_str();
        let Some(header) = &self.header else {
            host.entry(key).or_insert_with(|| self.value.clone());
            return;
        };
        let headers = host.entry(key).or_insert_with(|| toml::Table::new().into());
        if let Some(headers) = headers.as_table_mut()
            && !headers.keys().any(|k| k.eq_ignore_ascii_case(header))
        {
            headers.insert(header.clone(), self.value.clone());
        }
    }
}

/// Why a stored header cannot be sent, as [`repair`] says it and offers a way back.
enum HeaderProblem {
    /// Not a string: set it again as one.
    NotText,
    /// Its name is no header name, or one fjo sets itself (why): it cannot be configured.
    Name(String),
    /// A literal value a request cannot carry: set it again with one it can.
    Value,
}

/// Why a stored header cannot be sent, or `None` when it can: its name as [`HeaderKey::check`]
/// reads it, and a literal value as a request carries it. A `$NAME` value is read each run, and
/// checked then.
fn header_problem(name: &str, value: &toml::Value) -> Option<HeaderProblem> {
    let Some(text) = value.as_str() else { return Some(HeaderProblem::NotText) };
    if let Err(e) = HeaderKey(name.trim().to_ascii_lowercase()).check() {
        return Some(HeaderProblem::Name(crate::error::render::headline(e.kind())));
    }
    match HeaderValueSpec::parse(text) {
        HeaderValueSpec::Literal(v) if http::HeaderValue::from_str(&v).is_err() => {
            Some(HeaderProblem::Value)
        }
        HeaderValueSpec::Literal(_) | HeaderValueSpec::Env(_) => None,
    }
}

/// Whether PEM `bytes` hold a private key, as a client certificate's file may.
pub(crate) fn holds_private_key(bytes: &[u8]) -> bool {
    bytes.windows(11).any(|w| w == b"PRIVATE KEY")
}

// ---------------------------------------------------------------------------- PemPath

/// An absolute path to a PEM file. Resolved and checked readable when set; when loaded, only
/// checked to be absolute (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PemPath(PathBuf);

impl PemPath {
    /// `input` made absolute against `cwd` (the shell's directory, not `--cwd`: it is a file
    /// the user named), and checked to be a readable file.
    pub fn resolve(input: &Path, cwd: &Path) -> Result<Self> {
        let path = if input.is_absolute() { input.to_owned() } else { cwd.join(input) };
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => Ok(Self(path)),
            Ok(_) => Err(usage(format!("{} is not a file", path.display()))),
            Err(e) => Err(usage(format!("cannot read {}: {e}", path.display()))),
        }
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

// ---------------------------------------------------------------------------- SshHost

/// How the instance appears in SSH remotes: `host[:port]`, where `host` may be an
/// `~/.ssh/config` alias (`work-forge`) that only ssh resolves. Lowercased; no `user@`, no
/// scheme, no path.
///
/// A remote `git@work-forge:o/r.git` then resolves to the host this is set on, and the remotes
/// fjo creates over SSH use it, so they go through the user's ssh_config too. With a port, only
/// a remote on that port matches; without one, any port does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SshHost {
    host: String,
    port: Option<u16>,
}

impl SshHost {
    /// The hostname or alias, lowercased. Bracketed for an IPv6 literal.
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Splits `host[:port]`, keeping an IPv6 literal's brackets. `None` when the port is not a
    /// number from 1 to 65535.
    fn split(s: &str) -> Option<(&str, Option<u16>)> {
        let (host, port) = match s.strip_prefix('[') {
            Some(rest) => {
                let end = rest.find(']')? + 2;
                let after = &s[end..];
                let port = match after.strip_prefix(':') {
                    Some(p) => Some(p),
                    None if after.is_empty() => None,
                    None => return None,
                };
                (&s[..end], port)
            }
            None => match s.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (s, None),
            },
        };
        let port = match port {
            // 0 is no port anything listens on: refused with the rest.
            Some(p) => Some(p.parse().ok().filter(|&p: &u16| p != 0)?),
            None => None,
        };
        Some((host, port))
    }
}

impl fmt::Display for SshHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.port {
            Some(p) => write!(f, "{}:{p}", self.host),
            None => f.write_str(&self.host),
        }
    }
}

impl FromStr for SshHost {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let text = s.trim();
        let refuse = |why: &str| {
            usage(format!(
                "{text:?} is not a valid value for ssh_host: {why}; give the host (or \
                 ~/.ssh/config alias) as it appears in your SSH remotes, e.g. work-forge or \
                 ssh.example.org:2222"
            ))
        };
        if text.is_empty() {
            return Err(refuse("it is empty"));
        }
        if text.contains("://") {
            return Err(refuse("it has a scheme"));
        }
        if text.contains('@') {
            return Err(refuse("it has a user"));
        }
        if text.contains('/') || text.chars().any(char::is_whitespace) {
            return Err(refuse("it has a path or a space"));
        }
        // ssh would read it as an option of its own.
        if text.starts_with('-') {
            return Err(refuse("it starts with `-`"));
        }
        if text.chars().any(char::is_control) {
            return Err(refuse("it has a control character"));
        }
        match Self::split(text) {
            Some((host, port)) if !host.is_empty() && host != "[]" => {
                Ok(Self { host: host.to_ascii_lowercase(), port })
            }
            Some(_) => Err(refuse("it has no host")),
            None => Err(refuse("the port is not a number from 1 to 65535")),
        }
    }
}

/// Strict, for a value read from `hosts.toml`: loading first drops a value that does not parse,
/// with a warning (see the module docs), so a hand edit cannot stop the file loading, and every
/// stored `ssh_host` is one `config set` would have taken.
impl TryFrom<String> for SshHost {
    type Error = Error;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<SshHost> for String {
    fn from(h: SshHost) -> Self {
        h.to_string()
    }
}

// ---------------------------------------------------------------------------- Insecure

/// Whether certificate checks are skipped for this instance. Stored as `insecure = true`;
/// typed so no call site compares a bool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum Insecure {
    #[default]
    Verify,
    SkipVerification,
}

impl Insecure {
    pub fn is_verify(&self) -> bool {
        matches!(self, Self::Verify)
    }
}

impl From<bool> for Insecure {
    fn from(skip: bool) -> Self {
        if skip { Self::SkipVerification } else { Self::Verify }
    }
}

impl From<Insecure> for bool {
    fn from(i: Insecure) -> Self {
        matches!(i, Insecure::SkipVerification)
    }
}

impl fmt::Display for Insecure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if bool::from(*self) { "true" } else { "false" })
    }
}

impl FromStr for Insecure {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(Self::SkipVerification),
            "false" => Ok(Self::Verify),
            _ => Err(usage(format!(
                "{s:?} is not a valid value for insecure; expected true or false"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------- headers

/// Header names fjo sets itself, or that would break a contract it depends on. Matched
/// case-insensitively; a trailing `*` is a prefix.
const RESERVED: &[(&str, &str)] = &[
    ("authorization", "fjo sets it from your login; a header here would replace it"),
    ("cookie", "fjo sets it from your web session; a header here would replace it"),
    ("sudo", "fjo sets it from --sudo"),
    ("x-forgejo-otp", "fjo sets it from --otp"),
    ("x-gitea-otp", "Forgejo reads it as a two-factor code, which --otp gives"),
    ("host", "it is derived from the instance URL"),
    ("content-type", "it is set per request from the body"),
    ("content-length", "it is set per request from the body"),
    ("content-encoding", "it is set per request from the body"),
    ("transfer-encoding", "it is set per request from the body"),
    ("connection", "it is the HTTP connection's own"),
    ("keep-alive", "it is the HTTP connection's own"),
    ("te", "it is the HTTP connection's own"),
    ("trailer", "it is the HTTP connection's own"),
    ("upgrade", "it is the HTTP connection's own"),
    ("expect", "it would have an upload wait for an answer fjo does not read"),
    ("proxy-*", "it is for a proxy, and would go to the instance; give a proxy's login in its URL"),
    ("range", "it would have every answer cut short"),
    ("if-*", "it would have answers left out"),
    ("origin", "the web client's cross-origin checks depend on it"),
    ("sec-fetch-*", "the web client's cross-origin checks depend on it"),
    ("signature", "fjo sets it when it signs requests with an SSH key"),
    ("x-ssh-certificate", "Forgejo reads a credential from it"),
    ("accept", "it is set per request from what fjo expects back"),
    ("user-agent", "fjo names itself in it"),
    ("digest", "fjo sets it when it signs requests with an SSH key"),
];

/// A lowercase HTTP header name. [`FromStr`] refuses an invalid or reserved name; a stored one
/// is taken as found (see the module docs) and checked again by [`HeaderKey::check`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeaderKey(String);

impl HeaderKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Why this name may not be configured, or `Ok` when it may.
    pub fn check(&self) -> Result<()> {
        if http::HeaderName::from_bytes(self.0.as_bytes()).is_err() {
            return Err(usage(format!("{:?} is not a valid HTTP header name", self.0)));
        }
        let reserved = RESERVED.iter().find(|(name, _)| match name.strip_suffix('*') {
            Some(prefix) => self.0.starts_with(prefix),
            None => self.0 == *name,
        });
        match reserved {
            Some((_, why)) => Err(usage(format!("{} cannot be configured: {why}", self.0))),
            None => Ok(()),
        }
    }
}

impl fmt::Display for HeaderKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for HeaderKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let key = Self::named(s)?;
        key.check()?;
        Ok(key)
    }
}

impl HeaderKey {
    /// `s` as a name, unchecked but for being there: what removing a header takes, so one a hand
    /// edit got wrong (reserved, or no valid name at all) can still be removed by name.
    fn named(s: &str) -> Result<Self> {
        let name = s.trim();
        if name.is_empty() {
            return Err(usage("a header needs a name: \"Name: value\""));
        }
        Ok(Self(name.to_ascii_lowercase()))
    }
}

impl Serialize for HeaderKey {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for HeaderKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(Self(String::deserialize(d)?.trim().to_ascii_lowercase()))
    }
}

/// An environment variable's name: `[A-Za-z_][A-Za-z0-9_]*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVarName(String);

impl EnvVarName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(s: &str) -> Option<Self> {
        let mut chars = s.chars();
        let first = chars.next()?;
        let ok = (first.is_ascii_alphabetic() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        ok.then(|| Self(s.to_owned()))
    }
}

/// A header's configured value: literal text, or `$NAME` / `${NAME}`, read from the
/// environment each run so the secret itself need not be stored.
#[derive(Clone, PartialEq, Eq)]
pub enum HeaderValueSpec {
    Literal(String),
    Env(EnvVarName),
}

impl HeaderValueSpec {
    fn parse(text: &str) -> Self {
        let name = text
            .strip_prefix("${")
            .and_then(|r| r.strip_suffix('}'))
            .or_else(|| text.strip_prefix('$'))
            .and_then(EnvVarName::parse);
        match name {
            Some(name) => Self::Env(name),
            None => Self::Literal(text.to_owned()),
        }
    }

    /// The text stored in `hosts.toml`.
    fn stored(&self) -> String {
        match self {
            Self::Literal(v) => v.clone(),
            Self::Env(name) => format!("${}", name.as_str()),
        }
    }
}

impl fmt::Display for HeaderValueSpec {
    /// Never the value: `<set>` for a literal, `$NAME` for a reference.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(_) => f.write_str("<set>"),
            Self::Env(name) => write!(f, "${}", name.as_str()),
        }
    }
}

impl fmt::Debug for HeaderValueSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for HeaderValueSpec {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.stored())
    }
}

impl<'de> Deserialize<'de> for HeaderValueSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(d)?))
    }
}

/// `"Name: value"` as typed on the command line or in `config set headers`; `"Name:"` removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderSpec {
    pub key: HeaderKey,
    pub value: Option<HeaderValueSpec>,
}

impl FromStr for HeaderSpec {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let Some((name, value)) = s.split_once(':') else {
            // Not quoted: a value given without its name may be the secret itself.
            return Err(usage(
                "a header is given as \"Name: value\", or \"Name:\" to remove one: there is no `:`",
            ));
        };
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self { key: HeaderKey::named(name)?, value: None });
        }
        let key: HeaderKey = name.parse()?;
        if value.contains(['\r', '\n']) {
            return Err(usage(format!("the value for {key} contains a line break")));
        }
        Ok(Self { key, value: Some(HeaderValueSpec::parse(value)) })
    }
}

/// `[hosts.headers]`: name to value, sent with every API and web request to the instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Headers(BTreeMap<HeaderKey, HeaderValueSpec>);

impl Headers {
    /// Adds or replaces one header, or removes it when the spec has no value. Returns whether
    /// anything changed.
    pub fn set(&mut self, spec: HeaderSpec) -> bool {
        match spec.value {
            Some(v) => self.0.insert(spec.key, v.clone()).as_ref() != Some(&v),
            None => self.0.remove(&spec.key).is_some(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Removes the header `spec` names, when `spec` is `NAME:` and a header by that exact name
    /// is stored: the way out for a name a hand edit made that no spec can say otherwise, one
    /// holding a `:` (`x:y:` removes `x:y`) or none at all (`:`). `None` when `spec` names no
    /// stored header that way, for the caller to read it as a [`HeaderSpec`].
    pub fn remove_stored(&mut self, spec: &str) -> Option<bool> {
        let name = spec.trim_end().strip_suffix(':')?.trim().to_ascii_lowercase();
        let key = HeaderKey(name);
        self.0.contains_key(&key).then(|| self.0.remove(&key).is_some())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&HeaderKey, &HeaderValueSpec)> {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a header a hand edit got wrong (reserved, or not a valid name) that
    /// `config set headers 'Name:'` refuses to remove, as it refuses to set it, leaving the
    /// user only `config unset headers`, which takes the working ones with it.
    #[test]
    fn any_named_header_can_be_removed_but_only_a_valid_one_set() {
        for name in ["Authorization", "x bad", "user-agent"] {
            let spec: HeaderSpec = format!("{name}:").parse().unwrap();
            assert!(spec.value.is_none(), "{name}");
            assert!(format!("{name}: v").parse::<HeaderSpec>().is_err(), "{name}");
        }
        assert!(":".parse::<HeaderSpec>().is_err(), "a name is still needed");
    }

    /// Bug this prevents: a stored header whose name holds a `:`, or is empty, that no
    /// `NAME:` could remove, leaving only `config unset headers`, which takes the rest too.
    #[test]
    fn a_stored_header_with_a_colon_or_no_name_is_removed_by_its_exact_name() {
        let mut h: Headers = toml::from_str("\"x:y\" = \"1\"\n\"\" = \"2\"\nkeep = \"3\"").unwrap();
        assert_eq!(h.remove_stored("x:y:"), Some(true));
        assert_eq!(h.remove_stored(":"), Some(true));
        assert_eq!(h.remove_stored("other:"), None, "not stored: read as a spec");
        assert_eq!(h.remove_stored("keep: v"), None, "a value: read as a spec");
        assert_eq!(h.iter().map(|(k, _)| k.to_string()).collect::<Vec<_>>(), ["keep"]);
    }

    #[test]
    fn reserved_header_names_are_refused() {
        for name in [
            "Authorization",
            "cookie",
            "Sudo",
            "X-Forgejo-OTP",
            "X-Gitea-OTP",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "TE",
            "Trailer",
            "Upgrade",
            "Expect",
            "Proxy-Authorization",
            "Proxy-Connection",
            "X-SSH-Certificate",
            "Range",
            "If-None-Match",
            "Host",
            "Content-Type",
            "content-length",
            "Origin",
            "Sec-Fetch-Site",
            "Signature",
            "Digest",
            "Accept",
            "User-Agent",
        ] {
            let e = format!("{name}: x").parse::<HeaderSpec>().unwrap_err();
            assert_eq!(e.exit_code(), 2, "{name}");
            assert!(e.to_string().contains("cannot be configured"), "{name}: {e}");
        }
        assert!(
            "Authorization: x".parse::<HeaderSpec>().unwrap_err().to_string().contains("login")
        );
        assert!("CF-Access-Client-Id: abc".parse::<HeaderSpec>().is_ok());
        assert!("bad name: x".parse::<HeaderSpec>().is_err());
        assert!(": x".parse::<HeaderSpec>().is_err());
        // The whole of it may be the secret, its name forgotten: refused without quoting it.
        let e = "s3cr3t-value".parse::<HeaderSpec>().unwrap_err();
        assert!(!e.to_string().contains("s3cr3t"), "{e}");
    }

    #[test]
    fn a_dollar_value_is_an_env_reference_and_a_bare_colon_removes() {
        let spec: HeaderSpec = "X-A: $SECRET_A".parse().unwrap();
        assert_eq!(spec.key.as_str(), "x-a");
        assert_eq!(spec.value, Some(HeaderValueSpec::Env(EnvVarName("SECRET_A".into()))));
        let spec: HeaderSpec = "X-A: ${B}".parse().unwrap();
        assert_eq!(spec.value, Some(HeaderValueSpec::Env(EnvVarName("B".into()))));
        let spec: HeaderSpec = "X-A: $not valid".parse().unwrap();
        assert_eq!(spec.value, Some(HeaderValueSpec::Literal("$not valid".into())));

        let mut headers = Headers::default();
        assert!(headers.set("X-A: one: two".parse().unwrap()));
        assert_eq!(headers.iter().next().map(|(_, v)| v.stored()), Some("one: two".into()));
        assert!(!headers.set("X-A: one: two".parse().unwrap()), "unchanged");
        assert!(headers.set("x-a:".parse().unwrap()));
        assert!(headers.is_empty());
        assert!(!headers.set("x-a:".parse().unwrap()), "nothing to remove");
    }

    /// Bug this prevents: a header's secret value reaching `config get`, `--debug` or a panic.
    #[test]
    fn header_values_never_print() {
        let mut s = InstanceSettings::default();
        s.headers.set("X-Secret: hunter2".parse().unwrap());
        s.headers.set("X-Ref: $TOKEN_VAR".parse().unwrap());
        let shown = s.display(InstanceKey::Headers).unwrap();
        assert_eq!(shown, "x-ref: $TOKEN_VAR\nx-secret: <set>");
        assert!(!format!("{s:?}").contains("hunter2"));
    }

    #[test]
    fn insecure_reads_true_and_false_only() {
        assert_eq!("true".parse::<Insecure>().unwrap(), Insecure::SkipVerification);
        assert_eq!("FALSE".parse::<Insecure>().unwrap(), Insecure::Verify);
        assert_eq!("yes".parse::<Insecure>().unwrap_err().exit_code(), 2);
    }

    #[test]
    fn ssh_host_takes_a_host_or_alias_with_an_optional_port() {
        let h: SshHost = " Work-Forge ".parse().unwrap();
        assert_eq!((h.host(), h.port()), ("work-forge", None));
        let h: SshHost = "ssh.example.org:2222".parse().unwrap();
        assert_eq!((h.host(), h.port()), ("ssh.example.org", Some(2222)));
        assert_eq!(h.to_string(), "ssh.example.org:2222");
        let h: SshHost = "[::1]:22".parse().unwrap();
        assert_eq!((h.host(), h.port()), ("[::1]", Some(22)));
        for bad in
            ["", "git@forge", "ssh://forge", "forge/o", "forge:x", "forge:70000", ":22", "forge:0"]
        {
            let e = bad.parse::<SshHost>().unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad:?}");
            assert!(e.to_string().contains("ssh_host"), "{bad:?}: {e}");
        }
    }

    /// A stored `ssh_host` reads back as it was set, and one that does not parse is never an
    /// `SshHost`: [`repair`] takes it out, with a warning, before the file is read into settings
    /// (`a_bad_instance_setting_is_left_out_with_a_warning_not_a_load_failure`).
    #[test]
    fn a_stored_ssh_host_round_trips_and_an_unparseable_one_is_refused() {
        assert!(toml::from_str::<InstanceSettings>("ssh_host = \"git@Forge\"").is_err());
        let s: InstanceSettings = toml::from_str("ssh_host = \"forge:2222\"").unwrap();
        assert_eq!(s.ssh_host.as_ref().and_then(SshHost::port), Some(2222));
        assert_eq!(toml::to_string(&s).unwrap().trim(), "ssh_host = \"forge:2222\"");
    }

    #[test]
    fn instance_keys_round_trip_their_names() {
        for k in InstanceKey::ALL {
            assert_eq!(k.as_str().parse::<InstanceKey>(), Ok(*k));
        }
    }
}
