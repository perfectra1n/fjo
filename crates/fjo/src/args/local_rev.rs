//! A revision for a filter or a guard that names one commit.

use std::fmt;
use std::str::FromStr;

use forgejo_core::http::redact;

use super::Refusal;

/// The characters of git's revision syntax, which no branch, tag or commit id holds.
const REV_SYNTAX: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];

/// The commit `run list --commit` filters by, or `run watch --expect-head` guards: a commit id,
/// short or whole, or a revision: in a checkout of the repository anything `git rev-parse`
/// resolves (`HEAD`, `HEAD~2`), and without one a branch or a tag.
///
/// Refused at once is what git would read as a flag or could never hold: an empty value, a
/// leading `-`, whitespace or a control character.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocalRev(String);

impl LocalRev {
    /// The revision as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether only a checkout can say which commit this is: `HEAD`, and revision syntax, which
    /// Forgejo does not resolve. The server's own `HEAD` is its default branch, another commit.
    pub fn needs_checkout(&self) -> bool {
        let raw = self.0.as_str();
        matches!(raw, "HEAD" | "@")
            || raw.contains("..")
            || raw.contains("@{")
            || raw.contains(REV_SYNTAX)
    }
}

impl fmt::Display for LocalRev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for LocalRev {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        super::ref_name(raw)?;
        // What is quoted back may be a URL without its scheme, password and all.
        let shown = redact::typed(raw);
        if raw.is_empty() {
            return Err(Refusal::new("the revision is empty; pass a commit SHA, HEAD or a branch"));
        }
        if raw.starts_with('-') {
            return Err(Refusal::new(format!("{shown:?} starts with '-', which no revision does")));
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Refusal::new(format!(
                "{shown:?} holds whitespace or a control character, which no revision does"
            )));
        }
        Ok(Self(raw.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_syntax_is_taken_and_marked_as_the_checkouts() {
        for (rev, local) in [
            ("HEAD", true),
            ("@", true),
            ("HEAD~2", true),
            ("main^", true),
            ("x@{1}", true),
            ("f36d1a7", false),
            ("main", false),
            ("feat/x", false),
        ] {
            assert_eq!(rev.parse::<LocalRev>().expect(rev).needs_checkout(), local, "{rev}");
        }
        for bad in ["", "-x", "a b", "a\u{1b}b", "https://git.example.org/o/r"] {
            assert!(bad.parse::<LocalRev>().is_err(), "{bad:?}");
        }
    }
}
