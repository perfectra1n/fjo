//! `owner/name` repository slugs, and the optional `host/` prefix accepted by `-R`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::config::NamedHost;
use crate::config::hosts::is_dot_segment;

/// A repository reference: `owner/name`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl RepoSlug {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self { owner: owner.into(), name: name.into() }
    }
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSlugError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for ParseSlugError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a repository: {}", self.input, self.reason)
    }
}

impl std::error::Error for ParseSlugError {}

impl FromStr for RepoSlug {
    type Err = ParseSlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim().trim_end_matches('/');
        let err = |reason| ParseSlugError { input: s.to_owned(), reason };
        let (owner, name) = t.split_once('/').ok_or_else(|| err("expected owner/name"))?;
        if owner.is_empty() || name.is_empty() {
            return Err(err("owner and name must both be present"));
        }
        if name.contains('/') {
            return Err(err("expected exactly one '/'"));
        }
        Ok(Self::new(owner, name.trim_end_matches(".git")))
    }
}

/// What `-R/--repo` accepts: `owner/name`, `host/owner/name`, or a full URL.
///
/// Keeping the host optional here — rather than demanding it — is what lets `-R` work both
/// inside a clone (host comes from context) and outside one (host comes from config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    /// Everything in front of `owner/name`, path prefix included: `example.org/forgejo`. Which
    /// known host that is, [`crate::config::Hosts::resolve_repo`] says.
    pub host: Option<NamedHost>,
    pub slug: RepoSlug,
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Some(h) => write!(f, "{h}/{}", self.slug),
            None => fmt::Display::fmt(&self.slug, f),
        }
    }
}

impl FromStr for RepoRef {
    type Err = ParseSlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Credentials are dropped, from the error as well: it is printed.
        let input = without_userinfo(s.trim());
        let err = |reason| ParseSlugError { input: input.clone(), reason };
        let expected = "expected owner/name or host/owner/name";

        let at = input.find("://").map_or(0, |i| i + 3);
        let trimmed = input.trim_end_matches('/');
        let rest = trimmed.get(at..).ok_or_else(|| err(expected))?;
        let mut parts = rest.rsplitn(3, '/');
        let (Some(name), Some(owner)) = (parts.next(), parts.next()) else {
            return Err(err(expected));
        };
        let host = match parts.next() {
            Some(host) => {
                let named = trimmed.get(..at + host.len()).unwrap_or_default();
                Some(NamedHost::parse(named).map_err(|_| err(expected))?)
            }
            None if at > 0 => return Err(err(expected)),
            None => None,
        };
        let name = name.trim_end_matches(".git");
        if [owner, name].iter().any(|s| s.is_empty() || is_dot_segment(s)) {
            return Err(err(expected));
        }
        Ok(Self { host, slug: RepoSlug::new(owner, name) })
    }
}

/// `input` less any `user:password@` in front of its host.
fn without_userinfo(input: &str) -> String {
    let at = input.find("://").map_or(0, |i| i + 3);
    let (scheme, rest) = input.split_at(at);
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once('@') {
        Some((userinfo, _)) if at > 0 => {
            format!("{scheme}{}", rest.get(userinfo.len() + 1..).unwrap_or_default())
        }
        _ => input.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_of(r: &RepoRef) -> Option<String> {
        r.host.as_ref().map(ToString::to_string)
    }

    #[test]
    fn plain_slug() {
        let r: RepoRef = "perf3ct/fjo".parse().unwrap();
        assert_eq!(r.host, None);
        assert_eq!(r.slug.to_string(), "perf3ct/fjo");
    }

    #[test]
    fn host_prefixed() {
        let r: RepoRef = "git.example.org/perf3ct/fjo".parse().unwrap();
        assert_eq!(host_of(&r).as_deref(), Some("git.example.org"));
        assert_eq!(r.slug.to_string(), "perf3ct/fjo");
    }

    #[test]
    fn full_url_with_git_suffix() {
        let r: RepoRef = "https://git.example.org/perf3ct/fjo.git".parse().unwrap();
        assert_eq!(host_of(&r).as_deref(), Some("git.example.org"));
        assert_eq!(r.slug.name, "fjo");
    }

    #[test]
    fn subpath_install() {
        // Forgejo may be mounted under a path prefix; it is part of the host, not of the slug.
        let r: RepoRef = "https://example.org/forgejo/perf3ct/fjo".parse().unwrap();
        assert_eq!(host_of(&r).as_deref(), Some("example.org/forgejo"));
        assert_eq!(r.slug.to_string(), "perf3ct/fjo");
    }

    #[test]
    fn a_urls_default_port_is_dropped() {
        for (url, host) in [
            ("http://git.example.org:80/o/r", "http://git.example.org"),
            ("https://git.example.org:443/o/r", "git.example.org"),
            ("https://git.example.org:80/o/r", "https://git.example.org:80"),
        ] {
            let r: RepoRef = url.parse().unwrap();
            assert_eq!(host_of(&r).as_deref(), Some(host), "{url}");
        }
    }

    #[test]
    fn credentials_are_dropped() {
        let r: RepoRef = "https://user:secret@git.example.org/o/r".parse().unwrap();
        assert_eq!(host_of(&r).as_deref(), Some("git.example.org"));
        assert!(!r.to_string().contains("secret"));
    }

    #[test]
    fn rejects_bare_name() {
        for bad in ["fjo", "https://h/o", "https://h/o/..", "h/../o/r", "h//r", "/o/r", ""] {
            assert!(bad.parse::<RepoRef>().is_err(), "{bad}");
        }
        let e = "https://me:secret@h/o".parse::<RepoRef>().unwrap_err().to_string();
        assert!(!e.contains("secret"), "{e}");
        assert!("perf3ct/".parse::<RepoSlug>().is_err());
    }
}
