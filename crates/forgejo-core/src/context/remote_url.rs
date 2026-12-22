//! Turning a git remote URL into `(host, subpath, owner, name)`.
//!
//! Every row of the test table at the bottom of this file is a bug someone actually hits, so
//! the parser is written against that table rather than against a URL grammar. The two rules
//! that are easy to get wrong:
//!
//! **1. Match the host before splitting `owner/name`.** The tempting shortcut is "take the
//! last two path segments". It happens to work for `https://example.org/forgejo/owner/repo`
//! — and that is exactly the problem: it works by accident, and then breaks on a trailing
//! slash, on a bare `https://host/owner`, and on any future nested-group layout. Doing a
//! longest-prefix match against the *configured* hosts first means the subpath is removed
//! because we know it is a subpath, not because of where it happens to sit in the string.
//!
//! **2. `:` in an scp-like URL is not a port.** `git@host:owner/repo.git` has no scheme and
//! no port; the colon separates host from path, and everything after it is the path, as git
//! reads it: `git@host:2024/repo.git` is the repository `repo` of the owner `2024`. A port is
//! written only in the `ssh://` form, which is what Forgejo advertises for an SSH server off port
//! 22.
//!
//! ## SSH aliases: named, not discovered
//!
//! `git@work-forge:o/r` yields the host `work-forge`, an `~/.ssh/config` `Host` alias that only
//! ssh can resolve. It resolves once the instance's `ssh_host` setting names it
//! (`fjo config set ssh_host work-forge --host git.example.org`): every [`RemoteTarget`] carries
//! its host's alias, and an SSH-like URL matches either. Until then the remote matches nothing,
//! and [`crate::ErrorKind::RemoteHostUnknown`] says how to name it.
//!
//! `~/.ssh/config` itself is still **not** read. Reading it properly means implementing `Match`,
//! `Include`, and token expansion; shelling out to `ssh -G` costs a process spawn on every
//! invocation. Naming the alias once is cheaper than either.

use crate::config::{HostKey, HostPart, SshHost, hosts};
use crate::types::RepoSlug;
use crate::types::TypedUrl;

/// A remote URL, decomposed. Credentials are dropped during parsing and never stored, so no
/// field of this struct can leak a token into a log line or a `--debug` dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUrl {
    /// Lowercased scheme, or `None` for the scp-like form.
    pub scheme: Option<String>,
    /// Lowercased hostname. Bracketed for IPv6 literals (`[::1]`).
    pub host: String,
    /// The port as written, before any SSH filtering; `None` when none was written or it is the
    /// scheme's default for HTTP (443, or 80 for `http`), which names no other instance.
    pub port: Option<u16>,
    /// The path with no leading or trailing slash and no trailing `.git`. Still includes any
    /// subpath prefix, because only the configured host list can tell a prefix from an owner.
    pub path: String,
}

impl RemoteUrl {
    /// Whether this URL reaches the instance over SSH (or the bare `git://` protocol).
    ///
    /// The distinction exists solely for the port: an SSH port is unrelated to the port the
    /// API listens on, so `ssh://git@host:2222/o/r` and `https://host/o/r` are the same
    /// instance. Treating 2222 as part of the host identity would leave the SSH remote
    /// matching nothing.
    pub fn is_ssh_like(&self) -> bool {
        matches!(self.scheme.as_deref(), None | Some("ssh") | Some("git") | Some("git+ssh"))
    }

    /// The host identity: `host[:port]`, with the port kept only when it distinguishes one
    /// instance from another — that is, for HTTP(S) on a non-default port.
    pub fn authority(&self) -> String {
        let default = self.scheme.as_deref().and_then(hosts::default_port);
        match self.port {
            Some(p) if !self.is_ssh_like() && default != Some(p) => format!("{}:{p}", self.host),
            _ => self.host.clone(),
        }
    }

    /// Whether it is fetched over HTTP(S), so that its authority is the instance's own.
    pub fn is_http(&self) -> bool {
        matches!(self.scheme.as_deref(), Some("http" | "https"))
    }

    /// Whether `key` is this remote's host, read as every host is read
    /// ([`HostKey::same_host`]), so an scp-style remote's Unicode or IP-address spelling matches
    /// the saved one.
    fn matches(&self, key: &HostKey) -> bool {
        // Hostnames only over SSH: neither side's port is meaningful there.
        let part = if self.is_ssh_like() { HostPart::Hostname } else { HostPart::Authority };
        key.same_host(&self.authority(), part)
    }

