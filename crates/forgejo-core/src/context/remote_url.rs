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
//! ## Known limitation, deferred on purpose
//!
//! `~/.ssh/config` `Host` aliases are **not** resolved. `git@work-forge:o/r` yields the host
//! `work-forge`, which matches no configured host, and the resulting
//! [`crate::ErrorKind::RemoteHostUnknown`] says so and points at `fjo repo set-default`,
//! which bypasses URL parsing entirely. Reading `ssh_config` properly means implementing
//! `Match`, `Include`, and token expansion; shelling out to `ssh -G` costs a process spawn on
//! every invocation. Neither is worth it before someone asks.

use crate::config::{HostKey, HostPart, hosts};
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
}

/// The outcome of matching a remote URL against the configured hosts.
///
/// Four cases rather than an `Option`, because the caller needs to tell them apart: a URL we
/// could not parse is skipped silently, an unconfigured host becomes
/// [`crate::ErrorKind::RemoteHostUnknown`] naming that host, and a matched host with a
/// non-repository path is a different message again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution<'a> {
    Matched {
        host: &'a HostKey,
        slug: RepoSlug,
    },
    /// Parsed, but no configured host matches. `host` is what we saw, ready for an error.
    UnknownHost {
        host: String,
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

/// Matches a remote URL against the configured hosts, longest subpath prefix first, and only
/// then splits the remainder into exactly `owner/name`.
pub fn resolve<'a>(input: &str, known: &'a [HostKey]) -> Resolution<'a> {
    let Some(url) = parse(input) else {
        return Resolution::Unparseable;
    };

    let segments = hosts::split_segments(&url.path);
    // Authority filtering is the only thing this does differently from `Hosts::match_prefix`:
    // an SSH remote's port is not the API port, so `RemoteUrl::matches` compares hostnames
    // for SSH and `host:port` for HTTP(S). The prefix walk itself is shared, so the two
    // callers cannot drift apart.
    let candidates = known.iter().filter(|k| url.matches(k)).map(|k| (k, k.read_subpath()));

    let Some((host, skip)) = hosts::longest_subpath_prefix(candidates, &segments) else {
        return Resolution::UnknownHost { host: url.authority() };
    };

    match &segments[skip..] {
        [owner, name] => Resolution::Matched { host, slug: RepoSlug::new(*owner, *name) },
        rest => Resolution::NotARepoPath { host, path: rest.join("/") },
    }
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
            match resolve(r.input, &known) {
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
            resolve("ssh://git@git.example.org:2222/o/r", &known),
            Resolution::Matched { .. }
        ));
        // An HTTP remote on a nonstandard port is a *different* instance and must not.
        assert!(matches!(
            resolve("http://git.example.org:3000/o/r", &known),
            Resolution::UnknownHost { .. }
        ));
    }

    #[test]
    fn longest_prefix_before_owner_name_split() {
        // With both hosts configured, `forgejo` must be read as the subpath and not as the
        // owner — the "last two segments" rule gets this right by accident and then gets
        // `https://example.org/forgejo/owner` wrong.
        let known = [key("https://example.org"), key("https://example.org/forgejo")];
        match resolve("https://example.org/forgejo/owner/repo.git", &known) {
            Resolution::Matched { host, slug } => {
                assert_eq!(host.as_str(), "example.org/forgejo");
                assert_eq!(slug.to_string(), "owner/repo");
            }
            other => panic!("{other:?}"),
        }
        // And a root-install repo on the same authority still resolves to the root host.
        match resolve("https://example.org/owner/repo", &known) {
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
            resolve("https://git.example.org/owner", &known),
            Resolution::NotARepoPath { .. }
        ));
        assert!(matches!(
            resolve("https://git.example.org/a/b/c", &known),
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
    fn ssh_alias_is_a_known_limitation() {
        // Documented and deferred: ~/.ssh/config Host aliases are not resolved. The value of
        // this test is that the failure is the *specific* one whose message mentions SSH
        // aliases, not a silent misparse.
        let known = [key("git.example.org")];
        match resolve("git@work-forge:o/r.git", &known) {
            Resolution::UnknownHost { host } => assert_eq!(host, "work-forge"),
            other => panic!("{other:?}"),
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
                matches!(resolve(remote, &known), Resolution::Matched { .. }),
                "{remote} against {saved}"
            );
        }
        let known = [key("127.0.0.2")];
        assert!(matches!(resolve("git@0x7f.1:o/r.git", &known), Resolution::UnknownHost { .. }));
    }

    #[test]
    fn default_ports_do_not_change_identity() {
        let known = [key("git.example.org")];
        for input in ["https://git.example.org:443/o/r", "http://git.example.org:80/o/r"] {
            assert!(
                matches!(resolve(input, &known), Resolution::Matched { .. }),
                "input {input:?}"
            );
        }
    }
}
