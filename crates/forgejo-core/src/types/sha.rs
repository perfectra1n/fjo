//! Commit ids: a full one, and what a user may type for one.

use std::fmt;
use std::str::FromStr;

/// A full commit id: 40 hex digits for a SHA-1 repository, 64 for SHA-256. Stored lowercase.
///
/// What gets *sent* where an API wants a commit. Forgejo 17 resolves an abbreviated
/// `MergeCommitID` itself (`services/pull/merge_manual.go`, `MergedManually`), but a full id never
/// depends on that, so an [`AbbrevSha`] a user typed is expanded to one before it is sent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitSha(String);

impl CommitSha {
    /// The width every table, label and message abbreviates a commit to.
    pub const SHORT: usize = 7;

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first [`SHORT`](Self::SHORT) digits, for labels and messages.
    pub fn short(&self) -> &str {
        self.abbrev(Self::SHORT)
    }

    /// The first `len` digits, or the whole id when it is shorter.
    pub fn abbrev(&self, len: usize) -> &str {
        abbreviate(&self.0, len)
    }
}

impl fmt::Display for CommitSha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<CommitSha> for String {
    fn from(sha: CommitSha) -> Self {
        sha.0
    }
}

impl FromStr for CommitSha {
    type Err = ParseShaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if is_hex(t) && matches!(t.len(), 40 | 64) {
            Ok(Self(t.to_ascii_lowercase()))
        } else {
            Err(ParseShaError {
                input: s.to_owned(),
                wanted: "a full commit id (40 or 64 hex digits)",
            })
        }
    }
}

/// A commit id as a user types it, full or abbreviated: 7 to 64 hex digits. Stored lowercase.
///
/// An id rather than any revision: a branch name would name wherever that branch points *now*.
/// Turn it into a [`CommitSha`] by asking the server, even at 40 digits (an abbreviation in a
/// SHA-256 repository), and check the answer with [`AbbrevSha::is_prefix_of`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AbbrevSha(String);

impl AbbrevSha {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `s` is a commit id rather than something else a user may type in the same place:
    /// an id, with at least one letter among its digits, so that an all-digit `1234567` stays a
    /// number (a pull request, say) and never turns into a commit.
    pub fn looks_like(s: &str) -> bool {
        (7..=64).contains(&s.len()) && is_hex(s) && s.bytes().any(|b| b.is_ascii_alphabetic())
    }

    /// Whether this is already a whole id rather than an abbreviation of one.
    ///
    /// Only by length, so 40 digits count as whole even though they may abbreviate a SHA-256
    /// id; ask the server when that matters, as [`AbbrevSha`] says.
    pub fn as_full(&self) -> Option<CommitSha> {
        self.0.parse().ok()
    }

    /// Whether `full` is the commit this abbreviates. A server asked to resolve `abc1234` may
    /// answer with a branch or tag of that name; this is how such an answer is caught.
    pub fn is_prefix_of(&self, full: &CommitSha) -> bool {
        full.as_str().starts_with(&self.0)
    }
}

impl fmt::Display for AbbrevSha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for AbbrevSha {
    type Err = ParseShaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if is_hex(t) && (7..=64).contains(&t.len()) {
            Ok(Self(t.to_ascii_lowercase()))
        } else {
            Err(ParseShaError { input: s.to_owned(), wanted: "a commit id (7 to 64 hex digits)" })
        }
    }
}

/// The first `len` characters of a commit id the server sent, or all of it when it is shorter.
///
/// For an id rendered as it came, unparsed: a table row must show what the server said even
/// when that is not a well-formed id. A parsed one has [`CommitSha::abbrev`].
pub fn abbreviate(sha: &str, len: usize) -> &str {
    sha.char_indices().nth(len).map_or(sha, |(end, _)| &sha[..end])
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Failed to parse a [`CommitSha`] or an [`AbbrevSha`]. The message says how to get an id,
/// because the usual cause is passing a branch name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseShaError {
    pub input: String,
    wanted: &'static str,
}

impl fmt::Display for ParseShaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not {}; `git rev-parse <ref>` prints one", self.input, self.wanted)
    }
}

