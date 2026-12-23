//! `hosts.toml` — which Forgejo instances we know about and who we are on each.
//!
//! **A host holds a named list of logins, not a single entry.** This follows `tea` rather
//! than `gh`, and it is the one place where `gh`'s data model is simply not expressive
//! enough: `gh`'s `hosts.yml` is a map keyed by hostname, so a second account on the same
//! host is unrepresentable. That is not an exotic case — a maintainer with a personal
//! account and a bot/CI account on the same Codeberg, or a work and a personal identity on
//! one self-hosted instance, hits it immediately.
//!
//! ```toml
//! active = "git.example.org"
//!
//! [[hosts]]
//! name = "git.example.org"
//! url = "https://git.example.org"
//! active_login = "perf3ct"
//! credential_store = "keyring"   # cached probe result, see `super::secrets`
//!
//!   [[hosts.logins]]
//!   user = "perf3ct"
//!   # the token lives in the credential store, NOT here — unless that store is `file`
//! ```

use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::save::write_atomic;
use super::secrets::CredentialStore;
use super::settings::{
    HeaderSpec, Insecure, InstanceKey, InstanceSettings, PemPath, SshHost, Unread,
    holds_private_key,
};
use super::{Env, HOSTS_FILE, invalid_toml, save};
use crate::context::remote_url::RemoteTarget;
use crate::error::render::{Command, command};
use crate::error::{Error, ErrorKind, Result, WarningFix, local_failure, usage};
use crate::http::connection::{IdentityError, IdentityFault, load_identity, load_roots};
use crate::http::encode::is_dot_segment;
use crate::types::{RepoRef, Scope, TypedUrl};

// ------------------------------------------------------------------------------ HostKey

/// A host's identity: `host[:port][/subpath]`, normalized.
///
/// The subpath is part of the identity, not decoration. Forgejo's `ROOT_URL` may carry a
/// path prefix (`https://example.org/forgejo/`), and two Forgejo instances behind one
/// reverse proxy at different prefixes are genuinely different hosts. Dropping the prefix
/// would make them collide and send requests to the wrong instance.
///
/// Normalization, and why each rule exists:
///
/// * scheme and credentials are stripped — `https://u:t@h/o/r` and `h` are the same host,
///   and retaining the credentials would risk them turning up in an error message;
/// * the authority is lowercased (DNS is case-insensitive) but the subpath is **not**
///   (URL paths are case-sensitive);
/// * the default port of the scheme is dropped, since `https://host:443` and `https://host` are
///   the same instance, while `host:3000` is a different one, and so is `https://host:80`. With
///   no scheme the one fjo would use is assumed;
/// * a `.` or `..` path segment is refused: what it names depends on who resolves it, and a
///   token must not follow that;
/// * a trailing `api/v1` is dropped, because pasting the API base URL into
///   `fjo auth login --host` is the single most common way to get this wrong.
///
/// **A saved host's name is the exception.** [`HostEntry::name`] is the name as `hosts.toml`
/// saves it, kept as written for good: it is what the host's keyring entries and file tokens are
/// filed under, and a host saved before the parser spelled internationalised names and IP
/// addresses as it does now (`bücher.example`, `0x7f.1`) keeps its earlier spelling. Such a name
/// is compared as it is only with a name typed exactly so; [`HostKey::same_host`] reads it
/// first, [`Hosts::typed`] is how anything typed is matched to a saved host, and
/// [`Hosts::find`] how anything seen (a remote, git's `host=`) is. Everything kept per host
/// (credentials, `active`, a `config.toml` section) is kept under the saved name.
///
/// **No name is printed with credentials**: its [`Display`](std::fmt::Display) (and `Debug`) —
/// what every message, hint and listing prints a host by — never shows one. A saved name written
/// with them (`https://me:TOKEN@git.example.org`, by hand: fjo never saves one) is used as
/// [`HostKey::parse`] reads it, `git.example.org` — the name fjo used for it, and filed its
/// credentials under, before saved names were kept as written, so they are still found —
/// and [`Hosts::load_at`] warns, once, to remove them from the file; any write saves it so. One
/// that does not read as a host, where nothing can say where the credentials end, or that without
/// them names an instance another entry is saved for (renamed, the two would be one name), is
/// kept as written and printed masked, and [`Hosts::typed`] selects it by that masked form.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostKey(String);

impl std::fmt::Debug for HostKey {
    /// As [`Display`](std::fmt::Display) prints it: a `--debug` transcript never shows a
    /// credential a saved name was written with either.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HostKey").field(&self.to_string()).finish()
    }
}

impl HostKey {
    /// Parses and normalizes user input: a bare host, `host:port`, `host/subpath`, or a
    /// full URL.
    pub fn parse(input: &str) -> Result<Self> {
        Self::read(input, Written::ByHand)
    }

    fn read(input: &str, written: Written) -> Result<Self> {
        let t = input.trim();
        // Quoted masked: a host typed as a URL may carry a password, and a malformed one is
        // exactly the case that is quoted back.
        let bad = |why: &str| {
            let shown = crate::http::redact::typed(input);
            usage(format!("{shown:?} is not a usable host: {why}"))
        };

        // Read by the WHATWG standard, as the request will be; a value it reads otherwise than
        // it was evidently meant (an `@` in the path, a `/` in a password) is refused. Beyond
        // that the standard is permissive: a bare intranet name, an IP literal and a `.local`
        // mDNS name are all hosts, and an unreachable one reports a DNS error, a far clearer
        // diagnosis than a validation message from here.
        let parsed = TypedUrl::parse_site(t).map_err(bad)?;
        let port = match written {
            Written::ByHand => parsed.port(),
            Written::ByFjo => parsed.port_as_kept(),
        };
        let (host, path) = (parsed.host(), parsed.path());

        let mut segments = split_segments(path);
        if segments.iter().any(|s| is_dot_segment(s)) {
            return Err(bad("its path has a `.` or `..` segment"));
        }
        if segments.len() >= 2 && segments[segments.len() - 2..] == ["api", "v1"] {
            segments.truncate(segments.len() - 2);
        }

        let mut out = String::from(host);
        if let Some(p) = port {
            out.push(':');
            out.push_str(&p.to_string());
        }
        for s in segments {
            out.push('/');
            out.push_str(s);
        }
        Ok(Self(out))
    }

    /// A name as `hosts.toml`, or a `config.toml` section, saves it: kept as written, unread,
    /// unless it holds credentials ([`HostKey::without_credentials`]).
    pub(crate) fn saved(name: &str) -> Self {
        let written = Self(name.to_owned());
        written.without_credentials().unwrap_or(written)
    }

    /// The name a saved one written with credentials in it is used under: as [`HostKey::parse`]
    /// reads it, which leaves them out. `None` for a name without credentials, and for one that
    /// does not read as a host, where no reading can say where they end: that one is kept as
    /// written, and printed masked.
    fn without_credentials(&self) -> Option<Self> {
        if !self.holds_credentials() {
            return None;
        }
        Self::parse(&self.0).ok()
    }

    /// Whether the name, as written, holds credentials: a userinfo, or, in a name that does not
    /// read as a host, an `@`, which no host name has.
    fn holds_credentials(&self) -> bool {
        match TypedUrl::parse(&self.0) {
            Ok(read) => read.has_credentials(),
            Err(_) => self.0.contains('@'),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `host[:port]`, without the subpath.
    pub fn authority(&self) -> &str {
        self.0.split('/').next().unwrap_or(&self.0)
    }

    /// The hostname alone, without port or subpath.
    pub fn host(&self) -> &str {
        let a = self.authority();
        match a.strip_prefix('[') {
            // IPv6 literal: the port, if any, follows the closing bracket.
            Some(_) => a.split_once("]:").map_or(a, |(h, _)| &a[..h.len() + 1]),
            None => a.split_once(':').map_or(a, |(h, _)| h),
        }
    }

    pub fn port(&self) -> Option<u16> {
        split_port(self.authority()).ok().and_then(|(_, p)| p)
    }

    /// This name read as a host, by [`HostKey::parse`]: a saved name as the parser spells it now
    /// (`https://Bücher.Example/forgejo/` is `xn--bcher-kva.example/forgejo`), or the name as it is
    /// when it no longer reads as a host. What to take a saved name's parts from.
    pub fn as_read(&self) -> HostKey {
        Self::read(&self.0, Written::ByFjo).unwrap_or_else(|_| self.clone())
    }

    /// The path prefix, without leading or trailing slashes. Empty for a root install.
    ///
    /// Of the name as it is; a saved one's is [`HostKey::as_read`]'s.
    pub fn subpath(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, p)| p)
    }

    /// The path prefix of a saved name: [`HostKey::subpath`] of [`HostKey::as_read`].
    pub fn read_subpath(&self) -> String {
        self.as_read().subpath().to_owned()
    }

    /// Whether `seen`, a host as some other source spells it (a git remote's, git's `host=`, a
    /// typed URL's), names this host, compared by `part`.
    ///
    /// The one comparison of two hosts. Both sides are read as [`HostKey::parse`] reads a host
    /// (the WHATWG standard: case-folded, IDNA-mapped, an IP address in its usual form), except
    /// that a port is taken as written: `seen` and a saved name are what fjo or a parsed URL left,
    /// where a port is there because it is not the default one. What someone typed is parsed
    /// first. So `bücher.example` is
    /// `xn--bcher-kva.example`, and `0x7f.1` is `127.0.0.1`. A saved name that no longer reads
    /// as a host is the same host only as `seen` spelled exactly as it is saved.
    pub fn same_host(&self, seen: &str, part: HostPart) -> bool {
        let read = |host| Self::read(host, Written::ByFjo);
        let (Ok(saved), Ok(seen)) = (read(&self.0), read(seen)) else {
            return self.0 == seen.trim();
        };
        match part {
            HostPart::Hostname => saved.host() == seen.host(),
            HostPart::Authority => saved.authority() == seen.authority(),
            HostPart::Site => saved == seen,
        }
    }
}

/// Who wrote a host that has no scheme, which decides what a default port in it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    /// Someone typed it: `host:443` is `host`.
    ByHand,
    /// fjo did, or a URL was taken apart: `host:443` is an instance on that port over http.
    ByFjo,
}

/// What two spellings of a host must share to name the same one, for [`HostKey::same_host`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPart {
    /// The hostname alone: an ssh remote's port is not the port the API listens on.
    Hostname,
    /// `host[:port]`: the server, whatever subpath it serves an instance under. A subpath is
    /// matched afterwards, by [`longest_subpath_prefix`].
    Authority,
    /// `host[:port][/subpath]`: the instance.
    Site,
}

impl std::fmt::Display for HostKey {
    /// The one way a host is printed, in a message, a hint or a listing: the name, masked
    /// ([`redact::typed`](crate::http::redact::typed)) when a saved one is kept with credentials
    /// in it (see [`HostKey`]). [`Hosts::typed`] selects a saved host by this form too, so a
    /// command printed with it runs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.holds_credentials() {
            f.write_str(&crate::http::redact::typed(&self.0))
        } else {
            f.write_str(&self.0)
        }
    }
}

impl std::str::FromStr for HostKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for HostKey {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

// ---------------------------------------------------------------------------- NamedHost

/// A host as someone named it — `--host`, `$FORGEJO_HOST`, the address in front of a repository —
/// with the scheme and port they wrote.
///
/// Not a [`HostKey`], which has neither: `https://host:80` is a key of `host:80`, and reading that
/// back without its scheme makes it plain `host`, another instance. [`Hosts::resolve`] turns one
/// into the key of a host fjo knows, and refuses to when it was named over a scheme that is not
/// the one fjo would use: a token must not go out in the clear for a host named with `https://`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedHost {
    key: HostKey,
    /// `http` or `https`, if either was written.
    scheme: Option<&'static str>,
    /// The port as written, a default one included.
    port: Option<u16>,
    /// What was written, without its scheme and any credentials: a saved name spelled exactly so
    /// is the one meant, of two that name one instance.
    typed: String,
}

impl NamedHost {
    /// Parses what [`HostKey::parse`] does. An ssh address names the host and says nothing of how
    /// its API is reached.
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        let typed = TypedUrl::parse_site(input)
            .map(|t| format!("{}{}", t.authority_as_typed(), t.path().trim_end_matches('/')))
            .unwrap_or_default();
        let (scheme, rest) = match input.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (Some("http"), rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (Some("https"), rest),
            Some((_, rest)) => {
                let key = HostKey::parse(rest)?;
                let subpath = key.0.strip_prefix(key.authority()).unwrap_or_default();
                let key = HostKey(format!("{}{subpath}", key.host()));
                return Ok(Self { key, scheme: None, port: None, typed });
            }
            None => (None, input),
        };
        Ok(Self { key: HostKey::parse(input)?, scheme, port: written_port(rest), typed })
    }

    /// What was written, without its scheme and any credentials.
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// This host for a `--host` in a command to paste: as it was written when that says it all, so
    /// exactly a saved name still selects its own entry, else with the scheme it needs.
    pub fn as_flag(&self) -> String {
        if self.scheme.is_none() { self.typed.clone() } else { self.to_string() }
    }

    /// The root URL this names, with the scheme fjo would use for it.
    pub fn root(&self) -> String {
        format!("{}://{}", self.effective_scheme(), self.key)
    }

    /// The key this host has if fjo does not know it yet.
    pub fn key(&self) -> &HostKey {
        &self.key
    }

    /// Whether `self`, a section's name, is about the instance `asked` names: one without a scheme
    /// is about whichever `asked` means.
    pub(super) fn agrees_with(&self, asked: &Self) -> bool {
        self.scheme.is_none() || self.effective_scheme() == asked.effective_scheme()
    }

    fn effective_scheme(&self) -> &'static str {
        self.scheme.unwrap_or_else(|| assumed_scheme(self.key.host(), self.port))
    }

    /// Whether `at` is the scheme, host and port this names; the path is not
    /// compared. Without a scheme a port decides alone: `host:443` is port 443 of `host`, however
    /// fjo talks to it.
    pub(super) fn reaches(&self, at: &Address) -> bool {
        self.key.host() == at.name.host()
            && match (self.scheme, self.port) {
                (None, None) => at.port == default_port(at.scheme),
                (None, given) => given == at.port,
                (Some(given), written) => {
                    given == at.scheme && written.or_else(|| default_port(given)) == at.port
                }
            }
    }
}

impl From<&HostKey> for NamedHost {
    /// A saved host, by its saved name.
    fn from(saved: &HostKey) -> Self {
        let key = saved.as_read();
        Self { scheme: None, port: key.port(), typed: saved.to_string(), key }
    }
}

impl std::fmt::Display for NamedHost {
    /// The shortest spelling that still names this host.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = self.effective_scheme();
        if (self.scheme.is_some() || self.port.is_some())
            && assumed_scheme(self.key.host(), self.key.port()) != scheme
        {
            write!(f, "{scheme}://{}", self.key)
        } else {
            write!(f, "{}", self.key)
        }
    }
}

/// A host as a command fjo prints names it after `--host`: never with the user name or password a
/// typed one may carry, which a suggestion would put on the screen and in a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFlag(String);