    /// Whether this is an SSH remote on `alias`: the same host, and the same port when the
    /// alias names one, a remote that names none being on SSH's own, 22. An HTTP(S) remote
    /// never matches an SSH alias.
    pub(crate) fn matches_alias(&self, alias: &SshHost) -> bool {
        self.is_ssh_like()
            && alias.host() == self.host
            && alias.port().is_none_or(|p| self.port.unwrap_or(SSH_PORT) == p)
    }
}

/// The port an SSH remote that names none is on.
const SSH_PORT: u16 = 22;

/// What a remote URL is matched against: a configured host's key, plus the name it goes by in
/// SSH remotes, if one is set. [`crate::config::Hosts::remote_targets`] has every saved host's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteTarget<'a> {
    pub key: &'a HostKey,
    pub ssh_host: Option<&'a SshHost>,
}

/// The outcome of matching a remote URL against the configured hosts.
///
/// Five cases rather than an `Option`, because the caller needs to tell them apart: a URL we
/// could not parse is skipped silently, an unconfigured host becomes
/// [`crate::ErrorKind::RemoteHostUnknown`] naming that host, and a matched host with a
/// non-repository path is a different message again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution<'a> {
    Matched {
        host: &'a HostKey,
        slug: RepoSlug,
    },
    /// Parsed, but no configured host matches. `url` is what we saw: its
    /// [`RemoteUrl::authority`] is the host an error names, and [`RemoteUrl::is_ssh_like`] says
    /// whether it could be an SSH alias.
    UnknownHost {
        url: RemoteUrl,
    },
    /// An SSH URL on a name that more than one configured host goes by: nothing in it says which.
    Ambiguous {
        url: RemoteUrl,
        hosts: Vec<&'a HostKey>,
    },
    /// A configured host matched, but the remaining path is not exactly `owner/name`.
    NotARepoPath {
        host: &'a HostKey,
        path: String,
    },
    /// Not a URL this parser understands — a local path, a `file://` URL, junk.
    Unparseable,
}

/// Parses a remote URL. Returns `None` for anything that is not a forge URL: a local path, a
/// `file://` clone, an empty string.
///
/// Local paths are rejected rather than best-effort parsed because a bare directory has no
/// host, and inventing one would produce a confident, wrong answer.
pub fn parse(input: &str) -> Option<RemoteUrl> {
    let t = input.trim();
    if t.is_empty() {
        return None;
    }
    // Local paths and explicit file URLs have no host to speak of.
    if t.starts_with('/') || t.starts_with('.') || t.starts_with('~') {
        return None;
    }

    let (scheme, rest) = match t.split_once("://") {
        Some((s, r)) => (Some(s.to_ascii_lowercase()), r),
        None => (None, t),
    };
    if matches!(scheme.as_deref(), Some("file")) {
        return None;
    }

    let (host, port, path) = match scheme {
        Some(_) => {
            // scheme://[user[:pass]@]host[:port]/path, read by the standard as every parser
            // reads it; one it reads otherwise than it was typed is not a remote this reads.
            let site = TypedUrl::parse_site(t).ok()?;
            (site.host().to_owned(), site.port(), site.path().trim_start_matches('/').to_owned())
        }
        None => {
            // scp-like: [user@]host:path; the path may start with digits (an owner `2024`).
            let after_user = strip_userinfo(rest);
            let (host_part, tail) = split_scp(after_user)?;
            let (host, host_port) = split_host_port(host_part)?;
            // `host:port:path` is not a thing; a port in the authority position of an
            // scp-like URL means the input was malformed.
            if host_port.is_some() {
                return None;
            }
            (host.to_owned(), None, tail.to_owned())
        }
    };

    if host.is_empty() || host.contains(' ') {
        return None;
    }

    Some(RemoteUrl { scheme, host: host.to_ascii_lowercase(), port, path: clean_path(&path) })
}

/// The hosts whose `ssh_host` names this SSH remote. One that names the port too is about that
/// server alone, so those come before the ones that take any port. More than one left is a tie.
pub(crate) fn called<'a, 'k>(
    url: &RemoteUrl,
    known: &'k [RemoteTarget<'a>],
) -> Vec<&'k RemoteTarget<'a>> {
    let on = |ported: bool| -> Vec<&'k RemoteTarget<'a>> {
        let named = |a: &SshHost| a.port().is_some() == ported && url.matches_alias(a);
        known.iter().filter(|t| t.ssh_host.is_some_and(named)).collect()
    };
    let exact = on(true);
    if exact.is_empty() { on(false) } else { exact }
}

