//! Which URLs belong to an instance, and so may be sent its credentials.
//!
//! One answer for every request: a URL the server handed out (a release asset, an OAuth
//! endpoint, a `Link` header), a path a user typed, and every hop of a redirect. An instance is
//! an origin *and* a path prefix, because one host can serve several at different prefixes, and
//! `https://host/f1` has no more business seeing the token of `https://host/f2` than another
//! host has.
//!
//! The URL is parsed first and compared afterwards. The other way round, a string that starts
//! with the instance's address and then climbs out of it (`https://host/f1/../f2/x`) passes, and
//! the HTTP client resolves the `..` on its way out.
//!
//! An instance at the root of a host owns every path on it, except those of the other instances
//! it was told of ([`InstanceRoot::with_neighbours`]). With only the root configured it owns the
//! whole address: nothing says that `https://host/f1` is somebody else's.

use reqwest::Url;

use super::redact;
use crate::config::hosts::{longest_subpath_prefix, split_segments};
use crate::error::{Error, ErrorKind, Result};

/// The root of one instance: `https://host[:port][/prefix]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRoot {
    url: Url,
    /// The instances below this one on the same host.
    neighbours: Vec<Url>,
}

impl InstanceRoot {
    pub fn parse(base: &str) -> Result<Self> {
        let url = Url::parse(base).ok().filter(Url::has_host).ok_or_else(|| {
            Error::new(ErrorKind::Usage(format!(
                "{:?} is not the address of an instance",
                redact::url(base)
            )))
        })?;
        Ok(Self { url, neighbours: Vec::new() })
    }

    /// Told of the other instances fjo knows, by their addresses: what is on one of those is not
    /// on this one, although its path is below this one's.
    #[must_use]
    pub fn with_neighbours<'a>(mut self, urls: impl IntoIterator<Item = &'a str>) -> Self {
        let own = split_segments(self.url.path()).len();
        self.neighbours = urls
            .into_iter()
            .filter_map(|url| Url::parse(url).ok())
            .filter(|url| url.host_str() == self.url.host_str())
            .filter(|url| split_segments(url.path()).len() > own)
            .collect();
        self
    }

    /// Everything on the origin of `url`: the root of a request that names no instance.
    pub(crate) fn of_origin(url: &Url) -> Self {
        let mut url = url.clone();
        url.set_path("/");
        url.set_query(None);
        url.set_fragment(None);
        Self { url, neighbours: Vec::new() }
    }

    /// Whether `url`, as the HTTP client will send it, is on this instance.
    pub fn contains(&self, url: &Url) -> bool {
        origin_of(url) == origin_of(&self.url) && self.has_path(url) && !self.is_a_neighbours(url)
    }

    /// `text` parsed, if it is a URL on this instance.
    pub fn admit(&self, text: &str) -> Option<Url> {
        Url::parse(text).ok().filter(|url| self.contains(url))
    }

    /// The instance a redirect to `next` stays on: this one, or this one over `https` when it was
    /// asked over `http`. `None` when it leaves.
    pub(crate) fn follow(&self, next: &Url) -> Option<Self> {
        if self.contains(next) {
            return Some(self.clone());
        }
        if !is_upgrade(&self.url, next) || !self.has_path(next) || self.is_a_neighbours(next) {
            return None;
        }
        let mut upgraded = next.clone();
        upgraded.set_path(self.url.path());
        upgraded.set_query(None);
        upgraded.set_fragment(None);
        Some(Self { url: upgraded, neighbours: self.neighbours.clone() })
    }

    /// Whether `url` is on an instance below this one, by the longest prefix as everywhere. The
    /// path is read the way whatever routes it may: decoded, and over `http` and `https` alike,
    /// since one usually redirects to the other.
    fn is_a_neighbours(&self, url: &Url) -> bool {
        let same_place =
            |n: &&Url| origin_of(n) == origin_of(url) || is_upgrade(n, url) || is_upgrade(url, n);
        let neighbours = self.neighbours.iter().filter(same_place).map(|n| (false, n.path()));
        let path = decoded(url.path());
        let segments: Vec<&str> = split_segments(&path).into_iter().filter(|s| *s != ".").collect();
        longest_subpath_prefix([(true, self.url.path())].into_iter().chain(neighbours), &segments)
            .is_some_and(|(own, _)| !own)
    }

    /// Whether `url`'s path is this root or below it. The parser has resolved every `.` and `..`
    /// it can see; one spelled with an encoded slash (`..%2ff2`) it leaves for a proxy to resolve,
    /// so that is on no instance.
    fn has_path(&self, url: &Url) -> bool {
        let root = self.url.path().trim_end_matches('/');
        let below = url
            .path()
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        // Userinfo becomes an `Authorization` header of its own.
        below
            && url.username().is_empty()
            && url.password().is_none()
            && !url.path().split('/').any(hides_a_climb)
    }
}

/// `path` with its percent-encoding undone, and `\\` read as `/`.
fn decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let hex = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escaped = (byte == b'%').then(|| Some(hex(at + 1)? * 16 + hex(at + 2)?)).flatten();
        match escaped.and_then(|b| u8::try_from(b).ok()) {
            Some(b) => {
                out.push(b);
                at += 3;
            }
            None => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).replace('\\', "/")
}