impl HostFlag {
    /// A host as someone typed it, spelled so it still names the same instance
    /// ([`NamedHost::as_flag`]). One that does not read as a host is as typed, masked.
    pub fn typed(input: &str) -> Self {
        Self(match NamedHost::parse(input) {
            Ok(named) => named.as_flag(),
            Err(_) => crate::http::redact::typed(input.trim()),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<HostFlag> for String {
    fn from(flag: HostFlag) -> Self {
        flag.0
    }
}

impl From<&HostKey> for HostFlag {
    /// A saved host, by its saved name.
    fn from(saved: &HostKey) -> Self {
        Self(saved.to_string())
    }
}

/// The port `HOST` in a scheme-less `[user@]HOST[/subpath]` spells out, default or not.
fn written_port(input: &str) -> Option<u16> {
    TypedUrl::parse(input).ok()?.written_port()
}

/// The port `scheme` implies when a URL names none.
pub(crate) fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// A saved name, as written: see [`HostKey`]. A hand-edited `name = "https://Git.Example.Org/"`
/// is still found by `git.example.org`, through [`Hosts::typed`]. Credentials in it are left
/// out by [`Hosts::load_at`], the one place a name is read from the file, which warns about them.
fn saved_name<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<HostKey, D::Error> {
    String::deserialize(d).map(HostKey)
}

fn saved_active<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<HostKey>, D::Error> {
    Option::<String>::deserialize(d).map(|o| o.map(HostKey))
}

/// Splits `host[:port]`, handling bracketed IPv6 literals.
pub(crate) fn split_port(
    authority: &str,
) -> std::result::Result<(&str, Option<u16>), &'static str> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or("unterminated IPv6 literal")?;
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err("junk after IPv6 literal"),
        };
        (&authority[..end + 2], port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    let port = match port {
        None => None,
        Some("") => return Err("empty port"),
        Some(p) => Some(p.parse::<u16>().map_err(|_| "port is not a number")?),
    };
    Ok((host, port))
}

// -------------------------------------------------------------------------------- Login

/// One identity on a host.
///
/// `token` is populated **only** when the file credential store is in use. With the keyring
/// or an environment variable, this field stays `None` and the secret never touches disk.
#[derive(Serialize, Deserialize, Default)]
pub struct Login {
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_secret")]
    pub token: Option<SecretString>,
    /// The scopes the token was created with, recorded at login time.
    ///
    /// Forgejo does not report a token's scopes over the API, so this is the only way an
    /// `InsufficientScope` error can say `token has: read:repository` instead of
    /// `unknown`. It is advisory: a token created outside `fjo` has no record here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<Scope>,
    /// Which kind of credential is filed for this login: `"pat"` or `"oauth2"`.
    ///
    /// **Advisory, and never load-bearing.** The credential store is the single source of truth;
    /// whatever reads a credential parses it and decides. This exists so `auth status` can say
    /// "OAuth session" while the keyring is locked, and so someone reading this file can see why
    /// a login has no token line.
    ///
    /// Nothing may depend on it: fjo 0.3.5 and older drop every key they do not know when they
    /// save the file, and one of them may share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The web-session credential document, when the file store holds it.
    ///
    /// Separate from `token` because the two authenticate different things and neither can
    /// substitute for the other: `token` is sent as `Authorization` to `/api/v1`, and this is a
    /// cookie sent to the web root, which is the only way to reach a route Forgejo never gave an
    /// API (see `forgejo_core::web`). A login may hold one, both, or neither.
    ///
    /// Carries the same caveat as `kind`: a `fjo` that does not know the field **drops it** when
    /// it saves the file. The consequence is one re-login, not a corrupt file,
    /// and `auth status` reports the slot as empty rather than broken.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_secret")]
    pub web_session: Option<SecretString>,
    /// Keys this build does not know, written by a newer fjo, kept so a save does not drop
    /// them. See [`HostEntry::unknown_keys`].
    #[serde(flatten)]
    extra: toml::Table,
}

impl Login {
    pub fn new(user: impl Into<String>) -> Self {
        Self { user: user.into(), ..Self::default() }
    }
}

/// Hand-written so a token can never reach a log line, a panic message, or `--debug`
/// output through a derived `Debug`. `SecretString` already redacts itself, but a derive
/// here would still be one `#[derive(Debug)]` away from leaking if the field type changed.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("user", &self.user)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("web_session", &self.web_session.as_ref().map(|_| "<redacted>"))
            .field("scopes", &self.scopes)
            .field("kind", &self.kind)
            .finish()
    }
}

/// `secrecy` 0.10's serde support is behind a feature we do not enable, and enabling it
/// would make *every* `SecretString` in the crate silently serializable. Doing it by hand
/// here keeps the blast radius to this one field.
mod opt_secret {
    use super::{ExposeSecret, SecretString};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        v: &Option<SecretString>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match v {
            Some(t) => s.serialize_str(t.expose_secret()),
            None => s.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<SecretString>, D::Error> {
        // serde hands us a plain `String`. Copy it into a `SecretString` and then wipe the
        // original: `String::into_boxed_str` may reallocate, which would leave the token
        // sitting in freed heap memory for the rest of the process's life.
        let mut plain = Option::<String>::deserialize(d)?;
        let out = plain.as_deref().filter(|s| !s.is_empty()).map(SecretString::from);
        if let Some(s) = plain.as_mut() {
            zeroize::Zeroize::zeroize(s);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------- HostEntry

/// A configured Forgejo instance.
#[derive(Debug, Serialize, Deserialize)]
pub struct HostEntry {
    /// The name as saved, for good: see [`HostKey`].
    #[serde(deserialize_with = "saved_name")]
    pub name: HostKey,
    /// The instance base URL including scheme, e.g. `https://example.org/forgejo`. Stored
    /// rather than derived because the scheme is not recoverable from [`HostKey`], and
    /// guessing `https` for a `http://localhost:3000` dev instance would break it.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_login: Option<String>,
    /// The credential store that last worked for this host — a cached probe result, not a
    /// preference. See [`super::secrets`] for why caching it matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_store: Option<CredentialStore>,
    /// How to reach the instance: CA, client certificate, headers, certificate checks. See
    /// [`super::settings`].
    #[serde(flatten)]
    pub settings: InstanceSettings,
    /// Keys this build does not know, written by a newer fjo, kept so a save does not drop
    /// them, as fjo 0.3.5 and older drop these settings. Declared after `settings` so serde hands this only what nothing else claimed.
    #[serde(flatten)]
    extra: toml::Table,
    /// Serialized last so the TOML emitter puts the `[[hosts.logins]]` sub-tables after
    /// this host's scalar keys; TOML has no way to express a value after a sub-table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logins: Vec<Login>,
    /// Where the entry came from, never itself saved: `hosts.toml`, or the environment, for this
    /// run only ([`Hosts::adopt_env_host`]).
    #[serde(skip)]
    pub origin: Origin,
    /// Settings the file has that no request could use, which a save writes back.
    #[serde(skip)]
    unread: Vec<Unread>,
}

/// Where a [`HostEntry`] came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Origin {
    /// Loaded from `hosts.toml`, or added to it by this run (a login).
    #[default]
    File,
    /// Adopted for this run from a host and a token in the environment, and never saved: there
    /// is nothing on disk to remove.
    Env,
}

impl HostEntry {
    /// Builds an entry from anything the user might type for `--host`: `git.example.org`,
    /// `localhost:3000`, `https://example.org/forgejo`.
    pub fn from_input(input: &str) -> Result<Self> {
        let name = HostKey::parse(input)?;
        let scheme = scheme_for(input)?;
        let url = format!("{scheme}://{name}");
        Ok(Self {
            name,
            url,
            active_login: None,
            credential_store: None,
            settings: InstanceSettings::default(),
            extra: toml::Table::new(),
            logins: Vec::new(),
            origin: Origin::File,
            unread: Vec::new(),
        })
    }

    /// `http` or `https`: how `url` says this host is reached.
    fn scheme(&self) -> &'static str {
        match self.url.split_once("://") {
            Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") => "http",
            Some(_) => "https",
            None => {
                let read = self.name.as_read();
                assumed_scheme(read.host(), read.port())
            }
        }
    }

    /// Whether it is reached over plain http, however the scheme is written in `hosts.toml`.
    pub fn is_http(&self) -> bool {
        self.scheme() == "http"
    }

    /// Whether what is sent to it crosses a network readable by anyone on the way: plain http to
    /// anywhere but this machine.
    pub fn is_clear_text(&self) -> bool {
        let read = self.name.as_read();
        let host = read.host();
        let local = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        self.is_http() && !local
    }

    /// Where this host is, however its name is saved. Two entries with one address are one
    /// instance saved twice.
    pub(super) fn address(&self) -> Address {
        let (scheme, name) = (self.scheme(), self.name.as_read());
        Address { scheme, port: name.port().or_else(|| default_port(scheme)), name }
    }

    /// What a printed `--host` must say for this host, when its saved name will not do: the
    /// whole address, for a host whose name alone a later run would read with another scheme —
    /// a plain-http one off localhost, as `FJO_HOST=http://…` adopts or `http://` saves. `None`
    /// when the name reads back to this scheme, which is every https host and a local one.
    pub fn host_flag(&self) -> Option<String> {
        let named = scheme_for(self.name.as_str()).ok();
        (named != Some(self.scheme())).then(|| self.url.clone())
    }

    /// Keys in this host's table, and its logins', that this build does not recognise. They
    /// are kept on save; the caller may warn about them.
    pub fn unknown_keys(&self) -> impl Iterator<Item = &str> {
        self.extra.keys().chain(self.logins.iter().flat_map(|l| l.extra.keys())).map(String::as_str)
    }

    /// The REST base, e.g. `https://example.org/forgejo/api/v1`.
    pub fn api_base(&self) -> String {
        format!("{}/api/v1", self.url.trim_end_matches('/'))
    }

    /// Where a user creates a token. Named in `TokenRejected` and `InsufficientScope`
    /// remedies, so it has to be a URL that can be pasted into a browser.
    pub fn token_settings_url(&self) -> String {
        format!("{}/user/settings/applications", self.url.trim_end_matches('/'))
    }

    pub fn login(&self, user: &str) -> Option<&Login> {
        self.logins.iter().find(|l| l.user == user)
    }

    pub fn login_mut(&mut self, user: &str) -> Option<&mut Login> {
        self.logins.iter_mut().find(|l| l.user == user)
    }
}

/// Where a saved host is: its scheme, its name as read now, and the port it is reached on.
#[derive(Debug, Clone)]
pub(super) struct Address {
    scheme: &'static str,
    port: Option<u16>,
    name: HostKey,
}

impl Address {
    pub(super) fn is(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.port == other.port
            && self.name.host() == other.name.host()
            && self.name.subpath() == other.name.subpath()
    }
}

/// The scheme of `input`, or the assumed one when it carries none.
fn scheme_for(input: &str) -> Result<&'static str> {
    let key = HostKey::parse(input)?;
    Ok(match input.trim().split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") => "http",
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("https") => "https",
        Some(_) | None => assumed_scheme(key.host(), written_port(input)),
    })
}

/// The scheme of a host given without one.
///
/// `https` everywhere except port 80, which is HTTP's own, and loopback, where a bare
/// `localhost:3000` is overwhelmingly a development or test instance served over plain HTTP;
/// guessing `https` there produces a TLS handshake error that reads like a broken server.
pub(crate) fn assumed_scheme(host: &str, port: Option<u16>) -> &'static str {
    match (host, port) {
        ("localhost" | "127.0.0.1" | "[::1]", _) | (_, Some(80)) => "http",
        _ => "https",
    }
}

// -------------------------------------------------------------------------------- Hosts

#[derive(Default, Deserialize)]
struct HostsFile {
    #[serde(default, deserialize_with = "saved_active")]
    active: Option<HostKey>,
    #[serde(default)]
    hosts: Vec<HostEntry>,
    /// Keys this build does not know, kept as [`HostEntry`] keeps its own.
    #[serde(flatten)]
    extra: toml::Table,
}

impl HostsFile {
    /// The file at `path` holding `text`, as fjo uses it, with what is wrong with it added to
    /// `warnings`.
    fn read(path: &Path, text: &str, warnings: &mut Vec<ErrorKind>) -> Result<Self> {
        // A file that does not read, bad settings aside, is reported as its text reads, which
        // locates and masks what the error quotes.
        let table: toml::Table = toml::from_str(text).map_err(|e| invalid_toml(path, text, &e))?;
        let mut data = match Self::of(table, warnings) {
            Ok(file) => file,
            Err(_) => {
                return Err(match toml::from_str::<HostsFile>(text) {
                    Err(e) => invalid_toml(path, text, &e),
                    // Only leaving settings out, the repair cannot be what broke it; said
                    // without quoting anything all the same.
                    Ok(_) => usage(format!("{} could not be read", path.display())),
                });
            }
        };
        data.settle_ports();
        // Written by an earlier version whenever a token came from the environment, which hid
        // the stored one from then on. Asking for `env` for good is `config.toml`'s to do.
        for host in &mut data.hosts {
            // A password in an address would be printed wherever the address is, and fjo sends
            // the token it has for the host instead.
            host.url = crate::http::redact::without_userinfo(&host.url).into_owned();
            host.credential_store = host.credential_store.filter(|s| *s != CredentialStore::Env);
        }
        // A saved name with credentials in it that, without them, names an instance another
        // entry is saved for is kept as written: renamed, the two would be one name, which
        // every lookup and every removal would take for both.
        let mut kept: Vec<HostKey> = Vec::new();
        for (i, h) in data.hosts.iter().enumerate() {
            let Some(clean) = h.name.without_credentials() else { continue };
            let mut others = data.hosts.iter().enumerate().filter(|(j, _)| *j != i);
            let Some((_, other)) =
                others.find(|(_, o)| o.name.same_host(clean.as_str(), HostPart::Site))
            else {
                continue;
            };
            let masked = h.name.to_string();
            warnings.push(ErrorKind::Warning {
                problem: format!(
                    "hosts.toml saves the host '{masked}' with credentials in its name, and \
                     without them it names the instance '{}' is saved for; fjo keeps it as \
                     written",
                    other.name.as_read()
                ),
                fix: WarningFix::RemoveCredentialsOrEntry {
                    masked,
                    path: path.to_owned(),
                    logout: selecting_logouts(&data.hosts, h),
                },
            });
            kept.push(h.name.clone());
        }
        // Credentials in any other name, saved or `active`: left out, with one warning per name,
        // masked. `active` naming a name kept as written still names it.
        let mut warned: Vec<HostKey> = Vec::new();
        let names = data.hosts.iter_mut().map(|h| &mut h.name).chain(data.active.as_mut());
        for name in names.filter(|n| !kept.contains(n)) {
            let Some(clean) = name.without_credentials() else { continue };
            if !warned.contains(&clean) {
                let masked = name.to_string();
                warnings.push(ErrorKind::Warning {
                    problem: format!(
                        "hosts.toml saves the host '{masked}' with credentials in its name; fjo \
                         uses it as '{clean}'"
                    ),
                    fix: WarningFix::RemoveCredentials {
                        masked,
                        host: clean.to_string(),
                        path: path.to_owned(),
                    },
                });
                warned.push(clean.clone());
            }
            *name = clean;
        }
        for h in &data.hosts {
            if let Err(e) = HostKey::parse(h.name.as_str()) {
                // Printed masked and alike with another, it cannot be selected: the file it is in
                // is what to change.
                let fix = match selecting_logouts(&data.hosts, h) {
                    logout if logout.is_empty() => WarningFix::RemoveCredentialsOrEntry {
                        masked: h.name.to_string(),
                        path: path.to_owned(),
                        logout,
                    },
                    logout => WarningFix::LogOut(logout),
                };
                warnings.push(ErrorKind::Warning {
                    problem: format!(
                        "{e}; hosts.toml saves a host by that name, which only that exact name \
                         selects"
                    ),
                    fix,
                });
            }
        }
        Ok(data)
    }

    /// `table`, but for the settings that are of no use: one bad one must not lock the user out of
    /// every command. Each is a warning, and is kept as it is.
    fn of(
        mut table: toml::Table,
        warnings: &mut Vec<ErrorKind>,
    ) -> std::result::Result<Self, toml::de::Error> {
        let unread = super::settings::repair(&mut table, warnings);
        let mut file: Self = table.try_into()?;
        for (at, setting) in unread {
            file.hosts[at].unread.push(setting);
        }
        Ok(file)
    }

    /// What a save writes, but for [`HostEntry::unread`]. Only what came from the file, or was added to it: a host adopted from
    /// the environment is for this run alone.
    fn saved(&self) -> SavedHosts<'_> {
        SavedHosts {
            active: self.active.as_ref(),
            extra: &self.extra,
            hosts: self.hosts.iter().filter(|h| h.origin == Origin::File).collect(),
        }
    }

    fn to_text(&self) -> Result<String> {
        let text = match self.hosts.iter().all(|h| h.unread.is_empty()) {
            true => toml::to_string_pretty(&self.saved()),
            false => toml::to_string_pretty(&self.to_table()?),
        };
        text.map_err(|e| local_failure("cannot serialize hosts", e))
    }

    fn to_table(&self) -> Result<toml::Table> {
        let saved = self.saved();
        let mut table = toml::Table::try_from(&saved)
            .map_err(|e| local_failure("cannot serialize hosts", e))?;
        let hosts = table.get_mut("hosts").and_then(toml::Value::as_array_mut);
        for (host, entry) in hosts.into_iter().flatten().zip(&saved.hosts) {
            let Some(host) = host.as_table_mut() else { continue };
            entry.unread.iter().for_each(|setting| setting.restore(host));
        }
        Ok(table)
    }

    /// Have `active` and each host's active login name one that is there, after `ours` was put
    /// together with another run's file: else the first. Returns those that were chosen between
    /// `base` and `ours` and are gone.
    fn settle_choices(&mut self, base: &Self, ours: &Self) -> Vec<String> {
        let mut gone = Vec::new();
        for host in &mut self.hosts {
            let Some(active) = &host.active_login else { continue };
            if host.login(active).is_some() {
                continue;
            }
            let before = |f: &Self| {
                let h = f.hosts.iter().find(|h| h.name == host.name)?;
                Some((h.active_login.clone(), h.logins.len()))
            };
            // Chosen by a switch, not by a logout, which leaves fewer.
            if let (Some((was, had)), Some((is, has))) = (before(base), before(ours))
                && was != is
                && has >= had
            {
                gone.push(format!("{active} on {}", host.name));
            }
            host.active_login = host.logins.first().map(|l| l.user.clone());
        }
        if let Some(active) = &self.active
            && !self.hosts.iter().any(|h| h.name.same_host(active.as_str(), HostPart::Site))
        {
            if base.active != ours.active && ours.hosts.len() >= base.hosts.len() {
                gone.push(active.to_string());
            }
            self.active = self.hosts.first().map(|h| h.name.clone());
        }
        gone
    }

    /// Drop a port written out in a saved name that is the default one of the entry's own scheme,
    /// which only its `url` says: `name = "host:443"` is `host` over https and another instance
    /// over http. The one part of a saved name that is not kept as written, since the name without
    /// it is the one fjo saves the same instance under; not when another entry has that name.
    /// `active` names an entry, so it is read with that entry's scheme, whichever of the two
    /// spells the port out.
    fn settle_ports(&mut self) {
        // `key` without the default port it spells out; `None` when it spells none.
        let settle = |scheme: &str, key: &HostKey| {
            if key.holds_credentials() || key.as_str().contains("://") {
                return None;
            }
            let settled = HostKey::parse(&format!("{scheme}://{key}")).ok()?;
            (key.as_read().port() != settled.port()).then_some(settled)
        };
        let written = self.active.clone();
        let named = written.as_ref().and_then(|a| self.hosts.iter().position(|h| &h.name == a));
        for i in 0..self.hosts.len() {
            let scheme = self.hosts[i].scheme();
            if let Some(settled) = settle(scheme, &self.hosts[i].name)
                && !self.hosts.iter().any(|h| h.name == settled)
            {
                self.hosts[i].name = settled;
            }
            let name = &self.hosts[i].name;
            // An entry spelled exactly like `active` wins over one it merely comes to.
            let is_active = match named {
                Some(at) => at == i,
                None => written.as_ref().and_then(|a| settle(scheme, a)).as_ref() == Some(name),
            };
            if is_active {
                self.active = Some(name.clone());
            }
        }
    }
}

/// What a save does about a change to a host or login that another fjo removed meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// Save nothing, and say so.
    Refuse,
    /// Leave it out.
    Forget,
}

/// The text of `hosts.toml` at `path`, and whether there is one: none is no hosts.
fn on_disk(path: &Path) -> Result<(String, bool)> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok((text, true)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((String::new(), false)),
        Err(e) => Err(crate::error::local_failure(&format!("cannot read {}", path.display()), e)),
    }
}

/// What [`Hosts::save`] writes: [`HostsFile`] without the hosts adopted for one run.
#[derive(Serialize)]
struct SavedHosts<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<&'a HostKey>,
    #[serde(flatten)]
    extra: &'a toml::Table,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hosts: Vec<&'a HostEntry>,
}