/// Matches a remote URL against the configured hosts, longest subpath prefix first, and only
/// then splits the remainder into exactly `owner/name`.
///
/// An SSH URL says no more than a hostname and a port, so an `ssh_host` that names it is asked
/// first: of two installs on one hostname it says which. A name that two hosts go by, by their
/// `ssh_host` or because it is one's `ssh_host` and another's own, is
/// [`Resolution::Ambiguous`]: a pick would send a write to the wrong instance. So is a hostname
/// that several hosts have, unless the path says which. The port of an SSH URL says nothing: it is
/// the SSH server's, and a host's is its web server's.
pub fn resolve<'a>(input: &str, known: &[RemoteTarget<'a>]) -> Resolution<'a> {
    let Some(url) = parse(input) else {
        return Resolution::Unparseable;
    };

    let named = called(&url, known);
    if let [first, ..] = named[..] {
        let on_name = |t: &&RemoteTarget<'_>| url.matches(t.key);
        let mut hosts: Vec<&HostKey> = named.iter().map(|t| t.key).collect();
        if !named.iter().any(on_name) {
            hosts.extend(known.iter().filter(on_name).map(|t| t.key));
        }
        if hosts.len() > 1 {
            return Resolution::Ambiguous { url, hosts };
        }
        if known.len() > 1 {
            return resolve(input, &[*first]);
        }
    }

    let segments = hosts::split_segments(&url.path);
    // Authority filtering is the only thing this does differently from `Hosts::match_prefix`:
    // an SSH remote's port is not the API port, so `RemoteUrl::matches` compares hostnames
    // for SSH and `host:port` for HTTP(S). The prefix walk itself is shared, so the two
    // callers cannot drift apart.
    let on_host: Vec<&HostKey> = known.iter().map(|t| t.key).filter(|k| url.matches(k)).collect();
    let candidates = on_host.iter().map(|k| (*k, k.read_subpath()));
    let below = hosts::longest_subpath_prefix(candidates, &segments);
    if url.is_ssh_like() && several(&on_host) {
        // The one install whose prefix is written before an `owner/name` is said by the URL. Any
        // other path is on whichever of them, whatever it begins with.
        return match below {
            Some((host, skip)) if skip > 0 && segments.len() == skip + 2 => {
                repo_path(host, &segments[skip..])
            }
            _ => Resolution::Ambiguous { url, hosts: on_host },
        };
    }
    if let Some((host, skip)) = below {
        // Forgejo's SSH paths never carry the subpath, so for an SSH remote a "subpath" that
        // leaves no `owner/name` behind was the owner: `git@example.org:forgejo/tea` is the
        // repository tea of the owner forgejo on the install at example.org/forgejo.
        return match repo_path(host, &segments[skip..]) {
            Resolution::NotARepoPath { .. } if url.is_ssh_like() && skip > 0 => {
                repo_path(host, &segments)
            }
            found => found,
        };
    }

    // Forgejo's SSH paths are `owner/name` even on a subpath install, so an SSH remote on the
    // install's alias or its own host takes the whole path, with no subpath to strip.
    let on_it = named.first().map(|t| t.key).or(on_host.first().copied());
    match on_it.filter(|_| url.is_ssh_like()) {
        Some(host) => repo_path(host, &segments),
        None => Resolution::UnknownHost { url },
    }
}

/// Whether `hosts` are more than one instance, rather than one saved under two names, which is
/// refused as such where the host is looked up.
fn several(hosts: &[&HostKey]) -> bool {
    hosts.first().is_some_and(|first| {
        hosts.iter().any(|other| !first.same_host(other.as_str(), HostPart::Site))
    })
}

/// `segments` as exactly `owner/name` on `host`, or why not.
fn repo_path<'a>(host: &'a HostKey, segments: &[&str]) -> Resolution<'a> {
    match segments {
        [owner, name] => Resolution::Matched { host, slug: RepoSlug::new(*owner, *name) },
        rest => Resolution::NotARepoPath { host, path: rest.join("/") },
    }
}