impl std::error::Error for ParseShaError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_ids_parse_and_are_lowercased_and_nothing_shorter_does() {
        let sha1 = "ABCDEF0123456789abcdef0123456789ABCDEF01";
        assert_eq!(sha1.parse::<CommitSha>().map(String::from), Ok(sha1.to_ascii_lowercase()));
        let sha256 = "a".repeat(64);
        assert_eq!(sha256.parse::<CommitSha>().map(String::from), Ok(sha256));
        for bad in ["abc1234", &"a".repeat(41), &"g".repeat(40)] {
            let err = bad.parse::<CommitSha>().expect_err(bad);
            assert!(err.to_string().contains("full commit id"), "{err}");
        }
    }

    #[test]
    fn abbreviated_ids_parse_lowercased() {
        let short: AbbrevSha = "ABC1234".parse().expect("seven hex digits");
        assert_eq!(short.as_str(), "abc1234");
        let forty: AbbrevSha = "A".repeat(40).parse().expect("forty hex digits");
        assert_eq!(forty.as_str(), "a".repeat(40));
    }

    /// A 40-digit id may abbreviate a SHA-256 commit; the prefix check accepts that answer.
    #[test]
    fn forty_digits_are_a_prefix_of_a_sha256_id() {
        let forty: AbbrevSha = "a".repeat(40).parse().expect("valid");
        let full: CommitSha = format!("{}{}", "a".repeat(40), "b".repeat(24)).parse().expect("64");
        assert!(forty.is_prefix_of(&full));
    }

    #[test]
    fn a_full_id_abbreviates_to_seven_or_to_any_width() {
        let full: CommitSha = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("valid");
        assert_eq!(full.short(), "f36d1a7");
        assert_eq!(full.abbrev(8), "f36d1a7c");
        assert_eq!(full.abbrev(99), full.as_str());
    }

    /// A server's id is shown as it came, cut by characters, never split inside one.
    #[test]
    fn an_unparsed_id_abbreviates_by_characters() {
        assert_eq!(abbreviate("f36d1a7c0ffee", 7), "f36d1a7");
        assert_eq!(abbreviate("abc", 7), "abc");
        assert_eq!(abbreviate("", 7), "");
        assert_eq!(abbreviate("ééééééééé", 7), "ééééééé");
    }

    /// Bug this prevents: a pull request number such as `1234567`, all digits and of commit
    /// length, being taken for a commit; and a branch named `cafe` or a 65-digit string either.
    #[test]
    fn only_hex_with_a_letter_at_commit_length_looks_like_a_commit() {
        for yes in ["f36d1a7", "F36D1A7", &"a".repeat(40), &"a".repeat(64)] {
            assert!(AbbrevSha::looks_like(yes), "{yes}");
        }
        for no in ["1234567", "cafe", &"a".repeat(65), "main", "f36d1a7-x", " f36d1a7", ""] {
            assert!(!AbbrevSha::looks_like(no), "{no}");
        }
    }

    #[test]
    fn only_a_whole_length_abbreviation_is_full() {
        let short: AbbrevSha = "abc1234".parse().expect("valid");
        assert_eq!(short.as_full(), None);
        let forty: AbbrevSha = "A".repeat(40).parse().expect("valid");
        assert_eq!(forty.as_full().map(String::from), Some("a".repeat(40)));
    }

    /// Bug this prevents: trusting a server that resolved `abc1234` as a branch name.
    #[test]
    fn an_abbreviation_matches_only_the_commit_it_abbreviates() {
        let short: AbbrevSha = "abc1234".parse().expect("valid");
        let mine: CommitSha = format!("abc1234{}", "0".repeat(33)).parse().expect("valid");
        let other: CommitSha = "f".repeat(40).parse().expect("valid");
        assert!(short.is_prefix_of(&mine));
        assert!(!short.is_prefix_of(&other));
    }

    /// Bug this prevents: a branch name or a typo reaching the server as a "commit", where a
    /// branch name would silently record wherever that branch points now.
    #[test]
    fn branch_names_and_short_or_long_strings_are_refused_with_a_way_to_get_an_id() {
        for bad in ["main", "abc123", "", &"g".repeat(40), &"a".repeat(65)] {
            let err = bad.parse::<AbbrevSha>().expect_err(bad);
            assert!(err.to_string().contains("git rev-parse"), "{err}");
        }
    }
}
