//! A path on the instance's web root that is not an `/api/v1` route.
//!
//! The package registry lives at `/api/packages/{owner}/{type}/…`, beside the REST API rather
//! than inside it, so no generated operation reaches it. [`RootPath`] is the one way to name such
//! a route: it is built only from segments, each percent-encoded, so a package, owner or file
//! name — any of which a user or a server chose — can never add a segment, climb out with `..`,
//! or start a query. [`super::Client::root_empty`] sends a request to it with the instance's
//! credential, after the same host check every other web-root request passes.

use std::fmt;

use super::encode;
use crate::error::{Result, usage};

/// A web-root path such as `/api/packages/acme/generic/tool/1.0/tool.bin`, built from segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootPath(String);

impl RootPath {
    /// Join `segments` under the web root, each encoded with [`encode::seg`] (so `/` becomes
    /// `%2F`, and a dot segment, however it is spelled, is refused: an HTTP client or a proxy may
    /// resolve one and the request would then reach a different route). An empty segment is
    /// refused too, since it would address a different route as well.
    pub fn new<'a>(segments: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut path = String::new();
        for segment in segments {
            if segment.is_empty() {
                return Err(usage(
                    "an empty name cannot be part of a web path: it would address a different \
                     route",
                ));
            }
            path.push('/');
            path.push_str(&encode::seg(segment)?);
        }
        if path.is_empty() {
            return Err(usage("a web path needs at least one segment"));
        }
        Ok(Self(path))
    }

    /// The encoded path, starting with `/`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RootPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_path_encodes_each_segment_and_refuses_empty_ones() {
        let p = RootPath::new(["api", "packages", "acme", "generic", "a/b", "1.0", "f x.bin"])
            .expect("plain segments");
        assert_eq!(p.as_str(), "/api/packages/acme/generic/a%2Fb/1.0/f%20x.bin");

        for bad in ["", ".", ".."] {
            let err = RootPath::new(["api", "packages", bad]).expect_err(bad);
            assert_eq!(err.exit_code(), 2, "{bad:?}: {err}");
        }
        assert!(RootPath::new([]).is_err(), "no segment at all");
        // A dot inside a name is an ordinary character, not a dot segment.
        assert_eq!(RootPath::new(["..x", "a..b"]).unwrap().as_str(), "/..x/a..b");
        // Nothing a name holds can start a query or a fragment.
        assert_eq!(RootPath::new(["a?b#c"]).unwrap().as_str(), "/a%3Fb%23c");
    }
}