/// `ssh_url` (as the API advertises it) with its host replaced by `alias`, keeping the user and
/// the path: `git@ssh.example:o/r.git` becomes `git@work-forge:o/r.git`. A remote written this
/// way goes through the user's `~/.ssh/config`, and resolves again through `ssh_host`.
///
/// An alias that names a port gets it; one that does not keeps the URL's own port, since an
/// instance's SSH server on a non-standard port is still there behind the alias. Either way a
/// port is written in the `ssh://` form, because the scp-like form cannot carry one.
/// `None` when `ssh_url` is not an SSH URL.
pub fn with_ssh_host(ssh_url: &str, alias: &SshHost) -> Option<String> {
    let t = ssh_url.trim();
    let (scheme, user, port, path) = match t.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if !matches!(scheme.as_str(), "ssh" | "git+ssh") {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let (_, port) = split_host_port(strip_userinfo(authority))?;
            (Some(scheme), user_of(authority), port, path)
        }
        None => {
            let user = user_of(t.split_once(':')?.0);
            let (_, path) = split_scp(strip_userinfo(t))?;
            (None, user, None, path)
        }
    };
    let host = alias.host();
    // The alias's own port wins; without one, the instance's SSH port is kept (in the `ssh://`
    // form, the only one that carries a port), since an alias need not set a `Port`.
    Some(match (scheme, alias.port().or(port)) {
        (Some(scheme), Some(port)) => format!("{scheme}://{user}{host}:{port}/{path}"),
        (Some(scheme), None) => format!("{scheme}://{user}{host}/{path}"),
        (None, Some(port)) => format!("ssh://{user}{host}:{port}/{path}"),
        (None, None) => format!("{user}{host}:{path}"),
    })
}

/// `user@` from an authority, or empty when it has none.
fn user_of(authority: &str) -> &str {
    authority.rsplit_once('@').map_or("", |(user, _)| &authority[..=user.len()])
}

/// Drops `user[:password]@`. Userinfo cannot contain an unescaped `@`, so the *last* `@` is
/// the separator; splitting on the first would corrupt an authority for no benefit.
fn strip_userinfo(authority: &str) -> &str {
    authority.rsplit_once('@').map_or(authority, |(_creds, rest)| rest)
}

/// Splits `host[:port]`, keeping IPv6 literals bracketed.
fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &authority[..end + 2];
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p.parse().ok()?),
            None if after.is_empty() => None,
            None => return None,
        };
        return Some((host, port));
    }
    match authority.split_once(':') {
        None => Some((authority, None)),
        Some((h, "")) => Some((h, None)),
        Some((h, p)) => Some((h, Some(p.parse().ok()?))),
    }
}

/// Splits the scp-like `host:tail` at the colon that separates host from path.
fn split_scp(s: &str) -> Option<(&str, &str)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let tail = rest[end + 1..].strip_prefix(':')?;
        return Some((&s[..end + 2], tail));
    }
    let (host, tail) = s.split_once(':')?;
    Some((host, tail))
}

