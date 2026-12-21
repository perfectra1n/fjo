//! Addresses of pages on the instance's web UI, for every `-w/--web` and `browse`.
//!
//! Built from parts rather than with `format!`, because the hand-built ones each made their own
//! mistakes: some trimmed a trailing `/` from the web base and some did not (`https://x//o/r`),
//! and whether a branch or a path was encoded depended on which command built it.

use std::fmt;

use forgejo_core::Result;
use forgejo_core::http::encode;
use forgejo_core::types::RepoSlug;

use crate::runtime::Runtime;

/// A page on the instance. Segments are encoded, and slashes never double.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebUrl(String);

impl WebUrl {
    /// The instance's web root.
    pub fn root(rt: &Runtime) -> Self {
        Self::from_server(rt.client().web_base())
    }

    /// An address the server or the configuration already spelled — an object's `html_url`, the
    /// instance's web base — taken as it is, less any trailing `/`.
    pub fn from_server(url: &str) -> Self {
        Self(url.trim_end_matches('/').to_owned())
    }

    /// A repository's home page, under this root.
    ///
    /// # Errors
    ///
    /// As [`WebUrl::segment`].
    pub fn repo(self, slug: &RepoSlug) -> Result<Self> {
        self.segment(&slug.owner)?.segment(&slug.name)
    }

    /// One path segment, encoded: a `/`, a space or a `#` in `s` stays inside the segment. An
    /// empty segment adds nothing, rather than a `//`.
    ///
    /// # Errors
    ///
    /// A usage error for a `.` or `..` in any spelling, which would climb out of the page it
    /// names: see [`encode::seg`].
    pub fn segment(self, s: &str) -> Result<Self> {
        Ok(self.path(&encode::seg(s)?))
    }

    /// A tail that is already a path, appended as it is: `compare/main...feat/x`, where Forgejo
    /// expects a branch's `/` unencoded, or a file path through [`encode::path_like`].
    pub fn path(mut self, raw: &str) -> Self {
        let raw = raw.trim_start_matches('/');
        if !raw.is_empty() {
            self.0.push('/');
            self.0.push_str(raw);
        }
        self
    }

    /// A query string, encoded and in the order given; nothing at all when `pairs` is empty.
    pub fn query<K: AsRef<str>, V: AsRef<str>>(mut self, pairs: &[(K, V)]) -> Self {
        let q = encode::query_string(pairs.iter().map(|(k, v)| (k.as_ref(), v.as_ref())));
        if !q.is_empty() {
            self.0.push(if self.0.contains('?') { '&' } else { '?' });
            self.0.push_str(&q);
        }
        self
    }

    /// A fragment, `#L12`, as it is.
    pub fn fragment(mut self, anchor: &str) -> Self {
        self.0.push('#');
        self.0.push_str(anchor);
        self
    }

    /// The address, for printing or handing to a browser.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WebUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<WebUrl> for String {
    fn from(url: WebUrl) -> Self {
        url.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> WebUrl {
        WebUrl::from_server("https://git.example.org/")
    }

    /// Bug this prevents: `https://git.example.org//o/r`, from a web base configured with a
    /// trailing slash and a builder that did not trim it, or from an empty part.
    #[test]
    fn a_slash_never_doubles() {
        let slug: RepoSlug = "o/r".parse().unwrap();
        let url = root().repo(&slug).unwrap().segment("").unwrap().path("/issues").path("");
        let url = url.segment("1").unwrap();
        assert_eq!(url.as_str(), "https://git.example.org/o/r/issues/1");
        assert!(!url.as_str()["https://".len()..].contains("//"), "{url}");
    }

    /// A segment is one segment: what would split it, or end the path, is encoded.
    #[test]
    fn a_segment_encodes_slashes_spaces_and_hashes() {
        let url = root().segment("feat/a b#c").unwrap();
        assert_eq!(url.as_str(), "https://git.example.org/feat%2Fa%20b%23c");
        // A dot segment would climb out of the page it names.
        assert!(root().segment("..").is_err());
    }

    /// Forgejo's compare page wants `main...feat/x` with the branch's `/` as it is.
    #[test]
    fn a_path_is_appended_as_it_is() {
        let url = root().path("o/r/compare/main...feat/x");
        assert_eq!(url.as_str(), "https://git.example.org/o/r/compare/main...feat/x");
    }

    #[test]
    fn a_query_is_encoded_in_order_and_absent_when_empty() {
        let none: &[(&str, &str)] = &[];
        assert_eq!(root().segment("x").unwrap().query(none).as_str(), "https://git.example.org/x");
        let url = root().query(&[("q", "c++ & go"), ("state", "open")]).query(&[("page", "2")]);
        assert_eq!(url.as_str(), "https://git.example.org?q=c%2B%2B%20%26%20go&state=open&page=2");
        assert_eq!(
            root().segment("f").unwrap().fragment("L12").to_string(),
            "https://git.example.org/f#L12"
        );
    }
}
