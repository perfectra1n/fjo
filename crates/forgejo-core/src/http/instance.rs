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
//! the HTTP client resolves the `..` on its way out. What is sent is the parsed URL, never the
//! text, so nothing can differ between what was checked and what goes on the wire.
//!
//! An instance at the root of a host owns every path on it, except those of the other instances
//! it was told of ([`InstanceRoot::with_neighbours`]). With only the root configured it owns the
//! whole address: nothing says that `https://host/f1` is somebody else's.

use reqwest::Url;

use crate::config::hosts::{longest_subpath_prefix, split_segments};
use crate::error::{Result, usage};
use crate::http::{encode, redact};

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
            usage(format!("{:?} is not the address of an instance", redact::typed(base)))
        })?;
        Ok(Self { url, neighbours: Vec::new() })
    }

    /// Told of the other instances fjo knows, by their addresses: what is on one of those is not
    /// on this one, although its path is below this one's.
    #[must_use]
    pub fn with_neighbours<'a>(mut self, urls: impl IntoIterator<Item = &'a str>) -> Self {
        let own = split_segments(self.url.path()).len();
        let here = urls
            .into_iter()
            .filter_map(|url| Url::parse(url).ok())
            .filter(|url| url.host_str() == self.url.host_str());
        self.neighbours.extend(here.filter(|url| split_segments(url.path()).len() > own));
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
        self.outside(url).is_none()
    }

    /// `text` parsed, if it is a URL on this instance.
    pub fn admit(&self, text: &str) -> Option<Url> {
        self.confine(text).ok()
    }

    /// `text`, normalised as it will be sent, when it is a URL on this instance.
    ///
    /// It must be absolute. A server names an endpoint, an asset or a page in full, and an empty
    /// or relative one resolved against the root would send the credential to whatever path of
    /// the instance it happened to reach (`""` is the web root itself). A scheme-relative URL
    /// (`//host/x`) names its host, so it counts as absolute: it takes the root's scheme and is
    /// then judged like any other. A relative reference the server is entitled to send, a `Link`
    /// target, goes through [`InstanceRoot::resolve`] instead.
    ///
    /// # Errors
    ///
    /// A usage error quoting `text` masked, for a URL that does not parse, is not absolute, or is
    /// not on this instance.
    pub fn confine(&self, text: &str) -> Result<Url> {
        let refused = |why: &str| {
            usage(format!(
                "{} is outside {}: {why}. fjo will not send your token to this external URL. \
                 Download it separately with curl or a browser.",
                redact::url(text),
                redact::url(self.url.as_str().trim_end_matches('/')),
            ))
        };
        let url = match Url::parse(text) {
            Ok(url) => url,
            Err(url::ParseError::RelativeUrlWithoutBase) if is_scheme_relative(text) => {
                self.url.join(text).map_err(|_| refused("it is not a URL"))?
            }
            Err(url::ParseError::RelativeUrlWithoutBase) => {
                return Err(refused("it is not an absolute URL"));
            }
            Err(_) => return Err(refused("it is not a URL")),
        };
        match self.outside(&url) {
            None => Ok(url),
            Some(why) => Err(refused(why)),
        }
    }

    /// `reference`, a `Link` target or similar the server is entitled to write relative, resolved
    /// against `request` (the URL that was requested, as RFC 8288 §3.2 says), if that is on this
    /// instance: `<?page=2>` is the requested endpoint with `page=2`.
    pub fn resolve(&self, reference: &str, request: &Url) -> Option<Url> {
        request.join(reference).ok().filter(|url| self.contains(url))
    }

    /// The instance a redirect to `next` stays on: this one, or this one over `https` when it was
    /// asked over `http`. `None` when it leaves.
    pub(crate) fn follow(&self, next: &Url) -> Option<Self> {
        if self.contains(next) {
            return Some(self.clone());
        }
        if !is_upgrade(&self.url, next) {
            return None;
        }
        let mut upgraded = next.clone();
        upgraded.set_path(self.url.path());
        upgraded.set_query(None);
        upgraded.set_fragment(None);
        let upgraded = Self { url: upgraded, ..self.clone() };
        upgraded.contains(next).then_some(upgraded)
    }

    /// Where `saved` is now, a URL of this instance from when it was reached over `http`: the same
    /// path over `https`. `None` when this instance is not that one moved, or `saved` was not on it.
    pub(crate) fn moved_here(&self, saved: &str) -> Option<Url> {
        let saved = Url::parse(saved).ok()?;
        let mut before = saved.clone();
        before.set_path(self.url.path());
        before.set_query(None);
        before.set_fragment(None);
        if !is_upgrade(&before, &self.url) {
            return None;
        }
        let before = Self { url: before, ..self.clone() };
        let below = before.contains(&saved).then(|| before.path_below(&saved))?;
        self.admit(&format!("{}{below}", self.address()))
    }

    /// Whether `url` is on an instance below this one, by the longest prefix as everywhere. The
    /// path is read the way whatever routes it may: decoded, and over `http` and `https` alike,
    /// since one usually redirects to the other.
    fn is_a_neighbours(&self, url: &Url) -> bool {
        let same_place =
            |n: &&Url| origin_of(n) == origin_of(url) || is_upgrade(n, url) || is_upgrade(url, n);
        let neighbours = self.neighbours.iter().filter(same_place).map(|n| (false, n.path()));
        let path = encode::path_as_routed(url.path());
        let segments: Vec<&str> = split_segments(&path).into_iter().filter(|s| *s != ".").collect();
        longest_subpath_prefix([(true, self.url.path())].into_iter().chain(neighbours), &segments)
            .is_some_and(|(own, _)| !own)
    }

    /// Why `url` is not on this instance, or `None` when it is.
    fn outside(&self, url: &Url) -> Option<&'static str> {
        if origin_of(url) != origin_of(&self.url) {
            return Some("it is on another host");
        }
        // Userinfo becomes an `Authorization` header of its own.
        if !url.username().is_empty() || url.password().is_some() {
            return Some("it carries credentials of its own");
        }
        match self.below(url) {
            None => Some("it is on another path of the host"),
            Some(_) if self.is_a_neighbours(url) => {
                Some("it is on another instance on the same host")
            }
            Some(path) if path.split('/').any(encode::climbs) => {
                Some("a `..` in it, escaped or followed by `;`, would climb out of the instance")
            }
            Some(_) => None,
        }
    }

    /// The path of `url` below this root's, if it is there.
    fn below<'u>(&self, url: &'u Url) -> Option<&'u str> {
        let root = self.url.path().trim_end_matches('/');
        url.path().strip_prefix(root).filter(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// The root as it is typed: `https://host/prefix`.
    pub(crate) fn address(&self) -> &str {
        self.url.as_str().trim_end_matches('/')
    }

    /// The path and query of `url`, a URL on this instance, below its root: `/` for the root.
    pub(crate) fn path_below(&self, url: &Url) -> String {
        let path = self.below(url).filter(|p| !p.is_empty()).unwrap_or("/");
        match url.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.to_owned(),
        }
    }
}