/// Normalizes a path: no leading or trailing slashes, no trailing `.git`.
///
/// Order matters — `trim_end_matches('/')` before stripping `.git`, so
/// `https://host/o/r.git/` works. Trailing slashes come from copy-pasting out of a browser
/// address bar and are the reason "last two segments" parsers produce an empty repo name.
fn clean_path(path: &str) -> String {
    let p = path.trim_matches('/');
    p.strip_suffix(".git").unwrap_or(p).trim_end_matches('/').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(s: &str) -> HostKey {
        HostKey::parse(s).unwrap()
    }

    /// Targets for `keys`, none with an SSH alias.
    fn plain(keys: &[HostKey]) -> Vec<RemoteTarget<'_>> {
        keys.iter().map(|key| RemoteTarget { key, ssh_host: None }).collect()
    }

    fn alias(s: &str) -> SshHost {
        s.parse().unwrap()
    }

    fn matched(r: Resolution<'_>) -> (String, String) {
        match r {
            Resolution::Matched { host, slug } => (host.to_string(), slug.to_string()),
            other => panic!("did not resolve: {other:?}"),
        }
    }

    /// Every row here is a real bug: a form that a naive parser gets wrong, and that a user
    /// then reports as "fjo says my repo is not on a configured host".
    #[test]
    fn every_remote_url_form() {
        struct Row {
            input: &'static str,
            /// The configured host this remote must match.
            configured: &'static str,
            /// Expected host key, subpath, owner, name after resolution.
            host: &'static str,
            subpath: &'static str,
            owner: &'static str,
            name: &'static str,
            note: &'static str,
        }

        let rows = [
            Row {
                input: "https://git.example.org/owner/repo.git",
                configured: "git.example.org",
                host: "git.example.org",
                subpath: "",
                owner: "owner",
                name: "repo",
                note: "trailing .git is stripped",
            },
            Row {
                input: "http://git.example.org:3000/owner/repo",
                configured: "http://git.example.org:3000",
                host: "git.example.org:3000",
                subpath: "",
                owner: "owner",
                name: "repo",
                note: "a non-default HTTP port is part of the host identity",
            },
            Row {
                input: "ssh://git@git.example.org:2222/owner/repo.git",
                configured: "https://git.example.org",
                host: "git.example.org",
                subpath: "",
                owner: "owner",
                name: "repo",
                note: "the SSH port is ignored: it is not the API port",
            },
            Row {
                input: "git@git.example.org:owner/repo.git",
                configured: "git.example.org",
                host: "git.example.org",
                subpath: "",
                owner: "owner",
                name: "repo",
                note: "scp-like: no scheme, and ':' separates host from path, not a port",
            },
            Row {
                input: "git@git.example.org:2024/repo.git",
                configured: "git.example.org",
                host: "git.example.org",
                subpath: "",
                owner: "2024",
                name: "repo",
                note: "scp-like: digits after ':' are an owner, as git reads them, never a port",
            },
            Row {
                input: "https://example.org/forgejo/owner/repo.git",
                configured: "https://example.org/forgejo",
                host: "example.org/forgejo",
                subpath: "forgejo",
                owner: "owner",
                name: "repo",
                note: "subpath install: ROOT_URL carries a path prefix",
            },
            Row {
                input: "https://user:tok@git.example.org/o/r.git",
                configured: "git.example.org",
                host: "git.example.org",
                subpath: "",
                owner: "o",
                name: "r",
                note: "credentials are stripped and never retained",
            },
        ];

        for r in rows {
            let known = [key(r.configured)];
            match resolve(r.input, &plain(&known)) {
                Resolution::Matched { host, slug } => {
                    assert_eq!(host.as_str(), r.host, "host for {:?} ({})", r.input, r.note);
                    assert_eq!(host.subpath(), r.subpath, "subpath for {:?}", r.input);
                    assert_eq!(slug.owner, r.owner, "owner for {:?}", r.input);
                    assert_eq!(slug.name, r.name, "name for {:?}", r.input);
                }
                other => panic!("{:?} ({}) did not resolve: {other:?}", r.input, r.note),
            }
            // No form may retain credentials, in any field, ever.
            let parsed = parse(r.input).unwrap();
            assert!(!format!("{parsed:?}").contains("tok"), "credentials kept: {parsed:?}");
        }
    }

    #[test]
    fn scp_like_colon_is_not_a_port() {
        // The single most common misparse: reading `owner` as a port number and failing.
        let u = parse("git@git.example.org:owner/repo.git").unwrap();
        assert_eq!(u.host, "git.example.org");
        assert_eq!(u.port, None);
        assert_eq!(u.path, "owner/repo");
        assert!(u.is_ssh_like());
    }

    /// Bug this prevents: an owner named with digits (`2024`) read as an SSH port, so its
    /// repositories resolve as `repo` alone and every command fails to find them.
    #[test]
    fn an_scp_like_tail_is_always_a_path() {
        let u = parse("git@git.example.org:2024/repo.git").unwrap();
        assert_eq!(u.port, None);
        assert_eq!(u.path, "2024/repo");
        assert_eq!(u.authority(), "git.example.org");
    }

    #[test]
    fn ssh_port_does_not_break_matching_but_http_port_does() {
        let known = [key("git.example.org")];
        // An SSH remote on a nonstandard port still matches the plain configured host.
        assert!(matches!(
            resolve("ssh://git@git.example.org:2222/o/r", &plain(&known)),
            Resolution::Matched { .. }
        ));
        // An HTTP remote on a nonstandard port is a *different* instance and must not.
        assert!(matches!(
            resolve("http://git.example.org:3000/o/r", &plain(&known)),
            Resolution::UnknownHost { .. }
        ));
    }

    #[test]
    fn longest_prefix_before_owner_name_split() {
        // With both hosts configured, `forgejo` must be read as the subpath and not as the
        // owner — the "last two segments" rule gets this right by accident and then gets
        // `https://example.org/forgejo/owner` wrong.
        let known = [key("https://example.org"), key("https://example.org/forgejo")];
        match resolve("https://example.org/forgejo/owner/repo.git", &plain(&known)) {
            Resolution::Matched { host, slug } => {
                assert_eq!(host.as_str(), "example.org/forgejo");
                assert_eq!(slug.to_string(), "owner/repo");
            }
            other => panic!("{other:?}"),
        }
        // And a root-install repo on the same authority still resolves to the root host.
        match resolve("https://example.org/owner/repo", &plain(&known)) {
            Resolution::Matched { host, slug } => {
                assert_eq!(host.as_str(), "example.org");
                assert_eq!(slug.to_string(), "owner/repo");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn trailing_slashes_and_git_suffix() {
        for input in [
            "https://git.example.org/owner/repo/",
            "https://git.example.org/owner/repo.git",
            "https://git.example.org/owner/repo.git/",
        ] {
            let u = parse(input).unwrap();
            assert_eq!(u.path, "owner/repo", "input {input:?}");
        }
    }

    #[test]
    fn matched_host_with_a_non_repo_path() {
        let known = [key("git.example.org")];
        // One segment is not a repository, and neither are three.
        assert!(matches!(
            resolve("https://git.example.org/owner", &plain(&known)),
            Resolution::NotARepoPath { .. }
        ));
        assert!(matches!(
            resolve("https://git.example.org/a/b/c", &plain(&known)),
            Resolution::NotARepoPath { .. }
        ));
    }

    #[test]
    fn local_paths_and_junk_are_unparseable_not_wrong() {
        // Skipping these is the point: a local remote is not a forge and must not produce a
        // confident, wrong host.
        for input in ["/srv/git/repo.git", "../sibling", "~/repos/x", "file:///srv/git/x", ""] {
            assert_eq!(parse(input), None, "input {input:?}");
        }
    }

    #[test]
    fn an_ssh_alias_without_ssh_host_is_an_unknown_host() {
        // ~/.ssh/config is not read, so an alias nobody named is an unknown host, the specific
        // failure whose message says how to name it, not a silent misparse.
        let known = [key("git.example.org")];
        match resolve("git@work-forge:o/r.git", &plain(&known)) {
            Resolution::UnknownHost { url } => {
                assert_eq!(url.authority(), "work-forge");
                assert!(url.is_ssh_like());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_ssh_alias_resolves_through_ssh_host() {
        let keys = [key("git.example.org"), key("codeberg.org")];
        let forge = alias("work-forge");
        let known = [
            RemoteTarget { key: &keys[0], ssh_host: Some(&forge) },
            RemoteTarget { key: &keys[1], ssh_host: None },
        ];
        for input in ["git@work-forge:o/r.git", "ssh://git@WORK-FORGE:2222/o/r", "work-forge:o/r"] {
            assert_eq!(
                matched(resolve(input, &known)),
                ("git.example.org".to_owned(), "o/r".to_owned()),
                "{input}"
            );
        }
        // The host's own name still resolves, and another host is untouched.
        assert_eq!(matched(resolve("git@codeberg.org:a/b", &known)).0, "codeberg.org");
        assert_eq!(matched(resolve("git@git.example.org:o/r", &known)).0, "git.example.org");
    }

    /// Bug this prevents: a remote on a name two hosts go by taken for the first one saved, so a
    /// write went to the wrong instance.
    #[test]
    fn a_name_two_hosts_go_by_is_never_a_pick() {
        let keys = [
            key("a.example"),
            key("b.example"),
            key("https://h.example/f1"),
            key("https://h.example/f2"),
        ];
        let resolved = |url: &str, aliases: [&str; 4]| {
            let aliases = aliases.map(|a| (!a.is_empty()).then(|| alias(a)));
            let known: Vec<_> = keys
                .iter()
                .zip(&aliases)
                .map(|(key, a)| RemoteTarget { key, ssh_host: a.as_ref() })
                .collect();
            match resolve(url, &known) {
                Resolution::Matched { host, .. } => host.to_string(),
                Resolution::Ambiguous { hosts, .. } => {
                    let hosts: Vec<_> = hosts.iter().map(ToString::to_string).collect();
                    format!("tie: {}", hosts.join(", "))
                }
                other => panic!("{url}: {other:?}"),
            }
        };
        let tie = "tie: a.example, b.example";
        assert_eq!(resolved("git@forge:o/r", ["forge", "forge", "", ""]), tie);
        assert_eq!(resolved("ssh://git@forge:22/o/r", ["forge:22", "forge:22", "", ""]), tie);
        // The one on the exact port is meant, in either order; without a port, SSH's own is.
        for (one, two) in [(0, 1), (1, 0)] {
            let mut aliases = [""; 4];
            (aliases[one], aliases[two]) = ("forge", "forge:2222");
            let on = |i: usize| keys[i].to_string();
            assert_eq!(resolved("ssh://git@forge:2222/o/r", aliases), on(two));
            assert_eq!(resolved("git@forge:o/r", aliases), on(one));
        }
        // One host's `ssh_host` is another's own name.
        assert_eq!(resolved("git@b.example:o/r", ["b.example", "", "", ""]), tie);
        // Installs on one hostname are told apart by the one that has it.
        let f2 = ["", "", "", "h.example"];
        assert_eq!(resolved("git@h.example:o/r", f2), "h.example/f2");
        assert_eq!(resolved("ssh://git@h.example/f2/o/r", f2), "h.example/f2");
        // Only the name both have is in doubt.
        assert_eq!(resolved("git@b.example:o/r", ["forge", "forge", "", ""]), "b.example");
        assert_eq!(resolved("https://a.example/o/r", ["b.example", "", "", ""]), "a.example");
    }

    #[test]
    fn ssh_host_with_port_must_match_the_port() {
        let keys = [key("git.example.org")];
        let forge = alias("ssh.example.org:2222");
        let known = [RemoteTarget { key: &keys[0], ssh_host: Some(&forge) }];
        assert_eq!(matched(resolve("ssh://git@ssh.example.org:2222/o/r", &known)).1, "o/r");
        // An alias on port 22 matches a remote that names no port, which is on 22.
        let on_22 = alias("ssh.example.org:22");
        let at_22 = [RemoteTarget { key: &keys[0], ssh_host: Some(&on_22) }];
        for input in [
            "git@ssh.example.org:o/r.git",
            "ssh://git@ssh.example.org/o/r",
            "ssh://git@ssh.example.org:22/o/r",
        ] {
            assert_eq!(matched(resolve(input, &at_22)).1, "o/r", "{input}");
        }
        for other in ["ssh://git@ssh.example.org:22/o/r", "git@ssh.example.org:o/r.git"] {
            assert!(
                matches!(resolve(other, &known), Resolution::UnknownHost { .. }),
                "{other} is on another port"
            );
        }
    }

    /// Forgejo serves SSH paths as `owner/name` even when its web UI lives under a subpath, so the
    /// subpath must not be stripped from (or demanded of) an alias match.
    #[test]
    fn ssh_host_match_on_a_subpath_install_has_no_subpath_in_the_path() {
        let keys = [key("https://example.org/forgejo")];
        let forge = alias("work-forge");
        let known = [RemoteTarget { key: &keys[0], ssh_host: Some(&forge) }];
        assert_eq!(
            matched(resolve("git@work-forge:owner/repo.git", &known)),
            ("example.org/forgejo".to_owned(), "owner/repo".to_owned())
        );
        assert!(matches!(
            resolve("git@work-forge:forgejo/owner/repo.git", &known),
            Resolution::NotARepoPath { .. }
        ));
    }

    /// Bug this prevents: an SSH remote of a subpath install (`git@example.org:o/r`, which is
    /// how Forgejo writes it, with no subpath) resolving only once `ssh_host` named the host.
    #[test]
    fn an_ssh_remote_of_a_subpath_install_resolves_without_ssh_host() {
        let keys = [key("https://example.org/forgejo")];
        let known = plain(&keys);
        for input in ["git@example.org:owner/repo.git", "ssh://git@example.org:2222/owner/repo"] {
            assert_eq!(
                matched(resolve(input, &known)),
                ("example.org/forgejo".to_owned(), "owner/repo".to_owned()),
                "{input}"
            );
        }
        // An owner named like the subpath is an owner, over SSH.
        assert_eq!(
            matched(resolve("git@example.org:forgejo/tea.git", &known)),
            ("example.org/forgejo".to_owned(), "forgejo/tea".to_owned())
        );
        // An HTTPS remote still has to carry the subpath.
        assert!(!matches!(
            resolve("https://example.org/owner/repo", &known),
            Resolution::Matched { .. }
        ));
    }

    /// Bug this prevents: an SSH remote on a hostname that two saved instances have, at two ports
    /// or at the root and under a prefix, taken for the first one saved: a write to the other one's
    /// repository went to it.
    #[test]
    fn two_installs_on_a_hostname_are_told_apart_or_not_at_all() {
        let ports = [key("http://h.example:3000"), key("http://h.example:4000")];
        let prefixed = [key("https://h.example"), key("https://h.example/f1")];
        let prefixes = [key("https://h.example/f1"), key("https://h.example/f2")];
        for (known, input, expected) in [
            (&ports, "git@h.example:o/r.git", None),
            (&ports, "ssh://git@h.example:2222/o/r.git", None),
            // The web server's port is not the SSH server's.
            (&ports, "ssh://git@h.example:4000/o/r.git", None),
            (&ports, "http://h.example:4000/o/r.git", Some("h.example:4000 o/r")),
            (&prefixed, "git@h.example:o/r.git", None),
            (&prefixed, "git@h.example:f1/r.git", None),
            (&prefixed, "ssh://git@h.example/f1/o/r.git", Some("h.example/f1 o/r")),
            (&prefixed, "https://h.example/o/r", Some("h.example o/r")),
            (&prefixes, "git@h.example:o/r.git", None),
            (&prefixes, "git@h.example:f2/o/r.git", Some("h.example/f2 o/r")),
            (&prefixes, "git@h.example:f1/../o/r.git", None),
        ] {
            let forwards = plain(known);
            let backwards: Vec<_> = forwards.iter().rev().copied().collect();
            for known in [&forwards, &backwards] {
                let got = match resolve(input, known) {
                    Resolution::Matched { host, slug } => Some(format!("{host} {slug}")),
                    Resolution::Ambiguous { hosts, .. } => {
                        assert_eq!(hosts.len(), 2, "{input}");
                        None
                    }
                    other => panic!("{input}: {other:?}"),
                };
                let key = |s: &str| s.replace("h.example:4000", ports[1].as_str());
                assert_eq!(got, expected.map(key), "{input}");
            }
        }
    }

    #[test]
    fn ssh_host_rewrites_the_ssh_url_authority() {
        let forge = alias("work-forge");
        let cases = [
            ("git@ssh.example:o/r.git", "git@work-forge:o/r.git"),
            ("ssh://git@ssh.example:2222/o/r.git", "ssh://git@work-forge:2222/o/r.git"),
            ("ssh://git@ssh.example/o/r.git", "ssh://git@work-forge/o/r.git"),
            ("ssh.example:o/r.git", "work-forge:o/r.git"),
        ];
        for (input, want) in cases {
            assert_eq!(with_ssh_host(input, &forge).as_deref(), Some(want), "{input}");
        }
        let ported = alias("ssh.example.org:2200");
        assert_eq!(
            with_ssh_host("git@ssh.example:o/r.git", &ported).as_deref(),
            Some("ssh://git@ssh.example.org:2200/o/r.git")
        );
        assert_eq!(with_ssh_host("https://forge/o/r.git", &forge), None);
        // An scp-like tail is a path: an owner `2024` stays an owner, never a port.
        assert_eq!(
            with_ssh_host("git@ssh.example:2024/r.git", &forge).as_deref(),
            Some("git@work-forge:2024/r.git")
        );
        // What fjo writes resolves again through the alias.
        let keys = [key("git.example.org")];
        let known = [RemoteTarget { key: &keys[0], ssh_host: Some(&forge) }];
        for (_, written) in cases {
            assert_eq!(matched(resolve(written, &known)).1, "o/r", "{written}");
        }
    }

    #[test]
    fn https_remotes_ignore_ssh_host() {
        let keys = [key("git.example.org")];
        let forge = alias("work-forge");
        let known = [RemoteTarget { key: &keys[0], ssh_host: Some(&forge) }];
        for input in ["https://work-forge/o/r.git", "http://work-forge/o/r"] {
            assert!(matches!(resolve(input, &known), Resolution::UnknownHost { .. }), "{input}");
        }
    }

    #[test]
    fn ipv6_literals() {
        let u = parse("http://[::1]:3000/o/r.git").unwrap();
        assert_eq!(u.host, "[::1]");
        assert_eq!(u.port, Some(3000));
        assert_eq!(u.authority(), "[::1]:3000");

        let u = parse("git@[::1]:o/r.git").unwrap();
        assert_eq!(u.host, "[::1]");
        assert_eq!(u.path, "o/r");
    }

    /// Bug this prevents: an scp-style remote's host compared as typed, so one spelled in Unicode
    /// or as another form of an IP address matched no saved host, which holds the standard's
    /// spelling. Both sides are read by the one reading of a host, `HostKey::same_host`.
    #[test]
    fn an_scp_remote_host_is_read_as_a_saved_host_is() {
        for (remote, saved) in [
            ("git@bücher.example:o/r.git", "xn--bcher-kva.example"),
            ("git@BÜCHER.example:o/r.git", "bücher.example"),
            ("git@0x7f.1:o/r.git", "127.0.0.1"),
            ("git@0x7f.1:o/r.git", "127.0.0.1:3000"),
            ("ssh://git@bücher.example:2222/o/r.git", "xn--bcher-kva.example"),
            ("https://0x7f.1/o/r", "127.0.0.1"),
        ] {
            let known = [key(saved)];
            assert!(
                matches!(resolve(remote, &plain(&known)), Resolution::Matched { .. }),
                "{remote} against {saved}"
            );
        }
        let known = [key("127.0.0.2")];
        assert!(matches!(
            resolve("git@0x7f.1:o/r.git", &plain(&known)),
            Resolution::UnknownHost { .. }
        ));
    }

    #[test]
    fn default_ports_do_not_change_identity() {
        let known = [key("git.example.org")];
        for input in ["https://git.example.org:443/o/r", "http://git.example.org:80/o/r"] {
            assert!(
                matches!(resolve(input, &plain(&known)), Resolution::Matched { .. }),
                "input {input:?}"
            );
        }
    }
}
