//! A web page's URL on a Forgejo instance, which cannot be used until its host is checked.
//!
//! A URL pasted on the command line, or one a server hands back (a commit status's
//! `target_url`, a comment's link), names an instance as well as a repository. Reading only the
//! `owner/name` out of it and acting on that repository of the instance the command talks to is
//! how a URL on `other.example` came to change `them/proj` on `git.example.org`. So the parser
//! here returns an [`InstanceUrl`] whose repository and page are private, and the one way to
//! reach them is [`InstanceUrl::on`], which takes the host the command talks to and refuses
//! any other.

use std::fmt;

use crate::config::{HostKey, Instance, NamedHost};
use crate::error::Result;
use crate::http::redact;
use crate::types::TypedUrl;
use crate::types::{RepoRef, RepoSlug};

/// Whether `raw` is written as a URL: it has a scheme (`https://…`) or is scheme-relative
/// (`//host/…`), whitespace around it aside. Such a value is never a branch, a name or an id
/// (git refuses `:` and `//` in a ref name), so it is read as a URL, and its credentials are
/// masked wherever it is kept or quoted.
pub fn written_as_url(raw: &str) -> bool {
    let raw = raw.trim();
    raw.contains("://") || raw.starts_with("//")
}

/// Whether `raw` is written as an SSH remote is without a scheme: `git@host:owner/name.git`. No
/// branch, name or id is (git refuses `:` in a ref name), and `fjo` reads one only where it reads
/// a git remote. A `:` before the `@` is a password's, not a remote's.
pub fn written_as_ssh_remote(raw: &str) -> bool {
    let raw = raw.trim();
    !written_as_url(raw)
        && raw.split_once('@').is_some_and(|(user, rest)| {
            !user.is_empty()
                && !user.contains([':', '/'])
                && rest.split_once(':').is_some_and(|(host, path)| {
                    !host.is_empty() && !host.contains(['/', '@']) && path.contains('/')
                })
        })
}

/// A page on some Forgejo instance: `https://host[/subpath]/owner/name/<marker>/<rest>`.
///
/// Parsed by [`InstanceUrl::parse`]. The repository and the page are reachable only through
/// [`InstanceUrl::on`], which checks that the URL's instance is the one the command talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceUrl<T> {
    /// The URL as typed, through [`redact::typed`]: the credentials never sit in the type.
    typed: String,
    repo: RepoRef,
    page: T,
}

/// An [`InstanceUrl`] whose instance has been checked: what the URL names, on `host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnInstance<T> {
    /// The instance the URL is on: the host the command talks to.
    pub host: HostKey,
    /// The repository the page belongs to.
    pub slug: RepoSlug,
    /// What the parser's reader made of the path after the marker.
    pub page: T,
}

