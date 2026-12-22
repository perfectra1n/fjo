//! `owner/name` repository slugs, and the optional `host/` prefix accepted by `-R`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::config::NamedHost;
use crate::types::{TypedUrl, written_as_ssh_remote, written_as_url};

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

    /// Whether `other` names the same repository: Forgejo compares owner and repository names
    /// ignoring case, so `Them/Proj` is `them/proj`.
    ///
    /// The derived `==` stays exact on purpose, since it is what map keys use; comparing two
    /// repositories as Forgejo does is always this method.
    pub fn same_repo(&self, other: &RepoSlug) -> bool {
        same_name_ci(&self.owner, &other.owner) && same_name_ci(&self.name, &other.name)
    }

    /// Whether a server's `owner/name` `full_name` names this repository, compared as
    /// [`same_repo`](Self::same_repo) compares.
    pub fn is_full_name(&self, full_name: &str) -> bool {
        full_name.split_once('/').is_some_and(|(owner, name)| {
            same_name_ci(&self.owner, owner) && same_name_ci(&self.name, name)
        })
    }
}

/// Whether two names are one name, ignoring case: the one case rule `fjo` compares every name
/// by (owners, repositories, logins, labels, milestones, teams, boards, jobs), as Forgejo ignores
/// case in them.
///
/// Unicode-aware: both sides are lowercased with [`str::to_lowercase`], so `Ärger` is `ärger`.
/// Owner, repository and login names are ASCII on Forgejo (letters, digits, `-`, `_`, `.`), where
/// this is plain ASCII case folding; a label or a board can be called anything, and a rule that
/// folded only ASCII would call `Ärger` and `ärger` two labels in one place and one in another.
/// `fjo`'s name lookups (`support::resolve::pick`) apply exactly this rule.
pub fn same_name_ci(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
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
        let err = |reason| ParseSlugError { input: crate::http::redact::typed(s), reason };
        let (owner, name) = t.split_once('/').ok_or_else(|| err("expected owner/name"))?;
        if name.contains('/') {
            return Err(err("expected exactly one '/'"));
        }
        Self::from_parts(owner, name).map_err(err)
    }
}

impl RepoSlug {
    /// `owner/name` from its two parts as written, a `.git` suffix dropped from the name. Both
    /// must be there once it is: `o/.git` and `/r` name no repository. Neither may be `.` or
    /// `..`, which a URL drops or climbs out of: `repos/o/..` is `repos`, another route.
    fn from_parts(owner: &str, name: &str) -> Result<Self, &'static str> {
        let name = name.trim_end_matches(".git");
        if owner.is_empty() || name.is_empty() {
            return Err("owner and name must both be present");
        }
        if [owner, name].iter().any(|p| matches!(*p, "." | "..")) {
            return Err("`.` and `..` are no owner or repository name");
        }
        Ok(Self::new(owner, name))
    }
}

/// Why a repository written without a scheme with an `@` in it is refused.
pub const CREDENTIALS_NEED_A_URL: &str = "an `@` is in no owner, name or host; only a URL \
     with a scheme carries credentials, with a `/`, `?`, `#` or `@` in a password written as \
     %2F, %3F, %23 or %40";

/// Why an SSH remote is refused as a repository.
const SSH_REMOTE: &str = "it is an SSH remote; write owner/name, or host/owner/name to name the \
     instance";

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

impl From<RepoSlug> for RepoRef {
    /// `owner/name`, on whatever host the context supplies.
    fn from(slug: RepoSlug) -> Self {
        Self { host: None, slug }
    }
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
        let t = s.trim();
        let err = |reason| ParseSlugError { input: crate::http::redact::typed(s), reason };