/// What a [`NamedHost`] is to the hosts fjo knows.
enum Found<'a> {
    Known(&'a HostEntry),
    /// Known, but reached over the other of `http` and `https`.
    OtherScheme(&'a HostEntry),
    Unknown,
}

/// The parsed `hosts.toml`, plus the warnings gathered while loading it.
pub struct Hosts {
    path: PathBuf,
    data: HostsFile,
    /// The file's text as it was read or last written: what `data` differs in is what a save
    /// applies. It can hold tokens.
    loaded: SecretString,
    /// Logins made in this run: saved even if the file lost them since it was read.
    made: Vec<(HostKey, String)>,
    warnings: Vec<ErrorKind>,
    dirty: bool,
    save_failed: bool,
}

impl Hosts {
    pub fn load(env: &dyn Env) -> Result<Self> {
        Self::load_from_dir(&super::config_dir(env)?)
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        Self::load_at(&dir.join(HOSTS_FILE))
    }

    /// A missing file means "no hosts configured yet", not an error — the remedy for that
    /// is `fjo auth login`, which the [`ErrorKind::NoHostConfigured`] renderer prints.
    pub fn load_at(path: &Path) -> Result<Self> {
        let mut warnings = Vec::new();
        let (text, there) = on_disk(path)?;
        if there {
            warnings.extend(permission_warning(path));
        }
        let data = HostsFile::read(path, &text, &mut warnings)?;
        Ok(Self {
            path: path.to_owned(),
            data,
            loaded: text.into(),
            made: Vec::new(),
            warnings,
            dirty: false,
            save_failed: false,
        })
    }

    /// An empty in-memory set of hosts, for tests and for the first `auth login`.
    pub fn empty_at(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            data: HostsFile::default(),
            loaded: String::new().into(),
            made: Vec::new(),
            warnings: Vec::new(),
            dirty: false,
            save_failed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Non-fatal problems found while loading: [`ErrorKind::CredFilePermissions`], and an
    /// [`ErrorKind::Warning`] for each saved name fjo can use only in part. The caller renders
    /// these as warnings; failing would lock a user out of their own tool over a file mode they can
    /// fix in one command.
    pub fn warnings(&self) -> &[ErrorKind] {
        &self.warnings
    }

    pub fn take_warnings(&mut self) -> Vec<ErrorKind> {
        std::mem::take(&mut self.warnings)
    }

    /// Whether anything changed since load. Lets the binary call
    /// [`Hosts::save_if_dirty`] unconditionally without rewriting the file (and resetting
    /// its mtime) on every invocation.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn save_if_dirty(&mut self) -> Result<()> {
        if self.dirty { self.save() } else { Ok(()) }
    }

    /// [`Hosts::save_if_dirty`] for what a command writes down on its way, such as a renewed
    /// token: a host or login another fjo logged out meanwhile stays out, and that is no failure.
    pub fn save_in_passing(&mut self) -> Result<()> {
        if self.dirty { self.write(Gone::Forget) } else { Ok(()) }
    }

    /// Have the next saves keep `login` on `host` even if another fjo removed one or both since
    /// the file was read: the user just logged in.
    pub fn logged_in(&mut self, host: &HostKey, login: &str) {
        self.made.push((host.clone(), login.to_owned()));
    }

    /// Writes `hosts.toml` at mode 0600: as it is on disk now, with what was changed here since it
    /// was read. What another fjo saved meanwhile stays. An error, with nothing written, when it
    /// removed the host or login a change here is about.
    ///
    /// Always 0600, even when no token is stored in the file: whether one *will* be is a
    /// function of a later `--insecure-storage`, and a file that is sometimes 0644 and
    /// sometimes 0600 is a file whose mode nobody can reason about.
    ///
    /// Because the write goes through a fresh 0600 temporary file plus `rename`, any save
    /// also *repairs* a file that had been left group- or world-readable — so the warning
    /// from [`Hosts::warnings`] has a one-command remedy (`fjo auth switch`, or any command
    /// that touches the file).
    pub fn save(&mut self) -> Result<()> {
        self.write(Gone::Refuse)
    }

    /// An error when the file is a link to one fjo may not change, as a save would find: for a
    /// command that does something first which only the save completes.
    pub fn may_save(&self) -> Result<()> {
        save::may_save(&self.path)
    }

    /// Why a save would fail, as far as looking can tell; [`Hosts::may_save`] tries it.
    pub fn unsaveable(&self) -> Option<save::Unsaveable> {
        save::refusal(&self.path)
    }

    /// The saved names that are for an instance saved before them under another, each with that
    /// other. The one to keep is the active host's.
    pub fn saved_twice(&self) -> Vec<SavedTwice<'_>> {
        let hosts = &self.data.hosts;
        let is_active = |h: &HostEntry| self.data.active.as_ref() == Some(&h.name);
        let pairs = hosts.iter().enumerate().filter_map(|(i, second)| {
            let first = hosts[..i].iter().find(|h| h.address().is(&second.address()))?;
            Some(if is_active(second) { (second, first) } else { (first, second) })
        });
        pairs.map(|(keep, drop)| SavedTwice { keep, drop }).collect()
    }

    /// Whether another fjo logged `login` out of `host`, saved in `hosts.toml` when this run read
    /// it: it is no longer in the file. A host adopted from the environment never was.
    pub fn logged_out_meanwhile(&self, host: &HostKey, login: &str) -> Result<bool> {
        if self.get(host).is_none_or(|h| h.origin == Origin::Env) {
            return Ok(false);
        }
        let now = Self::load_at(&self.path)?;
        Ok(now.get(host).is_none_or(|h| h.login(login).is_none()))
    }

    /// Whether a save failed in this run. What a command writes down in passing is not tried
    /// again then, to fail the same way.
    pub fn save_failed(&self) -> bool {
        self.save_failed
    }

    fn write(&mut self, gone: Gone) -> Result<()> {
        let wrote = self.try_write(gone);
        self.save_failed = wrote.is_err();
        wrote
    }

    fn try_write(&mut self, gone: Gone) -> Result<()> {
        let ours = self.data.to_text()?;
        let _lock = save::lock(&self.path, save::PATIENCE)?;
        let (theirs, _) = on_disk(&self.path)?;
        let text = match theirs == self.loaded.expose_secret() {
            true => None,
            false => Some(self.onto(&ours, &theirs, gone)?),
        };
        let text = text.as_deref().unwrap_or(&ours);
        // Nothing to write is nothing to be refused, for a file that is not fjo's to change.
        if text != theirs || permission_warning(&self.path).is_some() {
            write_atomic(&self.path, text, Some(0o600))?;
        }
        self.loaded = ours.into();
        self.dirty = false;
        Ok(())
    }

    /// `theirs`, the file as it is now, with what this run changed to come to `ours`.
    fn onto(&self, ours: &str, theirs: &str, gone: Gone) -> Result<String> {
        // Each as fjo reads it, so that what reading alone changes is no difference.
        let read = |text: &str| HostsFile::read(&self.path, text, &mut Vec::new());
        let (mut base, mut ours, theirs) =
            (read(self.loaded.expose_secret())?, read(ours)?, read(theirs)?);
        for (host, login) in &self.made {
            let made = |l: &Login| self.made.iter().any(|(h, u)| h == host && *u == l.user);
            let there = theirs.hosts.iter().find(|h| h.name == *host);
            if there.is_some_and(|h| h.login(login).is_some()) {
                continue;
            }
            // As if new here, which nothing in the file can have removed.
            if there.is_none() {
                base.hosts.retain(|h| h.name != *host);
                let ours = ours.hosts.iter_mut().filter(|h| h.name == *host);
                ours.for_each(|h| h.logins.retain(made));
            }
            let base = base.hosts.iter_mut().filter(|h| h.name == *host);
            base.for_each(|h| h.logins.retain(|l| l.user != *login));
        }
        let (table, mut lost) =
            save::merged(&base.to_table()?, &ours.to_table()?, theirs.to_table()?);
        let mut file = HostsFile::of(table, &mut Vec::new())
            .map_err(|e| local_failure("cannot save hosts.toml", e.message()))?;
        // A login is made to be used, so what it chose holds even where it was chosen before.
        if let Some((host, _)) = self.made.last() {
            let chosen = |f: &HostsFile| f.hosts.iter().position(|h| h.name == *host);
            if let (Some(here), Some(there)) = (chosen(&ours), chosen(&file)) {
                file.hosts[there].active_login.clone_from(&ours.hosts[here].active_login);
                if ours.active.as_ref() == Some(host) {
                    file.active.clone_from(&ours.active);
                }
            }
        }
        lost.extend(file.settle_choices(&base, &ours));
        if !lost.is_empty() && gone == Gone::Refuse {
            return Err(local_failure(
                "nothing was saved",
                format!("another fjo logged out {} meanwhile", lost.join(", ")),
            ));
        }
        file.to_text()
    }

    // ---------------------------------------------------------------------------- hosts

    pub fn hosts(&self) -> &[HostEntry] {
        &self.data.hosts
    }

    /// The address of every known host: what a client is told so that it can tell its own
    /// instance's from another's ([`crate::http::ClientBuilder::neighbours`]).
    pub fn urls(&self) -> impl Iterator<Item = &str> {
        self.data.hosts.iter().map(|h| h.url.as_str())
    }

    /// Every saved host as a remote's URL is held against it: its name, and the one it goes by in
    /// SSH remotes.
    pub fn remote_targets(&self) -> Vec<RemoteTarget<'_>> {
        self.hosts()
            .iter()
            .map(|h| RemoteTarget { key: &h.name, ssh_host: h.settings.ssh_host.as_ref() })
            .collect()
    }

    pub fn keys(&self) -> Vec<HostKey> {
        self.data.hosts.iter().map(|h| h.name.clone()).collect()
    }

    /// The configured hosts as strings, for `UnknownHost { known }` — which exists so the
    /// error can suggest the host the user meant instead of just rejecting the one they typed.
    pub fn known(&self) -> Vec<String> {
        self.data.hosts.iter().map(|h| h.name.to_string()).collect()
    }

    pub fn get(&self, key: &HostKey) -> Option<&HostEntry> {
        self.data.hosts.iter().find(|h| &h.name == key)
    }

    pub fn get_mut(&mut self, key: &HostKey) -> Option<&mut HostEntry> {
        self.dirty = true;
        self.data.hosts.iter_mut().find(|h| &h.name == key)
    }

    pub fn contains(&self, key: &HostKey) -> bool {
        self.get(key).is_some()
    }

    /// Adds a host, or returns the existing one. Idempotent, because `auth login` against a
    /// host you already have must add a login rather than a duplicate host.
    ///
    /// A host already saved under any spelling of `input` ([`Hosts::typed`]) is that host,
    /// under the name it is saved as; a new one is saved as [`HostKey::parse`] spells it. One
    /// named over another scheme than it has takes that scheme from now on: this is how a host is
    /// moved to https.
    pub fn add_host(&mut self, input: &str) -> Result<&mut HostEntry> {
        // Another scheme named: the host takes it, and is otherwise the one saved.
        let (saved, moved) = match self.search_typed(input)? {
            Found::Known(h) => (Some(h.name.clone()), None),
            Found::OtherScheme(h) => {
                (Some(h.name.clone()), Some(HostEntry::from_input(input)?.url))
            }
            Found::Unknown => (None, None),
        };
        let at = saved.and_then(|name| self.data.hosts.iter().position(|h| h.name == name));
        self.dirty = true;
        let pos = match at {
            Some(pos) => {
                if let Some(url) = moved {
                    self.data.hosts[pos].url = url;
                }
                pos
            }
            None => {
                let entry = HostEntry::from_input(input)?;
                // Sorted so the file's diff is stable across `auth login` runs.
                self.data.hosts.sort_by(|a, b| a.name.cmp(&b.name));
                let pos = self.data.hosts.partition_point(|h| h.name < entry.name);
                self.data.hosts.insert(pos, entry);
                pos
            }
        };
        if self.data.active.is_none() {
            self.data.active = Some(self.data.hosts[pos].name.clone());
        }
        self.settle_active();
        // One adopted for this run is saved from here on: something is being kept under it.
        self.data.hosts[pos].origin = Origin::File;
        Ok(&mut self.data.hosts[pos])
    }

    /// Removes a host, the one entry saved under `key`, and everything under it. Moves `active` on if it named this host, however
    /// it spells it, so the file can never reference a host that is gone: to another name saved
    /// for the same instance when there is one ([`HostKey::same_host`]), the instance that was
    /// in use, else to the first host left.
    pub fn remove_host(&mut self, key: &HostKey) -> bool {
        // The one entry `key` names, as [`Hosts::get`] finds it, never every entry written with
        // that name: removing a host is how one of two of them is logged out.
        let Some(pos) = self.data.hosts.iter().position(|h| &h.name == key) else {
            return false;
        };
        let was_active = matches!(self.active(), Ok(Some(a)) if a == key);
        self.data.hosts.remove(pos);
        self.dirty = true;
        if was_active {
            let hosts = &self.data.hosts;
            let next = hosts
                .iter()
                .find(|h| h.name.same_host(key.as_str(), HostPart::Site))
                .or_else(|| hosts.first());
            self.data.active = next.map(|h| h.name.clone());
        }
        self.settle_active();
        true
    }

    /// The saved host `active` names, under its saved name, however `active` spells it
    /// ([`Hosts::typed`]). `Ok(None)` when it is unset or names no saved host; refused when it
    /// names an instance saved twice.
    pub fn active(&self) -> Result<Option<&HostKey>> {
        let Some(active) = &self.data.active else { return Ok(None) };
        Ok(self.typed(active.as_str())?.map(|h| &h.name))
    }

    /// Rewrites `active` to the saved name of the host it names, on a write that already changes
    /// the file (a login, a switch, a logout) and never on a load. Left as written when it names
    /// no saved host, or an instance saved twice, which looking it up reports.
    fn settle_active(&mut self) {
        let Some(active) = &self.data.active else { return };
        if let Ok(Some(h)) = self.typed(active.as_str())
            && &h.name != active
        {
            self.data.active = Some(h.name.clone());
            self.dirty = true;
        }
    }

    pub fn set_active(&mut self, key: &HostKey) -> Result<()> {
        if !self.contains(key) {
            return Err(self.unknown_host(key.as_str()));
        }
        self.data.active = Some(key.clone());
        self.dirty = true;
        Ok(())
    }

    /// Records which credential store actually worked for this host, so the next invocation
    /// does not repeat a probe that failed.
    ///
    /// The environment is never recorded: a variable set for one command says nothing about the
    /// next, and a cached `env` would keep the stored credentials from being read at all.
    pub fn set_cached_store(&mut self, key: &HostKey, store: CredentialStore) {
        if store != CredentialStore::Env
            && let Some(h) = self.data.hosts.iter_mut().find(|h| &h.name == key)
            && h.credential_store != Some(store)
        {
            h.credential_store = Some(store);
            self.dirty = true;
        }
    }

    pub fn cached_store(&self, key: &HostKey) -> Option<CredentialStore> {
        self.get(key).and_then(|h| h.credential_store)
    }

    // ------------------------------------------------------------------ instance settings

    /// `k`'s value on `key` as `config get` prints it (header values masked), or `None`.
    pub fn instance_get(&self, key: &HostKey, k: InstanceKey) -> Option<String> {
        self.get(key)?.settings.display(k)
    }

    /// Set `k` on `key` from `value` as typed. A path is resolved against `cwd` (the shell's
    /// directory) and stored absolute, after checking that it reads and parses, so a bad file
    /// is refused now rather than at the next request. `headers` takes `"Name: value"`, and
    /// `"Name:"` removes one.
    ///
    /// Returns the settings this cleared besides `k`, for the caller to say: a new
    /// `client_cert` clears the saved `client_key`, which belonged to the old certificate.
    pub fn instance_set(
        &mut self,
        key: &HostKey,
        k: InstanceKey,
        value: &str,
        cwd: &Path,
    ) -> Result<Vec<InstanceKey>> {
        let entry = self.get(key).ok_or_else(|| self.unknown_host(key.as_str()))?;
        let mut settings = entry.settings.clone();
        let mut cleared = Vec::new();
        let pem = || PemPath::resolve(Path::new(value.trim()), cwd);
        let refuse = |k: InstanceKey, path: &PemPath, reason: String| {
            usage(format!("{} for {k} cannot be used: {reason}", path.as_path().display()))
        };
        match k {
            InstanceKey::CaFile => {
                let path = pem()?;
                load_roots(path.as_path()).map_err(|why| refuse(k, &path, why))?;
                settings.ca_file = Some(path);
            }
            InstanceKey::ClientCert => {
                let path = pem()?;
                // Another certificate is checked alone: a saved `client_key` belonged to the
                // old one, so it is cleared rather than tried against the new one. The
                // certificate already stored keeps its key and is checked with it, unless it
                // was renewed in place and the key no longer fits: then the key is cleared, as
                // for another certificate. A file holding the key too must hold a usable pair;
                // one holding only the certificate waits for `client_key`, which checks the pair.
                let same = settings.client_cert.as_ref() == Some(&path);
                if !same && settings.client_key.take().is_some() {
                    cleared.push(InstanceKey::ClientKey);
                }
                let with_key = std::fs::read(path.as_path()).is_ok_and(|b| holds_private_key(&b));
                let check = |key: Option<&Path>| {
                    if key.is_some() || with_key {
                        load_identity(path.as_path(), key).map(drop)
                    } else {
                        load_roots(path.as_path()).map(drop).map_err(|reason| IdentityError {
                            key: k,
                            reason,
                            fault: IdentityFault::Unusable,
                        })
                    }
                };
                let stored = settings.client_key.clone();
                let checked = match stored.as_ref().map(PemPath::as_path).map(|p| check(Some(p))) {
                    // Renewed in place: the stored key no longer fits, and belonged to the old
                    // certificate. Anything else (the key unreadable, encrypted, not PEM) is
                    // refused, and the key kept.
                    Some(Err(e)) if e.fault == IdentityFault::Mismatch => {
                        settings.client_key = None;
                        cleared.push(InstanceKey::ClientKey);
                        check(None)
                    }
                    Some(other) => other,
                    None => check(None),
                };
                let checked = checked.map_err(|e| e.reason);
                checked.map_err(|why| refuse(k, &path, why))?;
                settings.client_cert = Some(path);
            }
            InstanceKey::ClientKey => {
                let Some(cert) = settings.client_cert.clone() else {
                    return Err(usage(format!(
                        "client_key needs client_cert: set it first with {}",
                        command(
                            "config set client_cert /path/to/cert.pem",
                            Some(key.as_str()),
                            None
                        )
                    )));
                };
                let path = pem()?;
                load_identity(cert.as_path(), Some(path.as_path()))
                    .map_err(|e| refuse(k, &path, e.reason))?;
                settings.client_key = Some(path);
            }
            InstanceKey::Headers => {
                // `NAME:` takes out one that is only in the file, whatever its name.
                let unread = value.trim_end().ends_with(':')
                    && entry.unread.iter().any(|u| u.replaced_by(k, value));
                if !unread && settings.headers.remove_stored(value).is_none() {
                    settings.headers.set(value.parse::<HeaderSpec>()?);
                }
            }
            InstanceKey::Insecure => settings.insecure = value.parse::<Insecure>()?,
            InstanceKey::SshHost => {
                let name: SshHost = value.parse()?;
                self.free_ssh_host(key, &name)?;
                settings.ssh_host = Some(name);
            }
        }
        if let Some(entry) = self.get_mut(key) {
            entry.settings = settings;
            entry.unread.retain(|u| !u.replaced_by(k, value));
            // One without a certificate belonged to none that is known, so not to this one.
            let keys = entry.unread.len();
            if k == InstanceKey::ClientCert {
                entry.unread.retain(|u| u.key != InstanceKey::ClientKey);
            }
            if entry.unread.len() < keys {
                cleared.push(InstanceKey::ClientKey);
            }
        }
        Ok(cleared)
    }

    /// Refuse `name` as `key`'s `ssh_host` when another host goes by it: a remote on it could then
    /// be on either. Two names that differ in the port are two servers, and one without a port
    /// gives way to one with. Installs that share a hostname are told apart by one of them having
    /// it, so there it is refused only when another has it already.
    fn free_ssh_host(&self, key: &HostKey, name: &SshHost) -> Result<()> {
        let own = |k: &HostKey| k.same_host(name.host(), HostPart::Hostname);
        let shares = own(key);
        let taken = self.hosts().iter().filter(|h| &h.name != key).find_map(|h| {
            if h.settings.ssh_host.as_ref() == Some(name) {
                Some((h, "has that ssh_host"))
            } else if !shares && own(&h.name) {
                Some((h, "is on that host itself"))
            } else {
                None
            }
        });
        match taken {
            None => Ok(()),
            Some((other, why)) => Err(usage(format!(
                "{name} cannot be the ssh_host of {key}: {} {why}, and a remote on it could be on \
                 either. Give each a `Host` alias of its own in ~/.ssh/config",
                other.name
            ))),
        }
    }

    /// Set `client_cert` and `client_key` on `key` together, from paths as typed (resolved as
    /// [`Hosts::instance_set`] resolves them), after checking that they make a pair. Whatever
    /// key was stored before is replaced, so a certificate renewed in place with its new key is
    /// one step, not a certificate checked against the old key first. Nothing changes when the
    /// pair does not fit.
    pub fn instance_set_identity(
        &mut self,
        key: &HostKey,
        cert: &str,
        private_key: &str,
        cwd: &Path,
    ) -> Result<()> {
        if self.get(key).is_none() {
            return Err(self.unknown_host(key.as_str()));
        }
        let cert = PemPath::resolve(Path::new(cert.trim()), cwd)?;
        let private_key = PemPath::resolve(Path::new(private_key.trim()), cwd)?;
        let refuse = |k: InstanceKey, path: &PemPath, why: String| {
            usage(format!("{} for {k} cannot be used: {why}", path.as_path().display()))
        };
        // Each file for what it is first, so files given the wrong way round (which parse as one
        // PEM identity whichever comes first) are refused, each blamed for itself; then the pair.
        load_roots(cert.as_path()).map_err(|why| refuse(InstanceKey::ClientCert, &cert, why))?;
        let holds_key = std::fs::read(private_key.as_path())
            .map_err(|e| format!("cannot read it: {e}"))
            .and_then(|b| {
                holds_private_key(&b)
                    .then_some(())
                    .ok_or_else(|| "it holds no private key".to_owned())
            });
        holds_key.map_err(|why| refuse(InstanceKey::ClientKey, &private_key, why))?;
        load_identity(cert.as_path(), Some(private_key.as_path())).map_err(|e| {
            let path = match e.key {
                InstanceKey::ClientKey => &private_key,
                _ => &cert,
            };
            refuse(e.key, path, e.reason)
        })?;
        if let Some(entry) = self.get_mut(key) {
            entry.settings.client_cert = Some(cert);
            entry.settings.client_key = Some(private_key);
            entry
                .unread
                .retain(|u| !matches!(u.key, InstanceKey::ClientCert | InstanceKey::ClientKey));
        }
        Ok(())
    }

    /// Remove `k` from `key`, returning every key that was removed: unsetting `client_cert`
    /// also removes `client_key`, which means nothing without it. Empty when nothing was set.
    pub fn instance_unset(&mut self, key: &HostKey, k: InstanceKey) -> Result<Vec<InstanceKey>> {
        let known = self.known();
        let Some(entry) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost { given: key.to_string(), known }));
        };
        let settings = &mut entry.settings;
        let unread = &mut entry.unread;
        let mut removed = Vec::new();
        let mut take = |k: InstanceKey, had: bool| {
            // One left out on load is in the file all the same.
            let kept = unread.len();
            unread.retain(|u| u.key != k);
            if had || unread.len() < kept {
                removed.push(k);
            }
        };
        match k {
            InstanceKey::CaFile => take(k, settings.ca_file.take().is_some()),
            InstanceKey::ClientCert => {
                take(k, settings.client_cert.take().is_some());
                take(InstanceKey::ClientKey, settings.client_key.take().is_some());
            }
            InstanceKey::ClientKey => take(k, settings.client_key.take().is_some()),
            InstanceKey::Headers => {
                take(k, !std::mem::take(&mut settings.headers).is_empty());
            }
            InstanceKey::Insecure => {
                take(k, !std::mem::take(&mut settings.insecure).is_verify());
            }
            InstanceKey::SshHost => take(k, settings.ssh_host.take().is_some()),
        }
        if !removed.is_empty() {
            self.dirty = true;
        }
        Ok(removed)
    }

    // --------------------------------------------------------------------------- logins

    /// Adds or updates a login. The first login on a host becomes its active one.
    /// Write (or clear) the web-session document for a login that already exists.
    ///
    /// Separate from [`Hosts::add_login`] rather than a fifth parameter on it: that function is
    /// about establishing an identity and its API token, and every one of its existing callers
    /// would have to pass a `None` for a slot it has no opinion about.
    ///
    /// Returns `false` when the login is not present, which the caller turns into its own error;
    /// creating one here would let a failed web login leave an identity behind.
    pub fn set_web_session(
        &mut self,
        key: &HostKey,
        user: &str,
        session: Option<SecretString>,
    ) -> bool {
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return false;
        };
        let Some(login) = host.logins.iter_mut().find(|l| l.user == user) else {
            return false;
        };
        login.web_session = session;
        self.dirty = true;
        true
    }

    pub fn add_login(
        &mut self,
        key: &HostKey,
        user: &str,
        token: Option<SecretString>,
        scopes: Vec<Scope>,
        kind: Option<&str>,
    ) -> Result<()> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost { given: key.to_string(), known }));
        };
        match host.login_mut(user) {
            Some(l) => {
                if token.is_some() {
                    l.token = token;
                }
                // A new credential has nothing of the one it replaces: `kind` is said of it, and
                // scopes nobody named are not known, so the old token's do not stand for them.
                if kind.is_some() || !scopes.is_empty() {
                    l.scopes = scopes;
                }
                if kind.is_some() {
                    l.kind = kind.map(str::to_owned);
                }
            }
            None => {
                host.logins.push(Login {
                    token,
                    scopes,
                    kind: kind.map(str::to_owned),
                    ..Login::new(user)
                });
                host.logins.sort_by(|a, b| a.user.cmp(&b.user));
            }
        }
        if host.active_login.is_none() {
            host.active_login = Some(user.to_owned());
        }
        self.dirty = true;
        Ok(())
    }

    /// Removes a login. If it was the active one, the next remaining login takes over — a
    /// host with logins but no active login would make every later command fail with a
    /// message about authentication rather than about the logout that caused it.
    pub fn remove_login(&mut self, key: &HostKey, user: &str) -> Result<bool> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost { given: key.to_string(), known }));
        };
        let before = host.logins.len();
        host.logins.retain(|l| l.user != user);
        let removed = host.logins.len() != before;
        if removed {
            self.dirty = true;
            if host.active_login.as_deref() == Some(user) {
                host.active_login = host.logins.first().map(|l| l.user.clone());
            }
            self.settle_active();
        }
        Ok(removed)
    }

    /// Makes `user` the active login on `key`.
    pub fn select_login(&mut self, key: &HostKey, user: &str) -> Result<()> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost { given: key.to_string(), known }));
        };
        if host.login(user).is_none() {
            let have: Vec<&str> = host.logins.iter().map(|l| l.user.as_str()).collect();
            return Err(usage(format!(
                "no login {user:?} on {key}; configured logins: {}",
                if have.is_empty() { "(none)".to_owned() } else { have.join(", ") }
            )));
        }
        host.active_login = Some(user.to_owned());
        self.dirty = true;
        self.settle_active();
        Ok(())
    }

    /// The login a command acts as on `key`, `None` when there is none to act as: `--login`
    /// (`flag`), else the one `$FJO_USER` or `$FORGEJO_USER` names, else [`Hosts::resolve_login`]'s.
    ///
    /// The one decision for the credential and for the repository. A name that is none of the
    /// host's logins is an error, never the active login instead. On a host with no saved login
    /// the variable selects nothing: a job has only a token, which says itself whose it is.
    pub fn login_for(
        &self,
        key: &HostKey,
        flag: Option<&str>,
        env: &dyn Env,
    ) -> Result<Option<String>> {
        if flag.is_some() {
            return self.resolve_login(key, flag).map(Some);
        }
        let Some((var, name)) = self.login_variable(key, env) else {
            return Ok(self.resolve_login(key, None).ok());
        };
        self.resolve_login(key, Some(&name)).map(Some).map_err(|mut e| {
            if let ErrorKind::UnknownLogin { var: from, .. } = &mut *e.kind {
                *from = Some(var);
            }
            e
        })
    }

    /// The variable that names the login on `key` where `--login` does not, and what it says.
    pub fn login_variable(&self, key: &HostKey, env: &dyn Env) -> Option<(&'static str, String)> {
        let _saved = self.get(key).filter(|h| !h.logins.is_empty())?;
        ["FJO_USER", "FORGEJO_USER"].into_iter().find_map(|var| Some((var, env.get(var)?)))
    }

    /// The login `requested`, or the host's `active_login`, or the only login if there is exactly
    /// one, or [`ErrorKind::NotAuthenticated`].
    pub fn resolve_login(&self, key: &HostKey, requested: Option<&str>) -> Result<String> {
        let host = self.get(key).ok_or_else(|| self.unknown_host(key.as_str()))?;
        if let Some(u) = requested {
            return match host.login(u) {
                Some(l) => Ok(l.user.clone()),
                None => Err(Error::new(ErrorKind::UnknownLogin {
                    host: key.to_string(),
                    login: u.to_owned(),
                    var: None,
                    known: host.logins.iter().map(|l| l.user.clone()).collect(),
                })),
            };
        }
        if let Some(active) = &host.active_login
            && host.login(active).is_some()
        {
            return Ok(active.clone());
        }
        match host.logins.as_slice() {
            [only] => Ok(only.user.clone()),
            _ => Err(self.not_logged_in(key)),
        }
    }

    // -------------------------------------------------------------------------- resolve

    /// The effective host: `--host` → `$FJO_HOST` → `$FORGEJO_HOST` → `active` → the only
    /// configured host.
    ///
    /// `$FJO_HOST` is accepted alongside `$FORGEJO_HOST` for consistency with the
    /// `FJO_*`-then-`FORGEJO_*` pattern used for `FJO_TOKEN` and `FJO_REPO`.
    ///
    /// Falling back to the sole configured host when `active` is unset is safe precisely
    /// because it is unambiguous; with two or more hosts we refuse rather than guess, since
    /// guessing means running an admin command against the wrong instance.
    pub fn resolve_host(&self, flag: Option<&str>, env: &dyn Env) -> Result<HostKey> {
        let given = flag
            .map(str::to_owned)
            .or_else(|| env.get("FJO_HOST"))
            .or_else(|| env.get("FORGEJO_HOST"));

        if let Some(given) = given {
            return self.lookup(&given);
        }
        if let Some(a) = self.active()? {
            return Ok(a.clone());
        }
        match self.data.hosts.as_slice() {
            [only] => Ok(only.name.clone()),
            _ => Err(Error::new(ErrorKind::NoHostConfigured)),
        }
    }

    /// Adopt an explicitly named host that is not in `hosts.toml`, when a token is available
    /// from the environment. Returns the adopted key, if any.
    ///
    /// Call this *before* [`Hosts::resolve_host`]. It exists to make the CI pattern work with no
    /// configuration file at all:
    ///
    /// ```text
    /// FORGEJO_HOST=git.example.org FORGEJO_TOKEN=... fjo api user
    /// ```
    ///
    /// `gh` supports exactly this via `GH_HOST` + `GH_TOKEN`, and it is how nearly every CI job
    /// authenticates. Without it, talking to a host named on the command line would first
    /// require `fjo auth login` to write a credential file inside a throwaway container —
    /// which is both absurd and, on a container with no keyring, another failure to explain.
    ///
    /// Two deliberate limits:
    ///
    /// - **A token or a web session must already be in the environment.** Adopting a host we have no credential
    ///   for would only convert a clear "not one of your configured hosts" into a confusing
    ///   401 later.
    /// - **The entry is never persisted.** It is marked adopted, and a save made for any other
    ///   reason leaves it out, so a one-off `--host` cannot silently accumulate junk in the
    ///   user's `hosts.toml`.
    pub fn adopt_env_host(&mut self, flag: Option<&str>, env: &dyn Env) -> Result<Option<HostKey>> {
        let Some(given) = flag
            .map(str::to_owned)
            .or_else(|| env.get("FJO_HOST"))
            .or_else(|| env.get("FORGEJO_HOST"))
        else {
            return Ok(None);
        };

        if self.typed(&given)?.is_some() {
            return Ok(None);
        }
        if !super::secrets::env_holds_token(env) && !super::secrets::env_holds_web_session(env) {
            return Ok(None);
        }

        // `from_input` already chooses the scheme, and is tested for it, so that decision
        // stays in exactly one place.
        let mut entry = HostEntry::from_input(&given)?;
        let key = entry.name.clone();
        // The login is unknown until we ask the API; the token carries its own identity.
        entry.active_login = None;
        entry.credential_store = Some(CredentialStore::Env);
        entry.origin = Origin::Env;
        self.data.hosts.push(entry);
        // Deliberately NOT setting `dirty`: ephemeral means ephemeral.
        Ok(Some(key))
    }

    /// Longest-prefix match of `(authority, path)` against the configured hosts.
    ///
    /// Returns the matching host and the *remainder* of the path. Longest-prefix, not first
    /// match, because one authority can host several Forgejo instances at different
    /// prefixes; matching `example.org` before `example.org/forgejo` would route a request
    /// to whichever happened to be listed first.
    ///
    /// This runs **before** any `owner/name` split. The tempting shortcut — take the last
    /// two path segments — works by accident for subpath installs and breaks on trailing
    /// slashes and on nested groups.
    ///
    /// Refused, as [`Hosts::find`] refuses it, when the instance matched is saved twice.
    pub fn match_prefix<'a>(
        &'a self,
        authority: &str,
        path: &str,
    ) -> Result<Option<(&'a HostEntry, String)>> {
        let segments: Vec<&str> = split_segments(path);
        let candidates =
            self.data.hosts.iter().filter(|h| h.name.same_host(authority, HostPart::Authority));
        let candidates = candidates.map(|h| (&h.name, h.name.read_subpath()));

        let Some((key, skip)) = longest_subpath_prefix(candidates, &segments) else {
            return Ok(None);
        };
        Ok(self.find(key.as_str())?.map(|h| (h, segments[skip..].join("/"))))
    }

    /// The saved host `input` names, as someone typed it (`--host`, `$FJO_HOST`, `active`,
    /// `fjo config --host`): the host saved under exactly that name, else the one it names by
    /// scheme, host, port and path ([`NamedHost`]). Refused when fjo reaches that host over
    /// another scheme than the one typed.
    ///
    /// The one reading of a typed host. Exactly the saved name first, so every saved name
    /// selects its own entry, the name the commands fjo prints carry: one that no longer reads
    /// as a host, and either of two names saved for the one instance, which is how one of them
    /// is logged out. Every per-host thing is then kept under the entry's
    /// [`name`](HostEntry::name), as saved.
    pub fn typed(&self, input: &str) -> Result<Option<&HostEntry>> {
        match self.search_typed(input)? {
            Found::Known(h) => Ok(Some(h)),
            Found::OtherScheme(h) => Err(other_scheme(&crate::http::redact::typed(input), h)),
            Found::Unknown => Ok(None),
        }
    }

    fn search_typed(&self, input: &str) -> Result<Found<'_>> {
        let exact = input.trim();
        let saved = self.data.hosts.iter().find(|h| h.name.as_str() == exact);
        if let Some(h) = saved.or_else(|| self.shown_as(exact)) {
            return Ok(Found::Known(h));
        }
        NamedHost::parse(input).map_or(Ok(Found::Unknown), |named| self.search(&named))
    }

    /// What `named` is to the saved hosts. Of two hosts a port without a scheme reaches, the one
    /// that has exactly this name, else the one this is the usual spelling of.
    fn search(&self, named: &NamedHost) -> Result<Found<'_>> {
        let hosts = self.data.hosts.iter();
        let path = named.key.subpath();
        let there = hosts.clone().filter(|h| h.name.as_read().subpath() == path);
        let there: Vec<_> = there.filter(|h| named.reaches(&h.address())).collect();
        let usual = there.iter().find(|h| h.name.as_read() == named.key);
        if let Some(h) = usual.or_else(|| there.first()) {
            return self.once(h).map(Found::Known);
        }
        let mut other = hosts.filter(|h| h.name.same_host(named.key.as_str(), HostPart::Site));
        Ok(other.next().map_or(Found::Unknown, Found::OtherScheme))
    }

    /// The key of the known host `named` is.
    pub fn resolve(&self, named: &NamedHost) -> Result<HostKey> {
        match self.search(named)? {
            Found::Known(h) => Ok(h.name.clone()),
            Found::OtherScheme(h) => Err(other_scheme(&named.to_string(), h)),
            Found::Unknown => Err(self.unknown_host(&named.to_string())),
        }
    }

    /// The key of the known host `repo` is on, or `None` when it does not name one.
    ///
    /// The host and its path prefix are told from the owner as they are for a remote: by the
    /// longest prefix a known host has, never by counting segments. What is left has to be the
    /// owner and the name exactly, so a repository of one instance is never looked up on another
    /// that shares the address.
    pub fn resolve_repo(&self, repo: &RepoRef) -> Result<Option<HostKey>> {
        let Some(named) = &repo.host else { return Ok(None) };
        let mut segments = split_segments(named.key.subpath());
        segments.extend([repo.slug.owner.as_str(), repo.slug.name.as_str()]);
        let there = self.data.hosts.iter().filter(|h| named.reaches(&h.address()));
        let candidates = there.clone().map(|h| (&h.name, h.name.read_subpath()));
        match longest_subpath_prefix(candidates, &segments) {
            Some((key, skip)) if segments.len() != skip + 2 => Err(usage(format!(
                "{repo} is not a repository on {key}: after that address comes {}, where \
                 owner/name belongs",
                segments[skip..].join("/")
            ))),
            // Exactly a saved name is that entry, as for a typed host ([`Hosts::typed`]).
            _ => match there.clone().find(|h| h.name.as_str() == named.typed) {
                Some(h) => Ok(Some(h.name.clone())),
                None => self.resolve(named).map(Some),
            },
        }
    }

    /// The one saved host kept with credentials in its name whose name, as printed (masked),
    /// is `shown`: what the commands fjo prints for it carry. `None` when no host, or more
    /// than one, prints so.
    fn shown_as(&self, shown: &str) -> Option<&HostEntry> {
        shown_as(&self.data.hosts, shown)
    }

    /// The saved host `seen` names, however either is spelled: `seen` (a remote's host, git's
    /// `host=`, a host matched from one) and each saved name are compared through
    /// [`HostKey::same_host`], so `bücher.example` finds a host saved as `xn--bcher-kva.example`
    /// and `127.0.0.1` one saved as `0x7f.1`. The entry keeps its saved name, which is what
    /// every credential is filed under. `Ok(None)` when no saved host is that one, `seen`
    /// unreadable as a host among them. A typed host is read by [`Hosts::typed`], which
    /// takes a saved name as it is before this.
    ///
    /// Two saved names for the one instance are refused here, when that instance is looked up,
    /// and not on load: every other host still works, and a usage error naming both says how to
    /// remove either. Picking one would reach the instance with whichever credentials came
    /// first.
    pub fn find(&self, seen: &str) -> Result<Option<&HostEntry>> {
        let mut found = self.data.hosts.iter();
        match found.find(|h| h.name.same_host(seen, HostPart::Site)) {
            Some(first) => self.once(first).map(Some),
            None => Ok(None),
        }
    }

    /// Whether two saved names are for the same instance.
    pub fn same_instance(&self, a: &HostKey, b: &HostKey) -> bool {
        a == b
            || matches!((self.get(a), self.get(b)), (Some(a), Some(b)) if a.address().is(&b.address()))
    }

    /// `host`, unless another saved name is for the same instance.
    fn once<'a>(&'a self, host: &'a HostEntry) -> Result<&'a HostEntry> {
        let at = host.address();
        let other = self.data.hosts.iter().find(|h| h.name != host.name && h.address().is(&at));
        let Some(second) = other else { return Ok(host) };
        let named = |h: &HostEntry| h.name.to_string();
        let (a, b) = (named(host), named(second));
        Err(usage(format!(
            "hosts.toml has both '{a}' and '{b}' for the same instance; keep either and \
             log out every login of the other. To keep '{a}': {}. To keep '{b}': {}",
            logouts_to_keep(host, second),
            logouts_to_keep(second, host),
        )))
    }

    /// [`Hosts::typed`], with a host it does not find refused: as not a host when `given` does
    /// not read as one, else as [`ErrorKind::UnknownHost`], which lists the saved ones.
    pub fn lookup(&self, given: &str) -> Result<HostKey> {
        match self.typed(given)? {
            Some(h) => Ok(h.name.clone()),
            None => Err(self.unknown_host(&NamedHost::parse(given)?.to_string())),
        }
    }

    /// [`Hosts::find`], with a host it does not find refused as [`ErrorKind::UnknownHost`]: for
    /// a host matched from a remote, which names the instance and so is refused when it is saved
    /// twice, even when it is one of the saved names.
    pub fn lookup_seen(&self, seen: &str) -> Result<HostKey> {
        match self.find(seen)? {
            Some(h) => Ok(h.name.clone()),
            None => Err(self.unknown_host(seen)),
        }
    }

    /// The name of `config.toml`'s per-host section for `input`, as typed: a saved host's name
    /// as saved ([`Hosts::typed`]), so a setting written for it is the one read for it under
    /// any spelling; for a host that is not saved, its shortest spelling, which has the scheme
    /// when fjo would use the other one (`http://git.lan`, but `git.lan` for `https://git.lan`).
    pub fn config_key(&self, input: &str) -> Result<HostKey> {
        match self.typed(input)? {
            Some(h) => Ok(h.name.clone()),
            None => NamedHost::parse(input).map(|named| HostKey(named.to_string())),
        }
    }

    /// Whether a `config.toml` section named `section` is about another address than the host of
    /// that name, given without a scheme, is reached at.
    pub(crate) fn is_elsewhere(&self, section: &str) -> bool {
        match self.search_typed(section) {
            Ok(Found::OtherScheme(_)) => true,
            Ok(Found::Unknown) => {
                NamedHost::parse(section).is_ok_and(|named| named.to_string().contains("://"))
            }
            Ok(Found::Known(_)) | Err(_) => false,
        }
    }

    /// The saved host `section` names over a scheme fjo does not reach it over, so that nothing
    /// written there applies to it.
    pub(crate) fn meant_by(&self, section: &str) -> Option<&HostEntry> {
        match self.search_typed(section) {
            Ok(Found::OtherScheme(h)) => Some(h),
            _ => None,
        }
    }

    /// [`ErrorKind::NotAuthenticated`] for `key`, for a failure found before any request, whose
    /// link to where a token is made is then to this host.
    pub fn not_logged_in(&self, key: &HostKey) -> Error {
        let mut e = Error::new(ErrorKind::NotAuthenticated { host: key.to_string() });
        e.ctx.web_root = self.get(key).map(|h| crate::http::redact::without_credentials(&h.url));
        e
    }

    fn unknown_host(&self, given: &str) -> Error {
        Error::new(ErrorKind::UnknownHost { given: given.to_owned(), known: self.known() })
    }
}