impl<T> InstanceUrl<T> {
    /// The instance and repository a web page belongs to, and what `read` makes of the path
    /// after the page's marker segment.
    ///
    /// `url` is `https://host[/subpath]/owner/name/<marker>/<rest>` (or scheme-relative,
    /// `//host/…`), or the same path without scheme and host (`/owner/name/<marker>/<rest>`,
    /// which is what Forgejo puts in an Actions commit status's `target_url`). A `?query` and a
    /// `#fragment` are not part of the path and are dropped. Each of `markers` is one or more
    /// path segments (`"pulls"`, `"actions/runs"`), and the two segments in front of a marker
    /// are the slug. `rest`, handed to `read`, has no leading `/` and is empty when nothing
    /// follows the marker.
    ///
    /// A marker's text can also be an owner's or a repository's name (`/pull/pulls/pulls/3` is
    /// pull request 3 of `pull/pulls`), so every occurrence is tried, earliest first, and the
    /// first whose `rest` `read` accepts wins.
    ///
    /// Parsed here rather than through [`RepoRef`] because the slug sits
    /// in front of more segments, which `RepoRef` would read as the repository's name.
    pub fn parse<'a>(
        url: &'a str,
        markers: &[&str],
        mut read: impl FnMut(&'a str) -> Option<T>,
    ) -> Option<Self> {
        let url = url.trim();
        // After a scheme, or a leading `//` (a scheme-relative URL), comes an authority, read by
        // the standard; its userinfo is never kept, and a value the standard reads otherwise than
        // it was typed is not one this reads.
        let (site, path) = if written_as_url(url) {
            let parsed = TypedUrl::parse(url).ok()?;
            let site = match url.split_once("://") {
                Some((scheme, _)) => format!("{scheme}://{}", parsed.typed_authority()),
                None => parsed.typed_authority().to_owned(),
            };
            (Some(site), parsed.path().strip_prefix('/')?)
        } else {
            (None, url.strip_prefix('/')?.split(['?', '#']).next().unwrap_or_default())
        };

        // Each non-empty segment with the byte offset just past its end, so `rest` can be
        // handed back as a slice of `url` rather than rebuilt.
        let mut segments: Vec<(&str, usize)> = Vec::new();
        let mut start = 0;
        for seg in path.split('/') {
            if !seg.is_empty() {
                segments.push((seg, start + seg.len()));
            }
            start += seg.len() + 1;
        }

        let marker_len = |at: usize| {
            markers.iter().find_map(|marker| {
                let parts: Vec<&str> = marker.split('/').collect();
                let here = segments.get(at..at + parts.len())?;
                here.iter().map(|(seg, _)| *seg).eq(parts.iter().copied()).then_some(parts.len())
            })
        };
        // An owner and a name in front of the marker, so the earliest candidate is the third.
        // An `@` in front of the marker is no name's (Forgejo allows none in an owner, a repository
        // or a subpath) but a password's, written with a `/` in it: such a URL names nothing.
        (2..segments.len()).find_map(|at| {
            if segments.get(..at)?.iter().any(|(seg, _)| seg.contains('@')) {
                return None;
            }
            let len = marker_len(at)?;
            let (owner, _) = segments.get(at - 2)?;
            let (name, _) = segments.get(at - 1)?;
            let (_, end) = segments.get(at + len - 1)?;
            let rest = path.get(*end..)?.trim_start_matches('/');
            let page = read(rest)?;
            let host = match site.as_deref() {
                None => None,
                Some(site) => {
                    let prefix = segments.get(..at - 2)?.iter().map(|(seg, _)| *seg);
                    let named = std::iter::once(site).chain(prefix).collect::<Vec<_>>().join("/");
                    Some(NamedHost::parse(&named).ok()?)
                }
            };
            let repo = RepoRef { host, slug: RepoSlug::new(*owner, *name) };
            Some(Self { typed: redact::typed(url), repo, page })
        })
    }

    /// What the URL names, provided it is on `host`, the instance the command talks to.
    ///
    /// A URL on any other instance is a usage error naming both, rather than a request for the
    /// same `owner/name` on this one: one client speaks to one host ([`Instance::slug_of`]). A
    /// default port, a different letter case in the host name, and credentials in the URL do not
    /// make the same instance look like another; another scheme does. A path without
    /// scheme and host (`/owner/name/…`) is on whichever instance served it, which is `host`.
    pub fn on(self, host: &Instance) -> Result<OnInstance<T>> {
        let slug = host.slug_of(&self.typed, &self.repo)?;
        Ok(OnInstance { host: host.key().clone(), slug, page: self.page })
    }

    /// The URL as it was given, for a message, with any credentials in it masked.
    pub fn as_str(&self) -> &str {
        &self.typed
    }
}