        if written_as_ssh_remote(t) {
            return Err(err(SSH_REMOTE));
        }
        if !written_as_url(t) {
            // No name, owner or host has an `@` in it; a value written without a scheme that does
            // is credentials in front of `owner/name` or `host/…`, which only a URL can carry. Refused
            // before anything is read, so no part of them can become an owner or a host.
            if t.contains('@') {
                return Err(err(CREDENTIALS_NEED_A_URL));
            }
            let parts: Vec<&str> = t.trim_end_matches('/').split('/').collect();
            if let [owner, name] = parts.as_slice() {
                // No owner has a `:` in it: this is `host:owner/name`.
                if owner.contains(':') {
                    return Err(err(SSH_REMOTE));
                }
                return Ok(Self {
                    host: None,
                    slug: RepoSlug::from_parts(owner, name).map_err(err)?,
                });
            }
        }
        // A full URL, or `host/owner/name`: read by the standard, past any credentials, which are
        // dropped and never retained, so they cannot leak into a log line or an error message.
        let site = TypedUrl::parse_site(t).map_err(err)?;
        let path: Vec<&str> = site.path().trim_end_matches('/').split('/').skip(1).collect();
        // The last two segments are owner/name. Anything between the host and them is a subpath
        // install (Forgejo's ROOT_URL may carry a path prefix): part of the host, not of the slug.
        let [prefix @ .., owner, name] = path.as_slice() else {
            return Err(err("expected owner/name or host/owner/name"));
        };
        let slug = RepoSlug::from_parts(owner, name).map_err(err)?;
        let mut host = match t.split_once("://") {
            Some((scheme, _)) => format!("{scheme}://{}", site.typed_authority()),
            None => site.typed_authority().to_owned(),
        };
        for segment in prefix.iter().filter(|s| !s.is_empty()) {
            host.push('/');
            host.push_str(segment);
        }
        let host = NamedHost::parse(&host).map_err(|_| err("its host is not usable"))?;
        Ok(Self { host: Some(host), slug })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_of(r: &RepoRef) -> Option<String> {
        r.host.as_ref().map(ToString::to_string)
    }

    /// The host as it was written, which is how a saved name is matched exactly.
    fn typed(r: &RepoRef) -> Option<&str> {
        r.host.as_ref().map(NamedHost::typed)
    }

    /// Bug this prevents: `-R ../r` or `-R o/..` accepted as a repository. A URL drops a `.` or
    /// `..` segment, so `repos/o/..` reaches `repos`, another route, with the user's write.
    #[test]
    fn a_dot_segment_is_no_owner_or_name() {
        for s in ["./r", "../r", "o/.", "o/..", "o/..git", "o/...git", "./.."] {
            let err = s.parse::<RepoSlug>().unwrap_err();
            assert!(err.reason.contains("`.` and `..`"), "{s}: {err}");
            let err = s.parse::<RepoRef>().unwrap_err();
            assert!(err.reason.contains("`.` and `..`"), "{s}: {err}");
        }
        for s in ["git.example.org/o/..", "https://git.example.org/sub/./.git"] {
            assert!(s.parse::<RepoRef>().is_err(), "{s}");
        }
        // A dot inside a name is a name.
        for s in ["o/.r", "o/r.", ".o/..r", "o/.github"] {
            assert!(s.parse::<RepoSlug>().is_ok(), "{s}");
            assert!(s.parse::<RepoRef>().is_ok(), "{s}");
        }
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

        // Forgejo may be mounted under a path prefix; the prefix is part of the host, which names
        // the instance, and not of the slug.
        let r: RepoRef = "https://Example.org:3000/Forgejo/perf3ct/fjo".parse().unwrap();
        assert_eq!(typed(&r), Some("Example.org:3000/Forgejo"));
        assert_eq!(r.slug.to_string(), "perf3ct/fjo");
        let r: RepoRef = "example.org/a/b/perf3ct/fjo.git/".parse().unwrap();
        assert_eq!(typed(&r), Some("example.org/a/b"));
        assert_eq!(r.slug.to_string(), "perf3ct/fjo");
    }

    /// Bug this prevents: `-R me/.git`, `-R /fjo` or `-R host//name` read as a repository with
    /// an empty owner or name, which every request then addressed as `repos//fjo`.
    #[test]
    fn an_empty_owner_or_name_is_refused() {
        for typed in [
            "me/.git",
            "/fjo",
            "host//name",
            "host/o/.git",
            "https://h.example//name",
            "https://h.example/o/.git",
            "https://h.example/sub//r",
        ] {
            let e = typed.parse::<RepoRef>().expect_err(typed).to_string();
            assert!(e.contains("must both be present") || e.contains("expected"), "{typed}: {e}");
        }
        for typed in ["me/.git", "/fjo"] {
            assert!(typed.parse::<RepoSlug>().is_err(), "{typed}");
        }
        // `.git` alone as an owner is a name like any other.
        assert_eq!(".git/r".parse::<RepoRef>().map(|r| r.slug.owner).ok().as_deref(), Some(".git"));
    }

