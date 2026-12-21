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

use reqwest::Url;

use crate::error::{Error, ErrorKind, Result};

/// The root of one instance: `https://host[:port][/prefix]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRoot {
    url: Url,
}

impl InstanceRoot {
    pub fn parse(base: &str) -> Result<Self> {
        let url = Url::parse(base).ok().filter(Url::has_host).ok_or_else(|| {
            Error::new(ErrorKind::Usage(format!("{base:?} is not the address of an instance")))
        })?;
        Ok(Self { url })
    }

    /// Everything on the origin of `url`: the root of a request that names no instance.
    pub(crate) fn of_origin(url: &Url) -> Self {
        let mut url = url.clone();
        url.set_path("/");
        url.set_query(None);
        url.set_fragment(None);
        Self { url }
    }

    /// Whether `url`, as the HTTP client will send it, is on this instance.
    pub fn contains(&self, url: &Url) -> bool {
        origin_of(url) == origin_of(&self.url) && self.has_path(url)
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
        if !is_upgrade(&self.url, next) || !self.has_path(next) {
            return None;
        }
        let mut upgraded = next.clone();
        upgraded.set_path(self.url.path());
        upgraded.set_query(None);
        upgraded.set_fragment(None);
        Some(Self { url: upgraded })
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