/// Whether `text` begins, as the WHATWG parser reads it, with two slashes (a `\` counts as `/`
/// for an `http` or `https` base): a URL that names its host and borrows only the scheme.
fn is_scheme_relative(text: &str) -> bool {
    let mut chars = text
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'));
    let slash = |c: Option<char>| matches!(c, Some('/' | '\\'));
    slash(chars.next()) && slash(chars.next())
}

/// The same host moving from `http` to `https`: from the default port of the one to that of the
/// other, or on the port it was already on. Any other port is another service: what answers on
/// `https://host` need not be what `http://host:3000` is.
pub(crate) fn is_upgrade(from: &Url, to: &Url) -> bool {
    from.scheme() == "http"
        && to.scheme() == "https"
        && from.host_str() == to.host_str()
        && match (from.port_or_known_default(), to.port_or_known_default()) {
            (Some(80), Some(443)) => true,
            (from, to) => from == to,
        }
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

    /// Bug this prevents: a session that was made over `http` never renewed again once its instance
    /// is reached over `https`; or, for that, one sent to where its instance never was.
    #[test]
    fn an_address_from_before_https_is_the_one_there_now() {
        let near = ["https://h/f1/other"];
        let on = |root: &str| InstanceRoot::parse(root).unwrap().with_neighbours(near);
        let moved = |root: &str, saved: &str| on(root).moved_here(saved).map(String::from);
        for (root, saved, now) in [
            ("https://h/f1", "http://h/f1/login/t?a=b", "https://h/f1/login/t?a=b"),
            ("https://h/f1", "http://H:80/f1/login/t", "https://h/f1/login/t"),
            ("https://h:3000/f1", "http://h:3000/f1/login/t", "https://h:3000/f1/login/t"),
        ] {
            assert_eq!(moved(root, saved).as_deref(), Some(now), "{root} {saved}");
        }
        for (root, saved) in [
            ("https://h/f1", "http://h:3000/f1/login/t"),
            ("https://h/f1", "http://other/f1/login/t"),
            ("https://h/f1", "http://h/f2/login/t"),
            ("https://h/f1", "http://h/f1/../f2/login/t"),
            ("https://h/f1", "http://h/f1/other/login/t"),
            ("https://h/f1", "http://me:pw@h/f1/login/t"),
            ("https://h/f1", "https://h/f1/login/t"),
            ("http://h/f1", "http://h/f1/login/t"),
            ("https://h/f1", "/login/t"),
        ] {
            assert_eq!(moved(root, saved), None, "{root} {saved}");
        }
    }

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

    /// Bug this prevents: `http://host:3000` redirecting to `https://host`, where something else
    /// is, and its token going along because that looked like the instance moved to https.
    #[test]
    fn another_port_is_no_upgrade() {
        for (from, to, same) in [
            ("http://h", "https://h/x", true),
            ("http://h:80", "https://h:443/x", true),
            ("http://h:3000", "https://h:3000/x", true),
            ("http://h:3000", "https://h/x", false),
            ("http://h", "https://h:3000/x", false),
            ("https://h", "http://h/x", false),
        ] {
            let root = InstanceRoot::parse(from).unwrap();
            assert_eq!(root.follow(&Url::parse(to).unwrap()).is_some(), same, "{from} {to}");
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

    fn base(s: &str) -> InstanceRoot {
        InstanceRoot::parse(s).expect("a test base")
    }

    fn ok(url: &str, b: &str) -> String {
        base(b).confine(url).unwrap_or_else(|e| panic!("{url} under {b}: {e}")).into()
    }

    fn refused(url: &str, b: &str) -> String {
        match base(b).confine(url) {
            Ok(u) => panic!("{url:?} under {b} must be refused, got {u}"),
            Err(e) => {
                assert_eq!(e.exit_code(), 2, "{e}");
                e.to_string()
            }
        }
    }

    #[test]
    fn a_url_on_the_instance_comes_back_normalised() {
        let b = "https://forge.test";
        assert_eq!(ok("https://forge.test/o/r/x.tgz", b), "https://forge.test/o/r/x.tgz");
        assert_eq!(ok("https://forge.test:443/o/r?a=1", b), "https://forge.test/o/r?a=1");
        assert_eq!(ok("https://FORGE.test/o", b), "https://forge.test/o");
        assert_eq!(ok("https://forge.test", b), "https://forge.test/");
        // Dot segments that stay inside are resolved, not refused.
        assert_eq!(ok("https://forge.test/a/../o/r", b), "https://forge.test/o/r");
    }

    /// Bug this prevents: an empty or relative URL resolved against the base, so a server that
    /// named `""` or `o/r` for an endpoint or an asset had fjo send its credential to whichever
    /// path of the instance that resolved to. A server-named URL is absolute or refused.
    #[test]
    fn an_empty_or_relative_url_is_refused() {
        for b in ["https://forge.test", "https://h/forgejo/"] {
            for url in ["", " ", "/o/r", "o/r", "?page=2", "#top", "../x", "\\o\\r"] {
                let e = refused(url, b);
                assert!(e.contains("not an absolute URL"), "{url:?}: {e}");
            }
        }
    }

    /// A scheme-relative URL names a host, so it is read as absolute: kept when it resolves to
    /// the base's own scheme, host and port, refused otherwise.
    #[test]
    fn a_scheme_relative_url_is_judged_by_the_host_it_names() {
        let b = "https://forge.test/forgejo";
        assert_eq!(ok("//forge.test/forgejo/o/r", b), "https://forge.test/forgejo/o/r");
        assert_eq!(ok("\t//FORGE.test:443/forgejo/x", b), "https://forge.test/forgejo/x");
        refused("//evil.example/forgejo/x", b);
        refused("//forge.test/admin", b);
        refused("\\\\evil.example\\forgejo", b);
    }

    #[test]
    fn a_subpath_install_confines_to_its_subpath() {
        for b in ["https://h/forgejo", "https://h/forgejo/"] {
            assert_eq!(ok("https://h/forgejo/o/r", b), "https://h/forgejo/o/r");
            assert_eq!(ok("https://h/forgejo", b), "https://h/forgejo");
            refused("https://h/other", b);
            refused("https://h/forgejo-admin/x", b);
            refused("https://h/", b);
            refused("/o/r", b);
        }
        assert_eq!(
            ok("https://h/forgejo/api/v1/x?page=2", "https://h/forgejo/api/v1"),
            "https://h/forgejo/api/v1/x?page=2"
        );
        refused("https://h/forgejo/o/r", "https://h/forgejo/api/v1");
    }

    /// Every spelling of `..` the WHATWG parser resolves, which `reqwest` would send resolved.
    #[test]
    fn a_dot_segment_in_any_spelling_cannot_climb_out() {
        let b = "https://h/forgejo";
        for url in [
            "https://h/forgejo/..\\..\\admin",
            "https://h/forgejo/../admin",
            "https://h/forgejo/%2e%2e/admin",
            "https://h/forgejo/%2E%2E/admin",
            "https://h/forgejo/.%2e/admin",
            "https://h/forgejo/%2e./admin",
            "https://h/forgejo/.\t./admin",
            "https://h/forgejo/.\n./admin",
            "https://h/forgejo/o/r/../../../admin",
            "https://h/forgejo/a%2F..%2F..%2Fadmin",
            "https://h/forgejo/%252e%252e/admin",
        ] {
            refused(url, b);
        }
    }

    /// What the parser leaves alone but a proxy reads as `..`: a segment decoded twice, or one
    /// whose `;` parameters a servlet-style front end drops.
    #[test]
    fn a_dot_segment_a_proxy_would_read_is_refused() {
        let b = "https://h/forgejo";
        for url in [
            "https://h/forgejo/..;/admin",
            "https://h/forgejo/%2e%2e;x/admin",
            "https://h/forgejo/o/.;/x",
            "https://h/forgejo/%252e%252e/admin",
            "https://h/forgejo/..%3B/admin",
        ] {
            refused(url, b);
        }
    }

    #[test]
    fn another_host_port_or_scheme_is_refused_and_masked() {
        let b = "https://forge.test";
        refused("https://forge.test.evil.example/x", b);
        refused("https://evil.example/forge.test/x", b);
        refused("https://forge.test:8443/x", b);
        refused("http://forge.test/x", b);
        refused("//evil.example/x", b);
        refused("https://user:pw@forge.test/x", b);
        let e = refused("https://evil.example/x?token=s3cret", b);
        assert!(!e.contains("s3cret"), "{e}");
        assert!(e.contains("https://evil.example/x?token=<redacted>"), "{e}");
        refused("not a url\u{0}", "https://forge.test/a");
    }
}