    /// Bug this prevents: `-R git@host:o/r.git`, which `git clone` takes, read as the repository
    /// `r` of an owner `host:o`, or refused as if it carried a password.
    #[test]
    fn an_ssh_remote_is_refused_as_one() {
        for typed in ["git@git.example.org:o/r.git", "git.example.org:o/r", "me@h:sub/o/r"] {
            let e = typed.parse::<RepoRef>().expect_err(typed).to_string();
            assert!(e.contains("SSH remote") && e.contains("owner/name"), "{typed}: {e}");
        }
        assert!("git.example.org:3000/o/r".parse::<RepoRef>().is_ok());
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

    /// Bug this prevents: the userinfo of a URL read as ending at its first `@`, and that of a
    /// value written without a scheme not read at all, so `u:pass@h/o/r` kept `u:pass@h` for its
    /// host and printed it, and `u:pass@o/r` kept `u:pass@o` for its owner. A URL drops the
    /// whole userinfo. A URL the standard reads otherwise than it was typed is refused, and so is
    /// any value written without a scheme with an `@` in it — the schemeless `user:pass@host/o/r`
    /// and `TOKEN@host/o/r` this once read past, by a reading of its own no URL library shares,
    /// included — masked, asking for percent-encoding.
    #[test]
    fn a_password_with_any_special_character_is_never_kept() {
        for (typed, host) in [
            ("https://u:P@ssW0rdQ@git.example.org/o/r", "git.example.org"),
            ("//u:Kx3v:Lm8Ty@git.example.org/o/r", "git.example.org"),
            ("https://TOKEN@git.example.org/sub/o/r.git", "git.example.org/sub"),
        ] {
            let r: RepoRef = typed.parse().unwrap_or_else(|e| panic!("{typed}: {e}"));
            assert_eq!(host_of(&r).as_deref(), Some(host), "{typed}");
            assert_eq!(r.slug.to_string(), "o/r", "{typed}");
        }
        for (typed, fragments) in [
            ("https://u:Ab7k/Cd9Xy@git.example.org/o/r", &["Ab7k", "Cd9Xy"][..]),
            ("https://u:S3cr?tZq9@git.example.org/o/r", &["S3cr", "tZq9"]),
            ("https://u:Pw3d@Qs5x/Ry7z@h/o/r", &["Pw3d", "Qs5x", "Ry7z"]),
            ("https://Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
            ("https://Ab3q/Cd4w/Ef5z@h/o/r", &["Ab3q", "Cd4w", "Ef5z"]),
            ("u:Ab7k/Cd9Xy@h/o/r", &["Ab7k", "Cd9Xy"]),
            ("u:P@ssW0rdQ@git.example.org/o/r", &["ssW0rdQ"]),
            ("TOKEN@git.example.org/sub/o/r.git", &["TOKEN"]),
            ("u:Pw7Rk3@o/r", &["Pw7Rk3"]),
            ("Tk9Qm2/Xv7Lp@h", &["Tk9Qm2", "Xv7Lp"]),
            ("Ab3q/Cd4w/Ef5z@h/o/r", &["Ab3q", "Cd4w", "Ef5z"]),
        ] {
            let e = typed.parse::<RepoRef>().expect_err(typed).to_string();
            assert!(!fragments.iter().any(|f| e.contains(f)), "{e}");
            assert!(e.contains("%2F"), "{e}");
        }
    }

    #[test]
    fn same_repo_ignores_case_and_equality_does_not() {
        let a = RepoSlug::new("Them", "Proj");
        let b = RepoSlug::new("them", "proj");
        assert!(a.same_repo(&b));
        assert_ne!(a, b, "map keys stay exact");
        assert!(!b.same_repo(&RepoSlug::new("them", "proj2")));
        assert!(!b.same_repo(&RepoSlug::new("alice", "proj")));
    }

    /// Bug this prevents: two rules for "ignoring case", one ASCII-only, so a name with a
    /// non-ASCII capital matched in one command and not in another.
    #[test]
    fn names_compare_ignoring_case_beyond_ascii() {
        assert!(same_name_ci("Ärger", "ärger"));
        assert!(same_name_ci("ÄRGER", "ärger"));
        assert!(same_name_ci("Bug", "bug"));
        assert!(!same_name_ci("Ärger", "arger"));
        assert!(!same_name_ci("bug", "bugs"));
        assert!(RepoSlug::new("Them", "Proj").same_repo(&RepoSlug::new("them", "proj")));
    }

    #[test]
    fn full_names_compare_ignoring_case() {
        let slug = RepoSlug::new("them", "proj");
        assert!(slug.is_full_name("Them/Proj"));
        assert!(!slug.is_full_name("them/proj2"));
        assert!(!slug.is_full_name("them"));
        assert!(!slug.is_full_name(""));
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
