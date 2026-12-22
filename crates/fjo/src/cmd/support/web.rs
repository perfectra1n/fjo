//! Addresses of pages on the instance's web UI, for every `-w/--web` and `browse`.
//!
//! Built from parts rather than with `format!`, because the hand-built ones each made their own
//! mistakes: some trimmed a trailing `/` from the web base and some did not (`https://x//o/r`),
//! and whether a branch or a path was encoded depended on which command built it.

use std::fmt;

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::http::encode;
use forgejo_core::types::RepoSlug;

use super::resolve::{self, IdFallback};
use crate::args::UserArg;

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

/// The filters of a repository's issue and pull request list pages, which are the same page with
/// the same query names. They take ids where the API takes names, so building the address looks
/// the names up, and a name that does not exist is an error rather than an unfiltered page.
#[derive(Debug, Default)]
pub struct ListPage<'a> {
    pub state: &'a str,
    pub search: Option<&'a str>,
    pub labels: &'a [String],
    pub milestone: Option<&'a str>,
    pub author: Option<&'a UserArg>,
    pub assignee: Option<&'a UserArg>,
}

impl ListPage<'_> {
    /// The query of the page listing `slug`'s issues or pull requests under these filters.
    pub async fn query(&self, api: &Api, slug: &RepoSlug) -> Result<Vec<(&'static str, String)>> {
        let mut query = vec![("state", self.state.to_owned())];
        if let Some(q) = self.search {
            query.push(("q", q.to_owned()));
        }
        if !self.labels.is_empty() {
            let ids = resolve::label_ids(api, slug, self.labels).await?;
            let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
            query.push(("labels", ids.join(",")));
        }
        if let Some(title) = self.milestone {
            let id = resolve::milestone_id(api, slug, title, IdFallback::Accept).await?;
            query.push(("milestone", id.to_string()));
        }
        for (name, user) in [("poster", self.author), ("assignee", self.assignee)] {
            let id = match user {
                None => continue,
                Some(UserArg::Me) => api.user().get_current().await?.id,
                Some(UserArg::Login(login)) => api.user().get(login).await?.id,
            };
            query.push((name, id.to_string()));
        }
        Ok(query)
    }
}

/// Say which of the `given` flags `--web` leaves behind, because Forgejo's `page` has no query
/// parameter for them. Always said, as [`super::warn`] is: the address alone looks as if they
/// had been carried.
pub fn left_behind(page: &str, given: &[(&str, bool)]) {
    if let Some(message) = left_behind_message(page, given) {
        super::warn(&message);
    }
}

fn left_behind_message(page: &str, given: &[(&str, bool)]) -> Option<String> {
    let flags: Vec<&str> = given.iter().filter(|(_, given)| *given).map(|(f, _)| *f).collect();
    (!flags.is_empty()).then(|| {
        format!("Forgejo's {page} cannot be given {}; set it there instead", flags.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `pr create --web --title t` opening a page without the title and not
    /// saying so.
    #[test]
    fn the_flags_a_page_cannot_be_given_are_named() {
        let given = [("--title", true), ("--fill", false), ("--label", true)];
        assert_eq!(
            left_behind_message("compare page", &given).as_deref(),
            Some("Forgejo's compare page cannot be given --title, --label; set it there instead")
        );
        assert_eq!(left_behind_message("compare page", &[("--fill", false)]), None);
    }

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