impl<T> fmt::Display for InstanceUrl<T> {
    /// The URL as it was given, with any credentials in it masked.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(h: &str) -> Instance {
        Instance::alone(h).expect("a host")
    }

    /// Parse and check against `h`, for the tests that are about the path, not the host.
    fn on<'a, T>(
        url: &'a str,
        markers: &[&str],
        read: impl FnMut(&'a str) -> Option<T>,
    ) -> Option<(String, T)> {
        let checked = InstanceUrl::parse(url, markers, read)?.on(&host("h")).ok()?;
        Some((checked.slug.to_string(), checked.page))
    }

    #[test]
    fn web_paths_name_their_repository_and_what_follows_the_marker() {
        let pulls = &["pulls", "pull"][..];
        let runs = &["actions/runs"][..];
        let parse = |url, markers| on(url, markers, Some);
        let hit = |slug: &str, rest: &'static str| Some((slug.to_owned(), rest));
        assert_eq!(parse("https://h/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pull/42/files", pulls), hit("o/r", "42/files"));
        assert_eq!(parse("https://h/o/r/pulls/42?x=1#y", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pulls/42#issuecomment-9", pulls), hit("o/r", "42"));
        assert_eq!(parse("/o/r/actions/runs/6442/jobs/1", runs), hit("o/r", "6442/jobs/1"));
        assert_eq!(parse("https://h:443/o/r/actions/runs/7/", runs), hit("o/r", "7/"));
        assert_eq!(parse("https://h/o/r/actions/runs", runs), hit("o/r", ""));
        assert_eq!(parse("https://h/o/r/actions/runs/7", pulls), None);
        // Path-only means a leading `/`; a bare `owner/name/…` is not a URL.
        assert_eq!(parse("o/r/actions/runs/7", runs), None);
        // The userinfo ends at its last `@`. One the standard reads otherwise than it was typed
        // (a `?` in the password ends the authority, a `/` starts the path) is not a URL this
        // reads; this read `u:P@ss?x` as the userinfo once, by a reading no URL library shares.
        assert_eq!(parse("https://u:P@ss@h/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://u:P%3Fss@h/o/r/pulls/42", pulls), hit("o/r", "42"));
        for typed in [
            "https://u:P@ss?x@h/o/r/pulls/42",
            "https://u:Ab/Cd@h/o/r/pulls/42",
            "https://u:P@ss/x@h/o/r/pulls/42",
            "https://TOKEN/x@h/o/r/pulls/42",
            "https://ab/cd/ef@h/o/r/pulls/42",
            "//TOKEN/x@h/o/r/pulls/42",
            "/ab/cd@h/o/r/pulls/42",
        ] {
            assert_eq!(parse(typed, pulls), None, "{typed}");
        }
        // After the marker, an `@` is a file's or a query's.
        assert_eq!(parse("https://h/o/r/pulls/42/a@b", pulls), hit("o/r", "42/a@b"));
        assert_eq!(parse("https://h/o/r/pulls/42?next=a@b", pulls), hit("o/r", "42"));
        // The marker needs an owner and a name in front of it.
        assert_eq!(parse("https://h/r/pulls/42", pulls), None);
        assert_eq!(parse("https://h", pulls), None);
    }

    /// Bug this prevents: a marker word that is also an owner's or a repository's name read as
    /// the marker. `/pull/pulls/pulls/3` is pull request 3 of `pull/pulls`, and was no pull
    /// request at all; under a subpath, the first `pulls` after `/forgejo/o` is the repository.
    #[test]
    fn a_marker_that_is_also_a_name_is_passed_over_for_a_later_one() {
        let pulls = &["pulls", "pull"][..];
        let number = |rest: &str| rest.split('/').next()?.parse::<u32>().ok();
        let parse = |url, h: &str| {
            let checked = InstanceUrl::parse(url, pulls, number)?.on(&host(h)).ok()?;
            Some((checked.slug.to_string(), checked.page))
        };
        let hit = |slug: &str, n| Some((slug.to_owned(), n));
        assert_eq!(parse("https://h/pull/pulls/pulls/3", "h"), hit("pull/pulls", 3));
        assert_eq!(parse("/pull/pulls/pulls/3", "h"), hit("pull/pulls", 3));
        assert_eq!(parse("https://h/o/pulls/pulls/3/files", "h"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/forgejo/o/pulls/pulls/3", "h/forgejo"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/pulls/pull/pull/3", "h"), hit("pulls/pull", 3));
        assert_eq!(parse("https://h/o/pulls/pulls", "h"), None);
    }

    /// Bug this prevents: a URL on another instance read as the same `owner/name` on this one.
    /// The instance is compared as a host key, subpath and port included.
    #[test]
    fn a_url_is_usable_only_on_the_instance_it_names() {
        let url = |u| InstanceUrl::parse(u, &["pulls"], Some).expect("a web path");
        for (u, h) in [
            ("https://h/o/r/pulls/1", "h"),
            ("https://H:443/o/r/pulls/1", "h"),
            ("https://u:p@w@h:3000/sub/o/r/pulls/1", "h:3000/sub"),
            ("//h:3000/o/r/pulls/1", "h:3000"),
            ("/o/r/pulls/1", "anything.example"),
        ] {
            let checked = url(u).on(&host(h)).unwrap_or_else(|e| panic!("{u} on {h}: {e}"));
            assert_eq!(
                (checked.host, checked.slug.to_string()),
                (host(h).key().clone(), "o/r".to_owned())
            );
        }
        for (u, h, named) in [
            ("https://other/o/r/pulls/1", "h", "other"),
            ("https://h/sub/o/r/pulls/1", "h", "h/sub"),
            ("https://h:3000/o/r/pulls/1", "h", "h:3000"),
            ("https://h/o/r/pulls/1", "h/sub", "h"),
            ("http://h/o/r/pulls/1", "h", "http://h"),
            // A scheme-relative URL names its instance as a full one does.
            ("//other:3000/o/r/pulls/1", "h", "other:3000"),
            ("//u@other/o/r/pulls/1", "h", "other"),
        ] {
            let e = url(u).on(&host(h)).expect_err(u);
            assert_eq!(e.exit_code(), 2, "{u}");
            assert!(e.to_string().contains(&format!("add --host {named}")), "{u}: {e}");
            // Quoted as typed, less any credentials.
            assert!(e.to_string().starts_with(&redact::typed(u)), "{u}: {e}");
            assert!(!e.to_string().contains("u@"), "{u}: {e}");
        }
    }
}