/// A host named over a scheme that is not the one fjo reaches it over.
fn other_scheme(given: &str, host: &HostEntry) -> Error {
    let (key, url) = (&host.name, crate::http::redact::typed(&host.url));
    usage(format!(
        "{given} is not how fjo reaches {key}, which it knows as {url}; name it {url} to use that \
         address, or run `{}` to change it",
        Command::new("auth login").with_host(given)
    ))
}

/// [`Hosts::shown_as`], over `hosts`.
fn shown_as<'a>(hosts: &'a [HostEntry], shown: &str) -> Option<&'a HostEntry> {
    let mut found =
        hosts.iter().filter(|h| h.name.holds_credentials() && h.name.to_string() == shown);
    match (found.next(), found.next()) {
        (Some(h), None) => Some(h),
        _ => None,
    }
}

/// [`logout_commands`] for `entry`, one of `hosts`, when they select it: always, unless its name
/// holds credentials and is printed masked alike with another's, which nothing typed can tell
/// apart. Empty then.
fn selecting_logouts(hosts: &[HostEntry], entry: &HostEntry) -> Vec<String> {
    if entry.name.holds_credentials() && shown_as(hosts, &entry.name.to_string()).is_none() {
        return Vec::new();
    }
    logout_commands(entry)
}

/// The [`logout_commands`] of `drop` in a sentence, each in backticks, `` and ``-joined, and the
/// logins that `keep`, the entry of the same instance that stays, does not have.
fn logouts_to_keep(keep: &HostEntry, drop: &HostEntry) -> String {
    let logouts: Vec<String> = logout_commands(drop).iter().map(|c| format!("`{c}`")).collect();
    let only = drop.logins.iter().map(|l| l.user.as_str()).filter(|u| keep.login(u).is_none());
    let only: Vec<&str> = only.collect();
    let lost = match only.as_slice() {
        [] => String::new(),
        _ => format!(" ({} has no login {})", keep.name, only.join(", ")),
    };
    logouts.join(" and ") + &lost
}

