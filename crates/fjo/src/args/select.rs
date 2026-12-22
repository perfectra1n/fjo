//! How a pull request is named on the command line.

use std::fmt;
use std::str::FromStr;

use forgejo_core::http::redact;
use forgejo_core::types::ids::IssueIndex;
use forgejo_core::types::{InstanceUrl, written_as_ssh_remote, written_as_url};

use super::Refusal;

/// A pull request as the user named it: a number, a URL, or a branch.
///
/// Every `fjo pr` positional takes one, and `fjo ci` takes one inside its own target. A
/// value that is neither a number nor a URL is a branch name, and whether that branch has a pull
/// request is the server's question; a URL that names no pull request is refused, since no branch
/// is called one. The text is kept as typed,
/// because the commands that echo a selector back (a hint, a "these disagree" refusal) must echo
/// what the user wrote, except for a URL's credentials, which are masked before it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSelector {
    typed: String,
    named: PrRef,
}

/// What a [`PrSelector`] names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrRef {
    /// `42` or `#42`, in the repository the command resolves to.
    Number(IssueIndex),
    /// `https://host/owner/name/pulls/42`, in the repository the URL names, on the instance it
    /// names, which [`InstanceUrl::on`] checks before the number can be read.
    Url(InstanceUrl<IssueIndex>),
    /// The pull request whose head is this branch.
    Branch(String),
}

impl PrSelector {
    /// What the selector names.
    pub fn named(&self) -> &PrRef {
        &self.named
    }

    /// The selector as it was typed, with the credentials of a URL masked.
    pub fn as_str(&self) -> &str {
        &self.typed
    }

    /// `https://host/owner/name/pulls/42`, in any of the shapes people paste: under a subpath
    /// install, with `/files` or `/commits` on the end, with a `?query` or a `#comment` anchor, or
    /// GitHub's `/pull/` out of habit.
    pub fn parse_url(raw: &str) -> Option<InstanceUrl<IssueIndex>> {
        InstanceUrl::parse(raw, &["pulls", "pull"], |rest| rest.split('/').next()?.parse().ok())
    }
}

impl FromStr for PrSelector {
    type Err = Refusal;

    /// A URL first, then a number (`#` allowed), and anything else is a branch.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // A value with a scheme or a leading `//` is a URL, never a branch (git refuses `:` and
        // `//` in a branch name), so its credentials are masked wherever it is kept.
        let typed = if written_as_url(s) { redact::typed(s) } else { s.to_owned() };
        let named = if let Some(url) = Self::parse_url(s) {
            PrRef::Url(url)
        } else if let Ok(index) = s.parse::<IssueIndex>() {
            PrRef::Number(index)
        } else if written_as_url(s) || written_as_ssh_remote(s) {
            return Err(Refusal::new(format!(
                "{typed:?} is not a pull request's URL, which reads \
                 https://host/owner/name/pulls/42; pass that, a number, or a branch"
            )));
        } else {
            PrRef::Branch(typed.clone())
        };
        Ok(Self { typed, named })
    }
}

impl fmt::Display for PrSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::config::Instance;
    use forgejo_core::types::RepoSlug;

    fn named(s: &str) -> PrRef {
        let sel = s.parse::<PrSelector>().expect(s);
        assert_eq!(sel.as_str(), s, "the selector keeps its text as typed");
        sel.named
    }

    #[test]
    fn each_shape_parses_to_what_it_names() {
        assert_eq!(named("12"), PrRef::Number(IssueIndex::new(12)));
        assert_eq!(named("#12"), PrRef::Number(IssueIndex::new(12)));
        let url = |s: &str, host: &str| {
            let PrRef::Url(url) = named(s) else { panic!("{s} is a URL") };
            let url = url.on(&Instance::alone(host).expect("a host")).expect("on its host");
            (url.slug, url.page)
        };
        let want = (RepoSlug::new("o", "r"), IssueIndex::new(12));
        assert_eq!(url("https://h/o/r/pulls/12?x#y", "h"), want);
        assert_eq!(url("https://h:3000/sub/o/r/pulls/12", "h:3000/sub"), want);
        assert_eq!(url("/o/r/pull/12", "h"), want);
        assert_eq!(named("feature/x"), PrRef::Branch("feature/x".to_owned()));
    }

    /// Bug this prevents: the URL of a repository or an issue, or an SSH remote, looked up as a
    /// branch of that name and reported as a branch with no pull request.
    #[test]
    fn a_url_of_no_pull_request_is_refused_as_one() {
        for typed in [
            "https://me:s3cret@h/o/r",
            "https://h/o/r/issues/3",
            "//h/o/r/tree/main",
            "git@h:o/r.git",
        ] {
            let e = forgejo_core::Error::from(typed.parse::<PrSelector>().expect_err(typed));
            assert_eq!(e.exit_code(), 2, "{typed}");
            let e = e.to_string();
            assert!(e.contains("not a pull request's URL") && !e.contains("s3cret"), "{e}");
        }
    }

    #[test]
    fn pull_request_urls_are_parsed_in_the_shapes_people_paste() {
        let cases = [
            "https://git.example.org/them/proj/pulls/42",
            "https://git.example.org/them/proj/pulls/42/files",
            // A subpath install: the prefix is not part of the slug.
            "https://example.org/forgejo/them/proj/pulls/42",
            // GitHub's spelling, because somebody will paste it out of habit.
            "https://git.example.org/them/proj/pull/42",
            // Bug this prevents: a link to a comment, or with a query, read as no pull request
            // at all and then looked up as a branch.
            "https://git.example.org/them/proj/pulls/42#issuecomment-7",
            "https://git.example.org/them/proj/pulls/42?style=split",
            "https://git.example.org/them/proj/pulls/42/files?style=split#diff-1",
        ];
        let parsed = |raw: &str, host: &str| {
            let url =
                PrSelector::parse_url(raw).unwrap_or_else(|| panic!("{raw} is a pull request"));
            let url = url.on(&Instance::alone(host).expect("a host")).expect("on its host");
            (url.slug.to_string(), url.page.get())
        };
        for raw in cases {
            let host =
                if raw.contains("/forgejo/") { "example.org/forgejo" } else { "git.example.org" };
            assert_eq!(parsed(raw, host), ("them/proj".to_owned(), 42), "{raw}");
        }
        // An owner `pull` with a repository `pulls`: the marker words are names here.
        assert_eq!(parsed("https://h/pull/pulls/pulls/3", "h"), ("pull/pulls".to_owned(), 3));
        assert_eq!(PrSelector::parse_url("them/proj"), None);
        assert_eq!(PrSelector::parse_url("https://git.example.org/them/proj"), None);
    }
}