/// Whether one path segment holds a `..` behind an encoded separator.
fn hides_a_climb(segment: &str) -> bool {
    let decoded = segment.to_ascii_lowercase().replace("%2e", ".");
    decoded.replace("%2f", "/").replace("%5c", "/").split('/').any(|s| s == "..")
}

/// The same host moving from `http` to `https`: on the default https port, or on the port it was
/// already on. Any other port on that host is another service.
pub(crate) fn is_upgrade(from: &Url, to: &Url) -> bool {
    from.scheme() == "http"
        && to.scheme() == "https"
        && from.host_str() == to.host_str()
        && (to.port_or_known_default() == Some(443) || to.port() == from.port())
}

/// `scheme://host:port`, with the port made explicit so `https://h` and `https://h:443` agree.
pub(crate) fn origin_of(url: &Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: another instance under the same host collecting this one's token,
    /// through a URL that starts with this one's address and climbs out of it.
    #[test]
    fn an_instance_is_an_origin_and_a_prefix_after_normalisation() {
        let root = InstanceRoot::parse("https://h.example/f1").unwrap();
        for on in [
            "https://h.example/f1",
            "https://H.example:443/f1/",
            "https://h.example/f1/attachments/x?y=../../f2",
            "https://h.example/f1/a/../b",
            "https://h.example/f1/raw/feature%2Fx/%2E%2Fnotes",
        ] {
            assert!(root.admit(on).is_some(), "{on}");
        }
        for off in [
            "https://h.example/",
            "https://h.example/f2/steal",
            "https://h.example/f10/steal",
            "https://h.example/F1/steal",
            "https://h.example/f1/../f2/steal",
            "https://h.example/f1/%2e%2e/f2/steal",
            "https://h.example/f1/.%2E/f2/steal",
            r"https://h.example/f1/..\f2/steal",
            "https://h.example/f1/..%2ff2/steal",
            "https://h.example/f1/..%5Cf2/steal",
            "https://h.example/f1/x%2f..%2f..%2ff2/steal",
            "https://h.example/f1/.\t./f2/steal",
            "http://h.example/f1/x",
            "https://h.example:8443/f1/x",
            "https://h.example.evil.example/f1/x",
            "https://h.example@evil.example/f1/x",
            "https://me:pw@h.example/f1/x",
            "/f1/x",
            "",
        ] {
            assert!(root.admit(off).is_none(), "{off}");
        }
    }

    /// Bug this prevents: the token of the instance at the root of a host sent to the one beside
    /// it at `/f1`, whose paths all look like the root's own.
    #[test]
    fn what_is_on_an_instance_below_is_not_on_this_one() {
        let known = ["http://h", "http://h/f1", "http://h/a/b", "http://h:81/f9", "http://i/f8"];
        let root = InstanceRoot::parse("http://h").unwrap().with_neighbours(known);
        for on in [
            "http://h/",
            "http://h/f10/x",
            "http://h/a/x",
            "http://h/x/f1/y",
            "http://h/f8/x",
            "http://h/f9/x",
            "http://h/o/r/raw/a%2Fb",
        ] {
            assert!(root.admit(on).is_some(), "{on}");
        }
        for off in [
            "http://h/f1",
            "http://h/f1/x",
            "http://h/x/../f1/y",
            "http://h/%661/x",
            "http://h//f1/x",
            "http://h/%2E%2Ff1/x",
            "http://h/f1%2Fx",
            "http://h/f1%5Cx",
            "http://h/a/b/x",
        ] {
            assert!(root.admit(off).is_none(), "{off}");
            let next = Url::parse(off).unwrap();
            assert!(root.follow(&next).is_none(), "{off}");
            let next = Url::parse(&off.replace("http:", "https:")).unwrap();
            assert!(root.follow(&next).is_none(), "{next}");
        }
        let upgraded = root.follow(&Url::parse("https://h/x").unwrap()).expect("the same one");
        assert!(upgraded.admit("https://h/f1/x").is_none(), "still known after the upgrade");
        let below = InstanceRoot::parse("http://h/f1").unwrap().with_neighbours(known);
        assert!(below.admit("http://h/f1/x").is_some());
        // Nothing says that this is another instance's.
        assert!(InstanceRoot::parse("http://h").unwrap().admit("http://h/f1/x").is_some());
    }

    #[test]
    fn an_upgrade_to_https_keeps_the_instance_and_its_prefix() {
        let root = InstanceRoot::parse("http://h.example/f1").unwrap();
        let to = |s: &str| root.follow(&Url::parse(s).unwrap());
        let upgraded = to("https://h.example/f1/x?q=1").expect("the same instance");
        assert_eq!(upgraded, InstanceRoot::parse("https://h.example/f1").unwrap());
        assert!(upgraded.follow(&Url::parse("http://h.example/f1/x").unwrap()).is_none());
        assert_eq!(to("http://h.example/f1/y"), Some(root.clone()));
        for off in [
            "https://h.example/f2/x",
            "https://h.example:8443/f1/x",
            "https://other.example/f1/x",
            "http://h.example/f2",
        ] {
            assert!(to(off).is_none(), "{off}");
        }
    }
}