/// One instance saved under two names.
#[derive(Debug)]
pub struct SavedTwice<'a> {
    /// The active host's entry, or the first.
    keep: &'a HostEntry,
    drop: &'a HostEntry,
}

impl SavedTwice<'_> {
    /// The two names, the one to keep first.
    pub fn names(&self) -> (&HostKey, &HostKey) {
        (&self.keep.name, &self.drop.name)
    }

    /// Either way out, in a sentence.
    pub fn choice(&self) -> String {
        let (a, b) = (self.keep, self.drop);
        format!(
            "to keep {}: {}; to keep {}: {}",
            a.name,
            logouts_to_keep(a, b),
            b.name,
            logouts_to_keep(b, a)
        )
    }

    /// The commands that remove the second entry without asking, when all it has is on the first
    /// as well: the same settings, and of each login the same credentials. `None` when there is
    /// more, or a credential that is not in the file and so is not seen here.
    pub fn removal(&self) -> Option<Vec<String>> {
        let (keep, drop) = (self.keep, self.drop);
        let same = |a: &Option<SecretString>, b: &Option<SecretString>| matches!((a, b), (Some(a), Some(b)) if a.expose_secret() == b.expose_secret());
        let there = |l: &Login| {
            keep.login(&l.user).is_some_and(|k| {
                same(&l.token, &k.token)
                    && (l.web_session.is_none() || same(&l.web_session, &k.web_session))
            })
        };
        let settled =
            drop.settings == InstanceSettings::default() || drop.settings == keep.settings;
        let bare = drop.logins.is_empty() && drop.active_login.is_some();
        (settled && !bare && drop.logins.iter().all(there))
            .then(|| logout_commands(drop).into_iter().map(|c| format!("{c} --yes")).collect())
    }
}

/// The commands that remove `entry`: one `fjo auth logout` per login, each naming its host and
/// login quoted for a shell, the last login taking the entry with it; for an entry with no login,
/// the one `fjo auth logout --host` that removes it. Never empty.
fn logout_commands(entry: &HostEntry) -> Vec<String> {
    let logout = || Command::new("auth logout").for_another().with_host(&entry.name.to_string());
    if entry.logins.is_empty() {
        return vec![logout().to_string()];
    }
    entry.logins.iter().map(|l| logout().with_login(&l.user).to_string()).collect()
}

/// Splits a URL path into non-empty segments.
///
/// Dropping empty segments is what makes a trailing slash, a leading slash, and a doubled
/// slash all harmless — the three shapes that break "last two path segments" parsers.
pub fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Picks the candidate host whose subpath is the **longest** prefix of `segments`, and returns
/// how many segments it consumed.
///
/// Longest, not first: one authority can serve several Forgejo instances at different path
/// prefixes, and matching `example.org` ahead of `example.org/forgejo` would silently route
/// requests to the wrong instance. Shared by [`Hosts::match_prefix`],
/// [`crate::context::remote_url::resolve`] and [`crate::http::InstanceRoot`] so they cannot
/// drift — they differ only in how they filter candidates by authority. Each candidate comes with
/// its path prefix.
///
/// A path with a `.` or `..` in it matches nothing: `forgejo/../other/o/r` starts with `forgejo`
/// and is on the instance at `other`.
pub fn longest_subpath_prefix<T, S: AsRef<str>>(
    candidates: impl IntoIterator<Item = (T, S)>,
    segments: &[&str],
) -> Option<(T, usize)> {
    if segments.iter().any(|s| is_dot_segment(s)) {
        return None;
    }
    let mut best: Option<(T, usize)> = None;
    for (key, subpath) in candidates {
        let prefix = split_segments(subpath.as_ref());
        if segments.len() < prefix.len() || segments[..prefix.len()] != prefix[..] {
            continue;
        }
        if best.as_ref().is_none_or(|(_, n)| prefix.len() > *n) {
            best = Some((key, prefix.len()));
        }
    }
    best
}

impl std::fmt::Debug for Hosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hosts")
            .field("path", &self.path)
            .field("active", &self.data.active)
            .field("hosts", &self.data.hosts)
            .finish()
    }
}

/// Checks `hosts.toml`'s mode, and returns a warning rather than an error.
///
/// The condition is "any group or other bit is set", not "the mode is not exactly 0600".
/// A stricter mode such as 0400 is *safer*, and warning about it would train users to
/// ignore the warning that matters — the one that says another local account can read
/// their token.
fn permission_warning(path: &Path) -> Option<ErrorKind> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o7777;
        if mode & 0o077 != 0 {
            return Some(ErrorKind::CredFilePermissions { path: path.to_owned(), mode });
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_in_the_clear_except_to_this_machine() {
        for (host, clear) in [
            ("http://git.example.org", true),
            ("http://192.168.1.5:3000", true),
            ("git.example.org:80", true),
            ("https://git.example.org", false),
            ("git.example.org", false),
            ("http://localhost:3000", false),
            ("http://127.0.0.2:3000", false),
            ("http://[::1]:3000", false),
        ] {
            assert_eq!(HostEntry::from_input(host).unwrap().is_clear_text(), clear, "{host}");
        }
    }
    use crate::config::{MapEnv, PemPath};

    #[test]
    fn host_key_normalization() {
        let cases: &[(&str, &str)] = &[
            ("git.example.org", "git.example.org"),
            ("https://git.example.org/", "git.example.org"),
            // DNS is case-insensitive; the identity must not depend on typing.
            ("HTTPS://Git.Example.ORG", "git.example.org"),
            // A non-default port is part of the identity.
            ("http://localhost:3000", "localhost:3000"),
            // The default port of the scheme is not, and the other scheme's is.
            ("https://git.example.org:443", "git.example.org"),
            ("http://git.example.org:80", "git.example.org"),
            ("https://git.example.org:80", "git.example.org:80"),
            ("http://git.example.org:443", "git.example.org:443"),
            // With no scheme, the one fjo would use decides.
            ("git.example.org:443", "git.example.org"),
            ("git.example.org:80", "git.example.org"),
            ("localhost:80", "localhost"),
            ("localhost:443", "localhost:443"),
            // Subpath installs: the prefix IS the identity.
            ("https://example.org/forgejo", "example.org/forgejo"),
            ("https://example.org/forgejo/", "example.org/forgejo"),
            // Credentials never survive.
            ("https://user:tok@git.example.org", "git.example.org"),
            // Pasting the API base is the most common --host mistake.
            ("https://git.example.org/api/v1", "git.example.org"),
            ("https://example.org/forgejo/api/v1", "example.org/forgejo"),
        ];
        for (input, want) in cases {
            let got = HostKey::parse(input).unwrap();
            assert_eq!(got.as_str(), *want, "input {input:?}");
            assert!(!got.as_str().contains("tok"), "credentials leaked from {input:?}");
        }
    }

    /// Bug this prevents: a printed `--host h:3000` for a plain-http host, which a later run
    /// reads as `https://h:3000`, so the pasted command reconnects over another scheme. Only a
    /// host whose name alone reads back with another scheme is spelled as its whole address.
    #[test]
    fn a_host_is_addressed_by_name_unless_the_name_would_change_its_scheme() {
        let flag = |input: &str| HostEntry::from_input(input).unwrap().host_flag();
        assert_eq!(flag("http://h.example:3000").as_deref(), Some("http://h.example:3000"));
        assert_eq!(flag("http://h.example/forgejo").as_deref(), Some("http://h.example/forgejo"));
        assert_eq!(flag("https://h.example"), None);
        assert_eq!(flag("h.example"), None);
        // A local instance is plain http by default, so its name already says so.
        assert_eq!(flag("http://localhost:3000"), None);
        assert_eq!(flag("https://localhost:3000").as_deref(), Some("https://localhost:3000"));

        // The address finds the same saved host the name does.
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("http://h.example:3000").unwrap();
        let found = hosts.typed("http://h.example:3000").unwrap().map(|e| e.name.to_string());
        assert_eq!(found.as_deref(), Some("h.example:3000"));
    }

    #[test]
    fn host_key_parts() {
        let k = HostKey::parse("https://example.org:3000/forgejo/sub").unwrap();
        assert_eq!(k.authority(), "example.org:3000");
        assert_eq!(k.host(), "example.org");
        assert_eq!(k.port(), Some(3000));
        assert_eq!(k.subpath(), "forgejo/sub");

        let k = HostKey::parse("[::1]:3000").unwrap();
        assert_eq!(k.host(), "[::1]");
        assert_eq!(k.port(), Some(3000));
    }

    #[test]
    fn host_key_rejects_junk() {
        assert!(HostKey::parse("").is_err());
        assert!(HostKey::parse("host:notaport").is_err());
        assert!(HostKey::parse("host name").is_err());
        for dots in ["h/..", "https://h/forgejo/../other", "h/./x", "h/%2e%2E/x"] {
            assert!(HostKey::parse(dots).is_err(), "{dots}");
        }
    }

    /// Bug this prevents: `https://host:80`, `http://host:443` and `host` being one entry, so a
    /// token stored for one is sent to another, now or after `hosts.toml` is read back.
    #[test]
    fn a_port_that_is_not_the_schemes_default_survives_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut hosts = Hosts::empty_at(&path);
        let urls = ["http://a.example:443", "https://a.example", "https://b.example:80"];
        for url in urls {
            let key = hosts.add_host(url).unwrap().name.clone();
            hosts.add_login(&key, url, None, vec![], None).unwrap();
        }
        let active = HostKey::parse(urls[0]).unwrap();
        hosts.set_active(&active).unwrap();
        hosts.save().unwrap();
        let read = Hosts::load_at(&path).unwrap();
        for url in urls {
            let entry = read.get(&HostKey::parse(url).unwrap()).unwrap();
            assert_eq!(entry.url, url);
            assert_eq!(entry.logins[0].user, url);
        }
        assert_eq!(read.resolve_host(None, &super::super::MapEnv::new()).unwrap(), active);

        // By hand, with the default port written out: the same host as without it.
        let by_hand = "active = \"h.example:443\"\n[[hosts]]\nname = \"h.example:443\"\n\
                       url = \"https://h.example\"\n";
        std::fs::write(&path, by_hand).unwrap();
        let read = Hosts::load_at(&path).unwrap();
        let host = read.resolve_host(None, &super::super::MapEnv::new()).unwrap();
        assert_eq!(host.as_str(), "h.example");
    }

    /// Bug this prevents: a remote on `http://host:443` matched to the host saved as `host`, whose
    /// token would go to the other instance, and either name no longer finding its own.
    #[test]
    fn a_kept_port_tells_two_instances_apart_in_every_lookup() {
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        for url in ["https://a.example", "http://a.example:443"] {
            hosts.add_host(url).unwrap();
        }
        for (seen, url) in
            [("a.example", "https://a.example"), ("a.example:443", "http://a.example:443")]
        {
            let (by_prefix, _) = hosts.match_prefix(seen, "o/r").unwrap().unwrap();
            assert_eq!(by_prefix.url, url, "{seen}");
            assert_eq!(hosts.find(seen).unwrap().unwrap().url, url, "{seen}");
            assert_eq!(hosts.typed(seen).unwrap().unwrap().url, url, "{seen}");
        }
        assert_eq!(hosts.typed("A.Example:443").unwrap().unwrap().url, "https://a.example");
    }

    #[test]
    fn a_path_with_dot_segments_matches_no_host() {
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("https://example.org/forgejo").unwrap();
        assert!(hosts.match_prefix("example.org", "forgejo/o/r").unwrap().is_some());
        for path in ["forgejo/../other/o/r", "forgejo/%2e%2e/other/o/r", "forgejo/./o/r"] {
            assert!(hosts.match_prefix("example.org", path).unwrap().is_none(), "{path}");
        }
    }

    /// Bug this prevents: a host that does not parse quoted back with the password typed in it.
    #[test]
    fn a_refused_host_is_quoted_without_its_credentials() {
        for typed in [
            "https://user:hunter2-in-the-host@",
            "user:hunter2-in-the-host@:99999",
            "user:hunter2 and-more@h.test",
        ] {
            let e = HostKey::parse(typed).expect_err(typed).to_string();
            assert!(!e.contains("hunter2"), "{e}");
            assert!(e.contains("<redacted>@"), "{e}");
        }
    }

    /// Bug this prevents: a password with an `@` or a `?` in it splitting the authority in the
    /// wrong place, so part of it became the host; and one with a `/` in it read as a host and
    /// a path. The whole userinfo is dropped. A password with a `?`, a `#` or a `/` in it is one
    /// the standard reads as a port or a path, not what was typed, so it is refused and asked
    /// for percent-encoded (these were once read past, by a reading of fjo's own that no URL
    /// library shares); so is any `@` after the host, where a host has nothing to put one.
    #[test]
    fn host_key_drops_the_whole_userinfo_and_refuses_an_ambiguous_one() {
        for typed in [
            "https://u:P@ssW0rdQ@git.example.org",
            "u:Kx3v:Lm8Ty@git.example.org",
            "//u:Pq8x@ssW0rdQ@Git.Example.org/",
            "https://u:S3cr%3FtZq@git.example.org/",
        ] {
            assert_eq!(HostKey::parse(typed).expect(typed).as_str(), "git.example.org", "{typed}");
        }
        for typed in [
            "https://u:S3cr?tZq9@git.example.org/",
            "https://u:Hj4m#Kp2Wz@git.example.org?x=1",
            "https://u:Ab7k/Cd9Xy@git.example.org",
            "https://u:Pw3d@Qs5x/Ry7z@git.example.org",
            "https://Tk9Qm2/Xv7Lp@git.example.org",
            "Ab3q/Cd4w/Ef5z@git.example.org",
            "git.example.org/sub@x",
        ] {
            let e = HostKey::parse(typed).expect_err(typed).to_string();
            assert!(e.contains("%2F"), "{e}");
            for fragment in ["S3cr", "tZq9", "Hj4m", "Kp2Wz", "Ab7k", "Cd9Xy", "Pw3d", "Qs5x"] {
                assert!(!e.contains(fragment), "{e}");
            }
            for fragment in ["Ry7z", "Tk9Qm2", "Xv7Lp", "Ab3q", "Cd4w", "Ef5z"] {
                assert!(!e.contains(fragment), "{e}");
            }
        }
    }

    /// `add_host` hands back the host it was asked for, keeps the list sorted, and adds nothing
    /// for a host it already has; the first host added becomes active.
    #[test]
    fn add_host_returns_its_host_in_a_sorted_list_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        for input in ["m.example", "z.example", "a.example", "m.example"] {
            let name = h.add_host(input).unwrap().name.to_string();
            assert!(name.contains(input), "{input} -> {name}");
        }
        let names: Vec<String> = h.hosts().iter().map(|e| e.name.to_string()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(names.len(), 3);
        assert!(h.active().unwrap().is_some_and(|a| a.as_str().contains("m.example")));
    }

    #[test]
    fn two_logins_on_one_host() {
        // The case gh's host-keyed map cannot represent, and the reason for the named list.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let key = h.add_host("https://git.example.org").unwrap().name.clone();
        h.add_login(&key, "perf3ct", None, vec![], None).unwrap();
        h.add_login(&key, "ci-bot", None, vec![], None).unwrap();

        assert_eq!(h.get(&key).unwrap().logins.len(), 2);
        // The first login added became active.
        assert_eq!(h.resolve_login(&key, None).unwrap(), "perf3ct");
        h.select_login(&key, "ci-bot").unwrap();
        assert_eq!(h.resolve_login(&key, None).unwrap(), "ci-bot");
        // An explicit --login still wins.
        assert_eq!(h.resolve_login(&key, Some("perf3ct")).unwrap(), "perf3ct");
        assert!(h.resolve_login(&key, Some("nobody")).is_err());
    }

    #[test]
    fn round_trip_preserves_two_logins_and_the_active_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        let key = h.add_host("localhost:3000").unwrap().name.clone();
        h.add_login(&key, "b", None, vec!["read:repository".into()], None).unwrap();
        h.add_login(&key, "a", None, vec![], None).unwrap();
        h.select_login(&key, "a").unwrap();
        h.set_cached_store(&key, CredentialStore::File);
        h.save().unwrap();

        let reread = Hosts::load_at(&path).unwrap();
        assert!(reread.warnings().is_empty(), "{:?}", reread.warnings());
        let entry = reread.get(&key).unwrap();
        assert_eq!(entry.url, "http://localhost:3000", "loopback should default to http");
        assert_eq!(entry.logins.len(), 2);
        assert_eq!(entry.active_login.as_deref(), Some("a"));
        assert_eq!(reread.cached_store(&key), Some(CredentialStore::File));
        assert_eq!(entry.login("b").unwrap().scopes.len(), 1);
    }

    /// Bug this prevents: a login just made lost because another fjo logged that one out since the
    /// file was read, its other logins coming back with it, a switch to a login that is gone
    /// reported as done, or a renewed token failing the command over it.
    #[test]
    fn a_save_knows_what_another_fjo_did_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let key = HostKey::parse("git.example.org").unwrap();
        let open = || Hosts::load_at(&path).unwrap();
        let reset = || {
            let _ = std::fs::remove_file(&path);
            let mut h = Hosts::empty_at(&path);
            h.add_host("git.example.org").unwrap();
            for user in ["ada", "bob"] {
                h.add_login(&key, user, Some("old".into()), vec![], Some("pat")).unwrap();
            }
            h.save().unwrap();
        };
        let logout = |users: &[&str]| {
            let mut h = open();
            for user in users {
                h.remove_login(&key, user).unwrap();
            }
            if users.len() == 2 {
                h.remove_host(&key);
            }
            h.save().unwrap();
        };
        let logins = || {
            let h = open();
            let logins = h.get(&key).map(|h| h.logins.iter().map(|l| l.user.clone()).collect());
            logins.unwrap_or_else(Vec::new)
        };
        for gone in [&["ada"][..], &["ada", "bob"]] {
            // Logged in again here.
            reset();
            let mut h = open();
            logout(gone);
            h.logged_in(&key, "ada");
            h.add_login(&key, "ada", Some("new".into()), vec![], Some("pat")).unwrap();
            h.set_active(&key).unwrap();
            h.save().unwrap();
            assert_eq!(logins().len(), if gone.len() == 1 { 2 } else { 1 }, "{gone:?}");
            let now = open();
            let ada = now.get(&key).unwrap().login("ada").unwrap();
            assert_eq!(ada.token.as_ref().unwrap().expose_secret(), "new");
            assert_eq!(now.active().unwrap(), Some(&key));

            // Its token renewed here.
            reset();
            let mut h = open();
            logout(gone);
            h.add_login(&key, "ada", Some("new".into()), vec![], None).unwrap();
            assert!(h.save().unwrap_err().to_string().contains("logged out"));
            h.save_in_passing().unwrap();
            assert_eq!(logins(), if gone.len() == 1 { vec!["bob"] } else { vec![] });
            assert!(open().active().unwrap().is_none_or(|_| gone.len() == 1));

            // Switched to here.
            reset();
            let mut h = open();
            h.select_login(&key, "bob").unwrap();
            h.save().unwrap();
            let mut h = open();
            logout(gone);
            h.select_login(&key, "ada").unwrap();
            let e = h.save().unwrap_err();
            assert_eq!(e.exit_code(), 1);
            assert!(e.to_string().contains("git.example.org"), "{e}");
        }

        // Two logouts at once leave nothing, and a logout leaves another's new login.
        reset();
        let mut h = open();
        logout(&["ada"]);
        h.remove_login(&key, "bob").unwrap();
        h.save().unwrap();
        assert!(logins().is_empty(), "{:?}", logins());
        assert_eq!(open().get(&key).unwrap().active_login, None);
        // A file that no longer reads is not written over.
        std::fs::write(&path, "active = ").unwrap();
        h.add_host("b.test").unwrap();
        assert!(h.save().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "active = ");
    }

    /// Bug this prevents: a new token, or an SSH key, which can do all the account can, listed with
    /// the scopes of the token it replaced; or a web session beside a token clearing its scopes.
    #[test]
    fn a_new_credential_keeps_no_scopes_of_the_old_one() {
        let mut h = Hosts::empty_at(Path::new("/x/hosts.toml"));
        let key = h.add_host("git.example.org").unwrap().name.clone();
        let scoped = || vec![Scope::from("read:repository")];
        h.add_login(&key, "a", None, scoped(), None).unwrap();
        for (kind, left) in [(None, 1), (Some("pat"), 0), (Some("ssh-signature"), 0)] {
            h.add_login(&key, "a", None, scoped(), None).unwrap();
            h.add_login(&key, "a", None, vec![], kind).unwrap();
            assert_eq!(h.get(&key).unwrap().login("a").unwrap().scopes.len(), left, "{kind:?}");
        }
    }

    #[test]
    fn saved_file_is_0600() {
        // Regression net for: a token in hosts.toml readable by every local account.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("git.example.org").unwrap();
        h.save().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "hosts.toml mode is {mode:o}");
        }
    }

    #[test]
    fn loose_permissions_warn_but_do_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(&path, "active = \"git.example.org\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let h = Hosts::load_at(&path).unwrap();
            assert!(matches!(
                h.warnings().first(),
                Some(ErrorKind::CredFilePermissions { mode: 0o644, .. })
            ));
        }
    }

    /// Bug this prevents: `https://your-instance/user/settings/applications` printed for a host
    /// whose address is in `hosts.toml`.
    #[test]
    fn a_missing_login_links_to_the_hosts_own_token_page() {
        let mut h = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        let key = h.add_host("http://git.example.org:3000/f").unwrap().name.clone();
        let said = crate::error::render::render(
            &h.resolve_login(&key, None).unwrap_err(),
            crate::error::render::Color::Never,
        );
        assert!(
            said.contains("http://git.example.org:3000/f/user/settings/applications"),
            "{said}"
        );
    }

    #[test]
    fn unknown_host_lists_the_known_ones() {
        // The point of UnknownHost::known: the message can suggest what the user meant.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("git.example.org").unwrap();
        h.add_host("codeberg.org").unwrap();
        let err =
            h.resolve_host(Some("git.exmaple.org"), &super::super::MapEnv::new()).unwrap_err();
        match &*err.kind {
            ErrorKind::UnknownHost { given, known } => {
                assert_eq!(given, "git.exmaple.org");
                assert_eq!(known, &["codeberg.org".to_owned(), "git.example.org".to_owned()]);
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn the_ci_pattern_works_with_no_config_file() {
        // FORGEJO_HOST + FORGEJO_TOKEN and nothing else must work. `gh` supports exactly this
        // via GH_HOST + GH_TOKEN, and it is how nearly every CI job authenticates. Requiring
        // `fjo auth login` first would mean writing a credential file inside a throwaway
        // container just to talk to a host we were handed on the command line.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));

        let env =
            MapEnv::new().with("FORGEJO_HOST", "git.example.org").with("FORGEJO_TOKEN", "tok");

        let adopted = h.adopt_env_host(None, &env).unwrap().expect("should adopt");
        assert_eq!(adopted.as_str(), "git.example.org");
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        assert_eq!(h.get(&adopted).unwrap().url, "https://git.example.org");
    }

    #[test]
    fn an_adopted_host_is_never_written_to_disk() {
        // A one-off `--host` must not accumulate junk in the user's hosts.toml.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        let env = MapEnv::new().with("FORGEJO_TOKEN", "tok");

        let key = h.adopt_env_host(Some("git.example.org"), &env).unwrap().expect("should adopt");
        assert_eq!(h.get(&key).map(|e| e.origin), Some(Origin::Env), "and says so");
        h.save_if_dirty().unwrap();

        assert!(!path.exists(), "an ephemeral host must not create hosts.toml");

        // Bug this prevents: the adopted host written out with the first save anything else
        // caused — another host's cached credential store, say.
        h.add_host("codeberg.org").unwrap();
        h.save_if_dirty().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("codeberg.org") && !text.contains("git.example.org"), "{text}");
        // Logging in to it is a different matter.
        h.add_host("git.example.org").unwrap();
        h.save_if_dirty().unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("git.example.org"));
    }

    #[test]
    fn a_host_with_no_token_anywhere_is_not_adopted() {
        // Adopting a host we have no credential for would turn a clear "not one of your
        // configured hosts" into a confusing 401 one call later.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let env = MapEnv::new().with("FORGEJO_HOST", "git.example.org");

        assert!(h.adopt_env_host(None, &env).unwrap().is_none());
        assert!(matches!(
            *h.resolve_host(None, &env).unwrap_err().kind,
            ErrorKind::UnknownHost { .. }
        ));
    }

    #[test]
    fn resolve_host_precedence() {
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("git.example.org").unwrap();
        h.add_host("codeberg.org").unwrap();
        h.set_active(&HostKey::parse("codeberg.org").unwrap()).unwrap();

        let env = MapEnv::new().with("FORGEJO_HOST", "git.example.org");
        // --host beats the environment...
        assert_eq!(h.resolve_host(Some("codeberg.org"), &env).unwrap().as_str(), "codeberg.org");
        // ...the environment beats `active`...
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        // ...and `active` is the last resort.
        assert_eq!(h.resolve_host(None, &MapEnv::new()).unwrap().as_str(), "codeberg.org");
    }

    #[test]
    fn no_hosts_configured() {
        let dir = tempfile::tempdir().unwrap();
        let h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        assert!(matches!(
            *h.resolve_host(None, &super::super::MapEnv::new()).unwrap_err().kind,
            ErrorKind::NoHostConfigured
        ));
    }

    #[test]
    fn longest_prefix_wins_over_first_match() {
        // Regression net for: two Forgejo instances behind one proxy, where matching the
        // bare authority first would send requests to the wrong one.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://example.org").unwrap();
        h.add_host("https://example.org/forgejo").unwrap();

        let (host, rest) = h.match_prefix("example.org", "/forgejo/owner/repo").unwrap().unwrap();
        assert_eq!(host.name.as_str(), "example.org/forgejo");
        assert_eq!(rest, "owner/repo");

        let (host, rest) = h.match_prefix("example.org", "/owner/repo").unwrap().unwrap();
        assert_eq!(host.name.as_str(), "example.org");
        assert_eq!(rest, "owner/repo");

        assert!(h.match_prefix("other.example", "/owner/repo").unwrap().is_none());
    }

    /// Bug this prevents: git's `host=` compared with a saved host as typed, so a host git names
    /// in Unicode or as another form of an IP address found no credential. Both are read by the
    /// one reading of a host; a subpath install still matches only with its path.
    #[test]
    fn a_host_is_matched_however_it_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://xn--bcher-kva.example").unwrap();
        h.add_host("127.0.0.1:3000").unwrap();
        h.add_host("h/forgejo").unwrap();

        for (authority, saved) in [
            ("bücher.example", "xn--bcher-kva.example"),
            ("BÜCHER.example", "xn--bcher-kva.example"),
            ("0x7f.1:3000", "127.0.0.1:3000"),
            ("127.0.0.1:3000", "127.0.0.1:3000"),
        ] {
            let (host, rest) = h.match_prefix(authority, "o/r.git").unwrap().expect(authority);
            assert_eq!((host.name.as_str(), rest.as_str()), (saved, "o/r.git"), "{authority}");
        }
        assert!(h.match_prefix("0x7f.1", "o/r").unwrap().is_none(), "the port is part of the host");

        let (host, rest) = h.match_prefix("h", "forgejo/o/r.git").unwrap().unwrap();
        assert_eq!((host.name.as_str(), rest.as_str()), ("h/forgejo", "o/r.git"));
        assert!(h.match_prefix("h", "o/r.git").unwrap().is_none(), "only with the subpath");
        assert!(h.match_prefix("h", "").unwrap().is_none(), "only with the subpath");
    }

    fn saved(dir: &Path, names: &[&str], active: Option<&str>) -> (PathBuf, String) {
        let mut text = active.map(|a| format!("active = \"{a}\"\n\n")).unwrap_or_default();
        for n in names {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        let path = dir.join(HOSTS_FILE);
        write_atomic(&path, &text, Some(0o600)).unwrap();
        (path, text)
    }

    /// Bug this prevents: a host saved before the parser spelled internationalised names and IP
    /// addresses as it does now (`bücher.example`, `0x7f.1`) answering to neither spelling, its
    /// credentials, filed under the name as saved, lost; and a saved name the parser no longer
    /// reads failing the whole file. A saved name is kept as written, for good, and found by the
    /// host it reads as; one that no longer reads as a host loads, with a warning, and answers
    /// only to itself. Loading never rewrites the file.
    #[test]
    fn a_saved_name_is_kept_as_written_and_found_however_the_host_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["bücher.example/forgejo", "0x7f.1:3000", "not a host"];
        let (path, text) = saved(dir.path(), &names, Some("0x7f.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let ErrorKind::Warning { problem, fix } = &warnings[0] else { panic!("{warnings:?}") };
        assert!(problem.contains("not a host"), "{problem}");
        assert_eq!(
            fix,
            &WarningFix::LogOut(vec!["fjo auth logout --host 'not a host' --login me".to_owned()])
        );
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);

        let env = super::super::MapEnv::new();
        for (typed, want) in [
            ("https://xn--bcher-kva.example/forgejo/", "bücher.example/forgejo"),
            ("BÜCHER.example/forgejo", "bücher.example/forgejo"),
            ("bücher.example/forgejo", "bücher.example/forgejo"),
            ("127.0.0.1:3000", "0x7f.1:3000"),
            ("not a host", "not a host"),
        ] {
            assert_eq!(h.resolve_host(Some(typed), &env).expect(typed).as_str(), want, "{typed}");
        }
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "0x7f.1:3000");
        assert!(h.resolve_host(Some("bücher.example"), &env).is_err(), "the subpath counts");
        assert!(h.resolve_host(Some("not  a host"), &env).is_err(), "only the exact name");

        let (entry, rest) =
            h.match_prefix("xn--bcher-kva.example", "forgejo/o/r.git").unwrap().unwrap();
        assert_eq!((entry.name.as_str(), rest.as_str()), ("bücher.example/forgejo", "o/r.git"));
        let (entry, _) = h.match_prefix("127.0.0.1:3000", "o/r.git").unwrap().unwrap();
        assert_eq!(entry.name.as_str(), "0x7f.1:3000");

        h.save_if_dirty().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "a load writes nothing");
        h.save().unwrap();
        let after = Hosts::load_at(&path).unwrap();
        assert_eq!(after.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);
        assert_eq!(after.active().unwrap().map(HostKey::as_str), Some("0x7f.1:3000"));
    }

    /// Bug this prevents: two saved names that read as one instance silently resolving to
    /// whichever came first, so a command reached the instance with the other name's
    /// credentials. The instance is refused when it is looked up, naming both and how to remove
    /// one; every other host still works, and the exact saved name still finds its entry for
    /// that removal.
    #[test]
    fn two_names_for_one_instance_are_refused_only_when_it_is_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(
            dir.path(),
            &["bücher.example", "xn--bcher-kva.example", "other.example"],
            Some("https://bücher.example/"),
        );
        let mut h = Hosts::load_at(&path).unwrap();
        assert!(h.take_warnings().is_empty(), "nothing is said until the host is looked up");
        let env = super::super::MapEnv::new();

        assert_eq!(h.resolve_host(Some("other.example"), &env).unwrap().as_str(), "other.example");
        let (entry, _) = h.match_prefix("other.example", "o/r").unwrap().unwrap();
        assert_eq!(entry.name.as_str(), "other.example");

        let want = "hosts.toml has both 'bücher.example' and 'xn--bcher-kva.example' for the same \
                    instance; keep either and log out every login of the other. To keep \
                    'bücher.example': `fjo auth logout --host xn--bcher-kva.example --login me`. \
                    To keep 'xn--bcher-kva.example': \
                    `fjo auth logout --host 'bücher.example' --login me`";
        for typed in [Some("BÜCHER.example"), Some("https://bücher.example/"), None] {
            let e = h.resolve_host(typed, &env).expect_err("refused");
            assert!(matches!(*e.kind, ErrorKind::Usage(_)), "{e:?}");
            assert_eq!(e.to_string(), want, "{typed:?}");
        }
        let e = h.match_prefix("bücher.example", "o/r").expect_err("refused");
        assert_eq!(e.to_string(), want);
        assert!(h.add_host("BÜCHER.example").is_err(), "nor is a login added to either");

        // Each saved name, exactly as saved, is its own entry: what the advice's commands name.
        for name in ["bücher.example", "xn--bcher-kva.example"] {
            assert_eq!(h.resolve_host(Some(name), &env).unwrap().as_str(), name);
            assert_eq!(h.add_host(name).unwrap().name.as_str(), name);
        }
    }

    /// Bug this prevents: the collision advice naming one entry, with a logout that removes only
    /// the active login of a host that has two, so the entry, and the collision, stay. Either
    /// entry can go, and every login of it is named.
    #[test]
    fn the_collision_advice_logs_out_every_login_of_either_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let text = "[[hosts]]\nname = \"0x7f.1:3000\"\nurl = \"http://0x7f.1:3000\"\n\n\
                    [[hosts]]\nname = \"127.0.0.1:3000\"\nurl = \"http://127.0.0.1:3000\"\n\
                    [[hosts.logins]]\nuser = \"ci bot\"\n[[hosts.logins]]\nuser = \"me\"\n";
        write_atomic(&path, text, Some(0o600)).unwrap();
        let h = Hosts::load_at(&path).unwrap();
        let said = h.lookup("http://127.0.0.1:3000/").expect_err("refused").to_string();
        assert!(
            said.contains(
                "To keep '0x7f.1:3000': `fjo auth logout --host 127.0.0.1:3000 --login 'ci bot'` \
                 and `fjo auth logout --host 127.0.0.1:3000 --login me` \
                 (0x7f.1:3000 has no login ci bot, me)."
            ),
            "{said}"
        );
        assert!(said.ends_with("To keep '127.0.0.1:3000': `fjo auth logout --host 0x7f.1:3000`"));
    }

    /// Bug this prevents: the advice to remove a saved name that no longer reads as a host
    /// naming one `fjo auth logout --host`, which logs out only the active login of an entry with
    /// two and leaves the entry. Every login is named; an entry with none is removed by one.
    #[test]
    fn the_advice_for_a_name_that_is_not_a_host_logs_out_every_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let text = "[[hosts]]\nname = \"not a host\"\nurl = \"https://h\"\n\
                    [[hosts.logins]]\nuser = \"ci bot\"\n[[hosts.logins]]\nuser = \"me\"\n\n\
                    [[hosts]]\nname = \"no:host\"\nurl = \"https://g\"\n";
        write_atomic(&path, text, Some(0o600)).unwrap();
        let fixes: Vec<WarningFix> = Hosts::load_at(&path)
            .unwrap()
            .take_warnings()
            .into_iter()
            .filter_map(|k| match k {
                ErrorKind::Warning { fix, .. } => Some(fix),
                _ => None,
            })
            .collect();
        assert_eq!(
            fixes,
            [
                WarningFix::LogOut(vec![
                    "fjo auth logout --host 'not a host' --login 'ci bot'".to_owned(),
                    "fjo auth logout --host 'not a host' --login me".to_owned(),
                ]),
                WarningFix::LogOut(vec!["fjo auth logout --host no:host".to_owned()]),
            ]
        );
    }

    /// Bug this prevents: a name in `hosts.toml` written as a URL with credentials in it (by
    /// hand) kept as written, so the token in it was printed wherever the host is named — `auth
    /// status`, every hint and advice — and filed credentials under a name holding it. Such a name
    /// is used as the parser reads it, without them (as fjo read every saved name before names
    /// were kept as written, so a credential filed under it then is found), with one warning,
    /// masked, to remove them from the file; `active` naming it follows it.
    #[test]
    fn a_saved_name_with_credentials_in_it_is_used_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://me:s3cr3tT0k@Git.Example.org/";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "active = \"{named}\"\n\n[[hosts]]\nname = \"{named}\"\n\
             url = \"https://git.example.org\"\nactive_login = \"me\"\n\
             [[hosts.logins]]\nuser = \"me\"\n\n\
             [[hosts]]\nname = \"other.example\"\nurl = \"https://other.example\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said: Vec<String> = warnings.iter().map(|k| format!("{k:?}")).collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(!said[0].contains("s3cr3tT0k"), "{said:?}");
        let ErrorKind::Warning { problem, fix } = &warnings[0] else { panic!("{said:?}") };
        assert!(problem.contains("as 'git.example.org'"), "{problem}");
        assert_eq!(
            fix,
            &WarningFix::RemoveCredentials {
                masked: "https://<redacted>@Git.Example.org/".to_owned(),
                host: "git.example.org".to_owned(),
                path: path.clone(),
            }
        );
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            ["git.example.org", "other.example"]
        );
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        assert_eq!(h.lookup("git.example.org").unwrap().as_str(), "git.example.org");
        assert!(!format!("{h:?}").contains("s3cr3tT0k"));
        h.save().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("s3cr3tT0k"), "a write leaves them out: {after}");
    }

    /// Bug this prevents: a saved name with credentials in it renamed to the name it reads as
    /// when another entry is already saved for that instance, so the two became one name: every
    /// lookup reached whichever came first, and a logout of it removed both. The entry is kept
    /// under its name as written, printed masked, and its one warning names both fixes: remove
    /// the credentials, or log the entry out, by the masked name the logout selects it by.
    #[test]
    fn a_name_with_credentials_is_kept_when_without_them_it_is_another_entry() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://me:s3cr3tT0k@Git.Example.org/";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "active = \"{named}\"\n\n\
             [[hosts]]\nname = \"{named}\"\nurl = \"https://git.example.org\"\n\
             [[hosts.logins]]\nuser = \"me\"\n\n\
             [[hosts]]\nname = \"git.example.org\"\nurl = \"https://git.example.org\"\n\
             [[hosts.logins]]\nuser = \"you\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}{:?}", h.hosts(), h.known());
        assert!(!said.contains("s3cr3tT0k"), "{said}");
        let shown = "https://<redacted>@Git.Example.org/";
        match warnings.as_slice() {
            [ErrorKind::Warning { problem, fix }] => {
                assert!(problem.contains("'git.example.org'"), "{problem}");
                assert_eq!(
                    fix,
                    &WarningFix::RemoveCredentialsOrEntry {
                        masked: shown.to_owned(),
                        path: path.clone(),
                        logout: vec![format!("fjo auth logout --host '{shown}' --login me")],
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            [named, "git.example.org"]
        );
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), named, "active follows it");
        assert_eq!(h.lookup("git.example.org").unwrap().as_str(), "git.example.org");
        let key = h.lookup(shown).unwrap();
        assert_eq!(key.as_str(), named);
        assert!(h.remove_host(&key));
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), ["git.example.org"]);
    }

    /// Bug this prevents: two saved names with credentials in them that read as one host both
    /// renamed to it, so they became one name, and removing it removed both. Neither is renamed;
    /// each is warned about, masked. Printed alike, neither can be selected by what is printed,
    /// so the fix is removing the credentials from the file; the instance is refused when it is
    /// looked up, as any instance saved twice is.
    #[test]
    fn two_names_with_credentials_for_one_host_are_both_kept() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["https://a:t0kenAAAA1@h.example", "https://b:t0kenBBBB2@h.example"];
        let path = dir.path().join(HOSTS_FILE);
        let text: String = names
            .iter()
            .map(|n| format!("[[hosts]]\nname = \"{n}\"\nurl = \"https://h.example\"\n\n"))
            .collect();
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}", h.hosts());
        assert!(!said.contains("t0ken"), "{said}");
        let fix = WarningFix::RemoveCredentialsOrEntry {
            masked: "https://<redacted>@h.example".to_owned(),
            path: path.clone(),
            logout: Vec::new(),
        };
        let fixes: Vec<&WarningFix> = warnings
            .iter()
            .filter_map(|k| match k {
                ErrorKind::Warning { fix, .. } => Some(fix),
                _ => None,
            })
            .collect();
        assert_eq!(fixes, [&fix, &fix], "{warnings:?}");
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);
        let e = h.lookup("h.example").expect_err("saved twice").to_string();
        assert!(e.contains("hosts.toml has both") && !e.contains("t0ken"), "{e}");
    }

    /// Bug this prevents: removing a host removing every entry saved under its name, so a
    /// logout of one of two entries written with the same name took both, and their logins.
    #[test]
    fn removing_a_host_removes_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(dir.path(), &["dup.example", "dup.example", "other.example"], None);
        let mut h = Hosts::load_at(&path).unwrap();
        let key = h.lookup("dup.example").unwrap();
        assert!(h.remove_host(&key));
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            ["dup.example", "other.example"]
        );
    }

    /// Bug this prevents: a saved name with credentials in it that does not read as a host (so
    /// nothing can say where the credentials end) renamed to its masked form, a name no command
    /// can type and no credential is filed under, and warned about twice. It is kept as written,
    /// printed masked, and selected by that masked form; the one warning names the logouts that
    /// remove it.
    #[test]
    fn a_name_with_credentials_that_is_not_a_host_is_kept_and_printed_masked() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://u:Ab7k/Cd9Xy@h.example";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "[[hosts]]\nname = \"{named}\"\nurl = \"https://h.example\"\n\
             [[hosts.logins]]\nuser = \"me\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}", h.hosts());
        assert!(!said.contains("Ab7k") && !said.contains("Cd9Xy"), "{said}");
        let shown = "https://<redacted>@h.example";
        match warnings.as_slice() {
            [ErrorKind::Warning { fix, .. }] => assert_eq!(
                fix,
                &WarningFix::LogOut(vec![format!("fjo auth logout --host '{shown}' --login me")])
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), [named]);
        assert_eq!(h.known(), [shown]);
        let key = h.lookup(shown).unwrap();
        assert_eq!((key.as_str(), key.to_string().as_str()), (named, shown));
        assert!(h.remove_host(&key));
        assert!(h.hosts().is_empty());
    }

    /// Bug this prevents: `active` written under another spelling of a saved host (by hand, or
    /// by an older fjo) compared as written, so `auth status` marked no host active and logging
    /// that host out left `active` naming a host that is gone. It names the saved host however it
    /// is spelled, is rewritten to its saved name by a login, a switch or a logout, and is never
    /// rewritten by a load.
    #[test]
    fn active_names_a_saved_host_however_it_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let (path, text) =
            saved(dir.path(), &["0x7f.1:3000", "other.example"], Some("127.0.0.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "0x7f.1:3000");
        h.save_if_dirty().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "a load writes nothing");

        let key = h.lookup("0x7f.1:3000").unwrap();
        h.select_login(&key, "me").unwrap();
        h.save_if_dirty().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("active = \"0x7f.1:3000\""), "{after}");

        let (path, _) =
            saved(dir.path(), &["0x7f.1:3000", "other.example"], Some("127.0.0.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        assert!(h.remove_host(&key));
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "other.example");
        h.save_if_dirty().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("active = \"other.example\""), "{after}");
    }

    /// A new host is saved as the parser spells it; a login on a host already saved under an
    /// earlier spelling joins that entry rather than adding the instance a second time.
    #[test]
    fn a_new_host_is_saved_as_read_and_a_saved_one_is_joined() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(dir.path(), &["0x7f.1"], None);
        let mut h = Hosts::load_at(&path).unwrap();
        assert_eq!(h.add_host("http://127.0.0.1/").unwrap().name.as_str(), "0x7f.1");
        assert_eq!(h.add_host("BÜCHER.example").unwrap().name.as_str(), "xn--bcher-kva.example");
        assert_eq!(h.keys().len(), 2);
    }

    #[test]
    fn removing_a_host_clears_active() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let a = h.add_host("a.example").unwrap().name.clone();
        h.add_host("b.example").unwrap();
        h.set_active(&a).unwrap();
        assert!(h.remove_host(&a));
        // Never leave `active` pointing at a host that is gone.
        assert_ne!(h.active().unwrap(), Some(&a));
        assert!(h.active().unwrap().is_some());
    }

    /// Bug this prevents: logging out one of two names saved for the one instance, while it was
    /// active, making whichever host came first in the file active, rather than the other name
    /// for the instance that was in use.
    #[test]
    fn removing_the_active_host_keeps_active_on_the_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(
            dir.path(),
            &["a.example", "bücher.example", "xn--bcher-kva.example"],
            Some("bücher.example"),
        );
        let mut h = Hosts::load_at(&path).unwrap();
        let gone = h.lookup("bücher.example").unwrap();
        assert!(h.remove_host(&gone));
        assert_eq!(h.active().unwrap().map(HostKey::as_str), Some("xn--bcher-kva.example"));
    }

    /// The shape 0.2.6 writes: no instance settings, nothing unknown.
    const V026: &str = r#"active = "git.example.org"

[[hosts]]
name = "git.example.org"
url = "https://git.example.org"
active_login = "perf3ct"
credential_store = "file"

[[hosts.logins]]
user = "perf3ct"
token = "abc"
scopes = ["read:repository"]
kind = "pat"
"#;

    fn save_text(h: &mut Hosts) -> String {
        h.save().unwrap();
        std::fs::read_to_string(h.path()).unwrap()
    }

    fn load_text(dir: &tempfile::TempDir, text: &str) -> Hosts {
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(&path, text).unwrap();
        Hosts::load_at(&path).unwrap()
    }

    /// Bug this prevents: the new instance-settings fields changing how an existing file
    /// round-trips, so the first save after an upgrade rewrites every user's hosts.toml.
    #[test]
    fn a_0_2_6_hosts_file_loads_and_saves_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = load_text(&dir, V026);
        assert_eq!(save_text(&mut h), V026);
    }

    #[test]
    fn instance_settings_round_trip_with_logins_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = load_text(&dir, V026);
        let key = HostKey::parse("git.example.org").unwrap();
        let entry = h.get_mut(&key).unwrap();
        entry.settings.ca_file =
            Some(PemPath::resolve(Path::new("hosts.toml"), dir.path()).unwrap());
        entry.settings.insecure = super::super::Insecure::SkipVerification;
        entry.settings.headers.set("X-A: $VAR_A".parse().unwrap());
        let text = save_text(&mut h);
        let ca = text.find("ca_file").unwrap();
        let headers = text.find("headers").unwrap();
        let logins = text.find("[[hosts.logins]]").unwrap();
        assert!(ca < headers && headers < logins, "{text}");
        let reread = Hosts::load_at(h.path()).unwrap();
        assert_eq!(reread.get(&key).unwrap().settings, h.get(&key).unwrap().settings);
        assert_eq!(reread.get(&key).unwrap().logins.len(), 1);
    }

    /// Bug this prevents: a newer fjo's settings vanishing the first time an older one saves.
    #[test]
    fn an_unknown_host_key_and_login_key_survive_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026
            .replace(
                "credential_store = \"file\"\n",
                "credential_store = \"file\"\nfuture_host = 7\n",
            )
            .replace("kind = \"pat\"\n", "kind = \"pat\"\nfuture_login = \"x\"\n");
        let text = format!("future_file = 1\n{text}\n[future_table]\na = 2\n");
        let mut h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        let unknown: Vec<&str> = h.get(&key).unwrap().unknown_keys().collect();
        assert_eq!(unknown, ["future_host", "future_login"]);
        h.set_active(&key).unwrap();
        let saved = save_text(&mut h);
        assert!(saved.contains("future_host = 7"), "{saved}");
        assert!(saved.contains("future_login = \"x\""), "{saved}");
        assert!(saved.contains("future_file = 1"), "{saved}");
        let again = load_text(&dir, &saved);
        assert_eq!(again.data.extra["future_table"]["a"].as_integer(), Some(2), "{saved}");
        assert_eq!(again.hosts().len(), 1, "{saved}");
    }

    /// Bug this prevents: two hosts given one SSH name, after which no remote on it says which.
    #[test]
    fn an_ssh_host_another_host_goes_by_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        for host in ["a.test", "b.test", "https://h.test/f1", "https://h.test/f2"] {
            h.add_host(host).unwrap();
        }
        let mut set = |host: &str, name: &str| {
            let key = HostKey::parse(host).unwrap();
            h.instance_set(&key, InstanceKey::SshHost, name, dir.path()).map_err(|e| e.to_string())
        };
        set("a.test", "forge").unwrap();
        set("a.test", "forge").expect("its own, again");
        let e = set("b.test", "Forge").unwrap_err();
        assert!(e.contains("a.test has that ssh_host"), "{e}");
        set("b.test", "forge:2222").expect("another server");
        for taken in ["b.test", "b.test:2222"] {
            let e = set("a.test", taken).unwrap_err();
            assert!(e.contains("b.test is on that host itself"), "{e}");
        }
        set("a.test", "a.test:2222").expect("its own name");
        set("https://h.test/f1", "h.test").expect("one of two on a hostname has it");
        let e = set("https://h.test/f2", "h.test").unwrap_err();
        assert!(e.contains("h.test/f1 has that ssh_host"), "{e}");
        set("https://h.test/f2", "h.test:2222").expect("another server there");
    }

    /// Bug this prevents: `auth login` against a known host wiping the CA it was told to trust.
    #[test]
    fn add_host_keeps_existing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://git.example.org")
            .unwrap()
            .settings
            .headers
            .set("X-A: 1".parse().unwrap());
        let again = h.add_host("git.example.org").unwrap();
        assert!(!again.settings.headers.is_empty());
    }

    fn tls_fixtures() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls"))
    }

    fn one_host(dir: &tempfile::TempDir) -> (Hosts, HostKey) {
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let key = h.add_host("git.example.org").unwrap().name.clone();
        (h, key)
    }

    #[test]
    fn set_ca_file_stores_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::CaFile, "ca.pem", tls_fixtures()).unwrap();
        let shown = h.instance_get(&key, InstanceKey::CaFile).unwrap();
        assert_eq!(Path::new(&shown), tls_fixtures().join("ca.pem"));
        assert!(Path::new(&shown).is_absolute());
    }

    #[test]
    fn a_non_pem_ca_file_is_refused_at_set_time() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
        let e = h.instance_set(&key, InstanceKey::CaFile, "junk.pem", dir.path()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ca_file"), "{e}");
        let e = h.instance_set(&key, InstanceKey::CaFile, "missing.pem", dir.path()).unwrap_err();
        assert!(e.to_string().contains("missing.pem"), "{e}");
        assert_eq!(h.instance_get(&key, InstanceKey::CaFile), None);
    }

    #[test]
    fn client_key_without_client_cert_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let e =
            h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap_err();
        assert!(e.to_string().contains("client_cert"), "{e}");
    }

    /// Bug this prevents: `config set client_cert NEW` checked against the old certificate's
    /// saved `client_key`, so switching to another pair was refused as a mismatch; and the old
    /// key left beside a new certificate it does not belong to.
    #[test]
    fn setting_client_cert_clears_the_old_client_key_and_checks_the_new_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        // Another certificate alone: the old key goes, and the new key is set after it.
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "server.pem", tls_fixtures()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        assert_eq!(h.instance_get(&key, InstanceKey::ClientKey), None);
        h.instance_set(&key, InstanceKey::ClientKey, "server.key", tls_fixtures()).unwrap();
        // A certificate with its key in the same file: checked as that pair, the saved key
        // (server.key, which does not fit it) cleared rather than tried against it.
        let both = dir.path().join("both.pem");
        let read = |f: &str| std::fs::read_to_string(tls_fixtures().join(f)).unwrap();
        std::fs::write(&both, read("client.pem") + &read("client.key")).unwrap();
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "both.pem", dir.path()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        // Nothing to clear: nothing said.
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        assert!(cleared.is_empty());
        // The certificate already stored, named again: its key still belongs to it, and stays.
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        assert!(cleared.is_empty());
        assert!(h.instance_get(&key, InstanceKey::ClientKey).is_some());
    }

    /// Bug this prevents: a certificate renewed in place (the same path, a new key elsewhere)
    /// refused by `config set client_cert`, checked against the old key it no longer fits.
    /// The old key is cleared and the certificate checked alone, as for a new path.
    #[test]
    fn a_certificate_renewed_in_place_clears_the_key_it_no_longer_fits() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let copy = |from: &str, to: &str| {
            std::fs::copy(tls_fixtures().join(from), dir.path().join(to)).unwrap();
        };
        copy("client.pem", "me.pem");
        copy("client.key", "old.key");
        h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "old.key", dir.path()).unwrap();
        // Renewed: the same file now holds another certificate, whose key is elsewhere.
        copy("server.pem", "me.pem");
        copy("server.key", "new.key");
        let cleared = h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        h.instance_set(&key, InstanceKey::ClientKey, "new.key", dir.path()).unwrap();
        // Both set at once, as a pair: checked together, whatever key was stored.
        copy("client.pem", "me.pem");
        copy("client.key", "newer.key");
        h.instance_set_identity(&key, "me.pem", "newer.key", dir.path()).unwrap();
        let stored = h.instance_get(&key, InstanceKey::ClientKey).unwrap();
        assert!(stored.ends_with("newer.key"), "{stored}");
        // A pair that does not fit is refused, and nothing changes.
        let e = h.instance_set_identity(&key, "me.pem", "new.key", dir.path());
        assert!(e.is_err());
        assert!(h.instance_get(&key, InstanceKey::ClientKey).unwrap().ends_with("newer.key"));
    }

    /// Bug this prevents: a certificate and key given the wrong way round stored as a pair
    /// (both files parse as one PEM identity whichever is first), and a bad certificate
    /// reported against the key.
    #[test]
    fn a_pair_is_refused_with_the_files_swapped_and_each_is_blamed_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let swapped = h.instance_set_identity(&key, "client.key", "client.pem", tls_fixtures());
        let e = swapped.unwrap_err().to_string();
        assert!(e.contains("client.key") && e.contains("client_cert"), "{e}");
        assert_eq!(h.instance_get(&key, InstanceKey::ClientCert), None);
        // A certificate that is no certificate is the certificate's fault, not the key's.
        std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
        let junk = dir.path().join("junk.pem");
        let key_file = tls_fixtures().join("client.key");
        let e = h
            .instance_set_identity(
                &key,
                junk.to_str().unwrap(),
                key_file.to_str().unwrap(),
                dir.path(),
            )
            .unwrap_err()
            .to_string();
        assert!(e.contains("client_cert") && !e.contains("for client_key"), "{e}");
        // A key file that holds no key is the key's.
        let e = h
            .instance_set_identity(&key, "client.pem", "ca.pem", tls_fixtures())
            .unwrap_err()
            .to_string();
        assert!(e.contains("client_key"), "{e}");
    }

    /// Bug this prevents: the stored key cleared because it could not be read (permissions, a
    /// file gone, an encrypted key), when only a key that no longer fits the renewed
    /// certificate is the old certificate's. Anything else is refused, and the key kept.
    #[test]
    fn a_stored_key_that_cannot_be_read_is_kept_and_the_certificate_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let copy = |from: &str, to: &str| {
            std::fs::copy(tls_fixtures().join(from), dir.path().join(to)).unwrap();
        };
        copy("client.pem", "me.pem");
        copy("client.key", "me.key");
        h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "me.key", dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("me.key")).unwrap();
        let e = h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path());
        assert!(e.is_err(), "an unreadable key is not a mismatch");
        assert!(h.instance_get(&key, InstanceKey::ClientKey).is_some(), "the key is kept");
    }

    #[test]
    fn unsetting_client_cert_clears_client_key() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        // A key that does not belong with the certificate is refused.
        let e = h.instance_set(&key, InstanceKey::ClientKey, "server.key", tls_fixtures());
        assert!(e.is_err(), "a mismatched pair must not be stored");
        assert_eq!(
            h.instance_unset(&key, InstanceKey::ClientCert).unwrap(),
            [InstanceKey::ClientCert, InstanceKey::ClientKey]
        );
        assert!(h.instance_unset(&key, InstanceKey::ClientKey).unwrap().is_empty());
    }

    #[test]
    fn headers_are_set_and_removed_one_at_a_time_and_print_masked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::Headers, "X-A: secret", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::Headers, "X-B: $B_VAR", dir.path()).unwrap();
        assert_eq!(h.instance_get(&key, InstanceKey::Headers).unwrap(), "x-a: <set>\nx-b: $B_VAR");
        h.instance_set(&key, InstanceKey::Headers, "X-A:", dir.path()).unwrap();
        assert_eq!(h.instance_get(&key, InstanceKey::Headers).unwrap(), "x-b: $B_VAR");
        let e = h.instance_set(&key, InstanceKey::Headers, "Authorization: x", dir.path());
        assert!(e.is_err());
    }

    /// Bug this prevents: one hand-edited setting (`insecure = "yes"`, a number for a path)
    /// making hosts.toml unloadable, so no command runs, `fjo config unset` included.
    #[test]
    fn a_bad_instance_setting_is_left_out_with_a_warning_not_a_load_failure() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\ninsecure = \"yes\"\nca_file = 7\nssh_host = 2222\n\n[hosts.headers]\nx-ok = \"1\"\nx-bad = 2\n",
        );
        let h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        let entry = h.get(&key).unwrap();
        assert!(entry.settings.insecure.is_verify());
        assert!(entry.settings.ca_file.is_none());
        assert_eq!(
            entry.settings.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["x-ok"]
        );
        let named: Vec<InstanceKey> = h
            .warnings()
            .iter()
            .filter_map(|w| match w {
                ErrorKind::Warning { fix: WarningFix::SetAgain { key, .. }, .. } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(named, [InstanceKey::Insecure, InstanceKey::CaFile, InstanceKey::SshHost,]);
        let alone = |w: &ErrorKind| matches!(w, ErrorKind::Warning { fix: WarningFix::RemoveHeader { header, again: true, .. }, .. } if header == "x-bad");
        assert!(h.warnings().iter().any(alone), "{:?}", h.warnings());
        assert!(entry.settings.ssh_host.is_none());
        // A relative path, which `config set` never stores, is dropped the same way.
        let relative = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nca_file = \"ca.pem\"\n",
        );
        let h = load_text(&dir, &relative);
        assert!(h.get(&key).unwrap().settings.ca_file.is_none());
        // A client certificate's pair goes together: a relative certificate takes its key with
        // it, so the host connects without one rather than failing on a lone key.
        let half = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nclient_cert = \"me.pem\"\nclient_key = \"/k/me.key\"\n",
        );
        let h = load_text(&dir, &half);
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_none() && settings.client_key.is_none(), "{settings:?}");
        // Text that is not a host[:port] is dropped the same way.
        let unparsed = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nssh_host = \"ssh://x\"\n",
        );
        let h = load_text(&dir, &unparsed);
        assert!(h.get(&key).unwrap().settings.ssh_host.is_none());
        assert!(
            h.warnings().iter().any(|w| matches!(
                w,
                ErrorKind::Warning {
                    fix: WarningFix::SetAgain { key: InstanceKey::SshHost, .. },
                    ..
                }
            )),
            "{:?}",
            h.warnings()
        );
        // The string spellings of a bool are read, not dropped.
        let quoted = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\ninsecure = \"true\"\n",
        );
        let h = load_text(&dir, &quoted);
        assert!(!h.get(&key).unwrap().settings.insecure.is_verify());
    }

    /// Bug this prevents: a hand edit that leaves a client key with no certificate, or a header
    /// no request can carry, loading fine and then failing every command that reaches the host.
    /// Each is dropped on load with a warning whose fix is the way back (set it again, set the
    /// certificate first, or nothing for a header that cannot be configured), and the host's
    /// connection then builds.
    #[test]
    fn a_lone_client_key_and_a_bad_header_are_left_out_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        // Each dropped setting's fix, by name: set it again, set the certificate first, or none
        // to set, for a header that cannot be configured.
        let dropped = |h: &Hosts| -> Vec<String> {
            h.warnings()
                .iter()
                .filter_map(|w| match w {
                    ErrorKind::Warning { fix: WarningFix::SetAgain { key, .. }, .. } => {
                        Some(format!("again {key}"))
                    }
                    ErrorKind::Warning { fix: WarningFix::SetCertFirst { .. }, .. } => {
                        Some("cert first".to_owned())
                    }
                    ErrorKind::Warning {
                        fix: WarningFix::RemoveHeader { header, again, .. },
                        ..
                    } => {
                        let what = if *again { "again" } else { "not configurable" };
                        Some(format!("{what} {header}"))
                    }
                    _ => None,
                })
                .collect()
        };
        let builds = |h: &Hosts| {
            let spec = crate::http::ConnectionSpec {
                settings: Some(&h.get(&key).unwrap().settings),
                host: Some(&key),
                ..crate::http::ConnectionSpec::default()
            };
            crate::http::Connection::resolve(spec, &crate::config::MapEnv::new()).map(|_| ())
        };
        let with = |extra: &str| {
            V026.replace(
                "credential_store = \"file\"\n",
                &format!("credential_store = \"file\"\n{extra}"),
            )
        };
        // A key with no certificate: the way back is the certificate first.
        let h = load_text(&dir, &with("client_key = \"/k/me.key\"\n"));
        assert!(h.get(&key).unwrap().settings.client_key.is_none());
        assert_eq!(dropped(&h), ["cert first"]);
        builds(&h).unwrap();
        // A bad key goes alone; the certificate stays, waiting for a key as `config set` leaves
        // it. A bad certificate takes the key it belonged to with it.
        let cert = tls_fixtures().join("client.pem");
        let cert = cert.to_str().unwrap();
        let h =
            load_text(&dir, &with(&format!("client_cert = {cert:?}\nclient_key = \"me.key\"\n")));
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_some() && settings.client_key.is_none(), "{settings:?}");
        assert_eq!(dropped(&h), ["again client_key"]);
        let h = load_text(&dir, &with("client_cert = \"me.pem\"\nclient_key = \"/k/me.key\"\n"));
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_none() && settings.client_key.is_none(), "{settings:?}");
        assert_eq!(dropped(&h), ["again client_cert", "cert first"]);
        // A certificate alone stays, as `config set client_cert` leaves it until the key is
        // set, whether or not its file holds the key.
        let both = dir.path().join("both.pem");
        let read = |f: &str| std::fs::read_to_string(tls_fixtures().join(f)).unwrap();
        std::fs::write(&both, read("client.pem") + &read("client.key")).unwrap();
        for cert in [tls_fixtures().join("client.pem"), both] {
            let h =
                load_text(&dir, &with(&format!("client_cert = {:?}\n", cert.to_str().unwrap())));
            assert!(h.get(&key).unwrap().settings.client_cert.is_some(), "{cert:?}");
            assert!(dropped(&h).is_empty(), "{cert:?}");
        }
        // Headers: a name that is no header name, one fjo sets itself, and a literal value no
        // request can carry. A good one and a `$NAME` one (read each run) stay.
        let headers = "\n[hosts.headers]\n\"x ok\" = \"1\"\nauthorization = \"t\"\nx-bad-value = \"a\\u0007b\"\nx-good = \"1\"\nx-env = \"$FJO_X\"\n";
        let h = load_text(&dir, &with(headers));
        let kept: Vec<String> =
            h.get(&key).unwrap().settings.headers.iter().map(|(k, _)| k.to_string()).collect();
        assert_eq!(kept, ["x-env", "x-good"]);
        // A name that cannot be configured has nothing to set again; a bad value can be.
        assert_eq!(
            dropped(&h),
            ["not configurable authorization", "not configurable x ok", "again x-bad-value"]
        );
        builds(&h).unwrap();
    }

    /// Bug this prevents: fixing one bad setting, or logging in, deleting every other one the user
    /// had still to fix, a header's value among them.
    #[test]
    fn a_setting_that_cannot_be_read_stays_as_it_is_until_it_is_set_or_unset() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        let bad = "ca_file = \"ca.pem\"\nclient_key = \"/k/me.key\"\ninsecure = \"yes\"\n\
                   ssh_host = 2222\n\n[hosts.headers]\nX-Bad = 7\nx-ok = \"1\"\nx-worse = 8\n";
        let text = V026.replace(
            "credential_store = \"file\"\n",
            &format!("credential_store = \"file\"\n{bad}"),
        );
        let host = |text: &str| {
            let file: toml::Table = toml::from_str(text).unwrap();
            file["hosts"].as_array().unwrap()[0].as_table().unwrap().clone()
        };
        let mut want = host(&text);
        let mut h = load_text(&dir, &text);
        assert!(!format!("{:?}", h.get(&key)).contains("me.key"));
        let saved = |h: &mut Hosts, want: &toml::Table| {
            assert_eq!(host(&save_text(h)), *want);
            // Also onto a file that another fjo changed meanwhile.
            let theirs = std::fs::read_to_string(h.path()).unwrap();
            let new = format!("future{} = 1\n{theirs}", theirs.len());
            std::fs::write(h.path(), new).unwrap();
            h.get_mut(&key).unwrap();
            assert_eq!(host(&save_text(h)), *want);
            *h = Hosts::load_at(h.path()).unwrap();
        };
        let cwd = Path::new("/");
        h.instance_set(&key, InstanceKey::Insecure, "false", cwd).unwrap();
        want.remove("insecure");
        saved(&mut h, &want);

        for (set, now) in [("x-bad: 9", Some("9")), ("X-Worse :", None)] {
            h.instance_set(&key, InstanceKey::Headers, set, cwd).unwrap();
            let headers = want["headers"].as_table_mut().unwrap();
            headers.remove(if now.is_some() { "X-Bad" } else { "x-worse" });
            if let Some(value) = now {
                headers.insert("x-bad".to_owned(), value.into());
            }
            saved(&mut h, &want);
        }

        // A key belongs to a certificate, and not to one set after it.
        let cert = tls_fixtures().join("client.pem");
        let cert = cert.to_str().unwrap();
        let cleared = h.instance_set(&key, InstanceKey::ClientCert, cert, cwd).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        want.remove("client_key");
        want.insert("client_cert".to_owned(), cert.into());
        saved(&mut h, &want);

        for k in [InstanceKey::CaFile, InstanceKey::SshHost] {
            assert_eq!(h.instance_unset(&key, k).unwrap(), [k]);
            want.remove(k.as_str());
            saved(&mut h, &want);
        }
        assert!(h.warnings().is_empty(), "{:?}", h.warnings());
    }

    #[test]
    fn login_debug_never_prints_the_token() {
        let l = Login {
            user: "u".into(),
            token: Some("s3cr3t".into()),
            scopes: vec![],
            kind: None,
            web_session: Some("c00k1e".into()),
            extra: toml::Table::new(),
        };
        let s = format!("{l:?}");
        assert!(!s.contains("s3cr3t"), "{s}");
        assert!(!s.contains("c00k1e"), "{s}");
        assert!(s.contains("redacted"), "{s}");
    }

    fn known(urls: &[&str]) -> Hosts {
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        for url in urls {
            hosts.add_host(url).unwrap();
        }
        hosts
    }

    /// Bug this prevents: a password in an address in `hosts.toml` printed wherever fjo prints the
    /// address, and every request refused because the address never matched itself.
    #[test]
    fn a_password_in_an_address_is_dropped_on_load_and_never_said() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let load = |text: &str| {
            std::fs::write(&path, text).unwrap();
            Hosts::load_at(&path)
        };
        let mut hosts =
            load("[[hosts]]\nname = \"h/f1\"\nurl = \"http://me:s3cr/e@t@h/f1\"\n").unwrap();
        assert_eq!(hosts.urls().collect::<Vec<_>>(), ["http://h/f1"]);
        let env = MapEnv::new().with("FJO_TOKEN", "t").with("FJO_HOST", "https://me:s3cret@h/f1");
        for e in [
            hosts.adopt_env_host(None, &env).unwrap_err(),
            hosts.resolve_host(None, &env).unwrap_err(),
            HostKey::parse("https://me:s3cret@h x/y").unwrap_err(),
            HostKey::parse("me:s3cret@h:port").unwrap_err(),
            load("[[hosts]]\nname = \"h\"\nurl = \"u\"\ntoken = \"s3cret\" x\n").unwrap_err(),
        ] {
            assert!(!e.to_string().contains("s3cr"), "{e}");
        }
        let e = load("a = 1\n[[hosts]]\nname = 3 3\n").unwrap_err().to_string();
        assert!(e.contains("line 3"), "{e}");
    }

    /// Bug this prevents: a host named with `https://` being used in the clear because
    /// `hosts.toml` says http, and `https://h:80` taken for `h` once its scheme was dropped.
    #[test]
    fn a_named_host_is_found_by_the_scheme_and_port_it_was_given() {
        let is = |urls: &[&str], given: &str| {
            known(urls).resolve(&NamedHost::parse(given).unwrap()).map(|k| k.to_string())
        };
        for (urls, given, key) in [
            (&["https://h"][..], "h", "h"),
            (&["https://h"], "https://H:443/", "h"),
            (&["https://h"], "h:443", "h"),
            (&["http://h"], "h", "h"),
            (&["http://h"], "h:80", "h"),
            // A port without a scheme is that port, however fjo talks to it.
            (&["http://h:443"], "h:443", "h:443"),
            (&["https://h:80"], "h:80", "h:80"),
            (&["https://h:80"], "https://h:80", "h:80"),
            (&["http://h:3000"], "h:3000", "h:3000"),
            (&["http://h", "http://h/f1"], "h/f1", "h/f1"),
            (&["https://h/f1"], "ssh://git@h:2222/f1", "h/f1"),
        ] {
            assert_eq!(is(urls, given).unwrap(), key, "{given} among {urls:?}");
        }
        for (urls, given) in [
            (&["http://h"][..], "https://h"),
            (&["https://h"], "http://h"),
            (&["https://h"], "h:80"),
            (&["http://h"], "h:443"),
            (&["http://h:3000"], "https://h:3000"),
            (&["http://h/f1"], "https://h/f1"),
        ] {
            let e = is(urls, given).expect_err(given);
            assert!(matches!(e.kind(), ErrorKind::Usage(_)), "{given} among {urls:?}: {e:?}");
            assert!(e.to_string().contains(urls[0]), "{e}");
        }
        for (urls, given) in [
            (&["https://h"][..], "https://h:80"),
            (&["https://h:80"], "h"),
            (&["https://h:80"], "http://h"),
            (&["https://h"], "h/f1"),
            (&["https://h/f1"], "h"),
        ] {
            let e = is(urls, given).expect_err(given);
            assert!(matches!(e.kind(), ErrorKind::UnknownHost { .. }), "{given}: {e:?}");
        }
    }

    /// The text of a named host, in an error or a suggested command, names the same host again.
    #[test]
    fn a_named_host_prints_as_something_that_names_it() {
        for (given, shown) in [
            ("https://h", "h"),
            ("https://h:80", "https://h:80"),
            ("http://h", "http://h"),
            ("h:80", "http://h"),
            ("h:443", "h"),
            ("http://localhost:3000/f1/", "localhost:3000/f1"),
            ("https://localhost", "https://localhost"),
        ] {
            let named = NamedHost::parse(given).unwrap();
            assert_eq!(named.to_string(), shown);
            let again = NamedHost::parse(shown).unwrap();
            assert_eq!(again.key(), named.key(), "{given}");
            assert_eq!(again.effective_scheme(), named.effective_scheme(), "{given}");
        }
    }

    /// Bug this prevents: `-R http://h/f1/o/r` asking the instance at the root of `h`, with its
    /// token, for `o/r`.
    #[test]
    fn a_repository_is_on_the_instance_with_the_longest_prefix() {
        let hosts = known(&["https://h", "https://h/f1", "https://h/f1/deep", "https://only/f1"]);
        let on = |repo: &str| {
            hosts.resolve_repo(&repo.parse().unwrap()).map(|key| key.map(|k| k.to_string()))
        };
        assert_eq!(on("o/r").unwrap(), None);
        for (repo, key) in [
            ("h/o/r", "h"),
            ("https://h/f1/o/r.git", "h/f1"),
            ("h/f1/deep/o/r", "h/f1/deep"),
            ("only/f1/o/r", "only/f1"),
        ] {
            assert_eq!(on(repo).unwrap().as_deref(), Some(key), "{repo}");
        }
        for not_a_repo in ["h/f1/r", "h/f1/o/r/issues", "h/f2/o/r"] {
            let e = on(not_a_repo).expect_err(not_a_repo);
            assert!(e.to_string().contains("owner/name"), "{not_a_repo}: {e}");
        }
        for unknown in ["only/o/r", "other/o/r", "https://h:80/o/r"] {
            let e = on(unknown).expect_err(unknown);
            assert!(matches!(e.kind(), ErrorKind::UnknownHost { .. }), "{unknown}: {e:?}");
        }
        assert!(matches!(on("http://h/f1/o/r").unwrap_err().kind(), ErrorKind::Usage(_)));
    }

    /// `auth login` is how a host is moved to https; the login it already has stays.
    #[test]
    fn adding_a_host_over_another_scheme_moves_it_there() {
        let mut hosts = known(&["http://h"]);
        let key = hosts.keys()[0].clone();
        hosts.add_login(&key, "me", None, Vec::new(), None).unwrap();
        assert_eq!(hosts.add_host("h").unwrap().url, "http://h", "no scheme, no opinion");
        assert_eq!(hosts.add_host("https://h").unwrap().url, "https://h");
        assert_eq!(hosts.hosts().len(), 1);
        assert!(hosts.get(&key).unwrap().login("me").is_some());
        assert_eq!(hosts.add_host("http://h:443").unwrap().name.as_str(), "h:443");
        assert_eq!(hosts.hosts().len(), 2);
    }

    /// Bug this prevents: a job or a shell with `FORGEJO_HOST=https://h` adopting nothing and
    /// going to `http://h` because `hosts.toml` has that.
    #[test]
    fn a_host_from_the_environment_keeps_its_scheme() {
        let env = MapEnv::new().with("FORGEJO_HOST", "https://h").with("FORGEJO_TOKEN", "t");
        let mut hosts = known(&["http://h"]);
        assert!(hosts.adopt_env_host(None, &env).is_err());
        assert!(hosts.resolve_host(None, &env).is_err());
    }

    /// Bug this prevents: `active = "h:443"` beside `name = "h"` no longer naming it, so every
    /// command said no host was set up.
    #[test]
    fn active_names_a_host_whichever_of_the_two_spells_out_a_default_port() {
        let active = |active: &str, hosts: &[(&str, &str)]| {
            let hosts: String = hosts
                .iter()
                .map(|(name, url)| format!("[[hosts]]\nname = \"{name}\"\nurl = \"{url}\"\n"))
                .collect();
            let mut file: HostsFile =
                toml::from_str(&format!("active = \"{active}\"\n{hosts}")).unwrap();
            file.settle_ports();
            let active = file.active.unwrap();
            file.hosts.into_iter().find(|h| h.name == active).map(|h| h.url)
        };
        let other = ("other", "https://other");
        for (written, name, url) in [
            ("h:443", "h", "https://h"),
            ("h", "h:443", "https://h"),
            ("h:80", "h", "http://h"),
            ("h", "h:80", "http://h"),
            ("h:443", "h:443", "http://h:443"),
            ("h:443/f1", "h/f1", "https://h/f1"),
        ] {
            let found = active(written, &[other, (name, url)]);
            assert_eq!(found.as_deref(), Some(url), "active = {written}, name = {name}");
        }
        // Two could answer to it: the one spelled the same does.
        let both = [("h", "https://h"), ("h:443", "http://h:443")];
        assert_eq!(active("h:443", &both).as_deref(), Some("http://h:443"));
    }

    /// Bug this prevents: `--host http://me:pw@h/f1` coming back, password and all, in the
    /// commands fjo suggests. What is left still names the same instance.
    #[test]
    fn a_host_in_a_suggested_command_has_no_credentials() {
        for (typed, flag) in [
            ("http://me:pw@h/f1", "http://h/f1"),
            ("https://me:pw@h:3000", "h:3000"),
            ("me:pw@h/f1", "h/f1"),
            ("me:p@w@h", "h"),
            ("git@h", "h"),
            ("h/f1", "h/f1"),
        ] {
            assert_eq!(HostFlag::typed(typed).as_str(), flag, "{typed}");
        }
        for unreadable in ["https://me:pw@", "ht!tp://me:pw@h h", "https://me:pw@h:notaport/x"] {
            let flag = HostFlag::typed(unreadable);
            assert!(!flag.as_str().contains("pw"), "{unreadable}: {flag:?}");
        }
    }
}
