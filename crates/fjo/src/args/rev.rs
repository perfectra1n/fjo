//! A revision as a user types it: a branch, a tag, or a commit id, full or short.

use std::fmt;
use std::str::FromStr;

use forgejo_core::http::redact;

use super::Refusal;

/// A revision as typed — `main`, `v1.2.0`, `f36d1a7`, a whole id — for a route that resolves it
/// on the server (`/git/commits/{sha}`, `/commits?sha=`, a branch's `old_ref_name`).
///
/// Deliberately not classified locally: Forgejo resolves branch, tag and commit alike, and a guess
/// here (is `defaced` a commit or a branch?) would only be a second answer that can disagree
/// with the server's. What is refused is what can never be a revision and would otherwise reach
/// the server as a confusing 404 or be read as a flag: an empty value, an ASCII space or control
/// character (the set git keeps out of a ref name), a leading `-`, a leading or trailing `.`,
/// revision syntax Forgejo does not resolve (`~ ^ : ? * [ \`, `..`, `@{`), `HEAD`/`@` (the
/// server's HEAD is its default branch, not the checkout's), and a URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RevArg(String);

impl RevArg {
    /// The revision as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The characters of git's revision syntax, which no branch, tag or commit id holds.
const REV_SYNTAX: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];

impl FromStr for RevArg {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        super::ref_name(raw)?;
        // What is quoted back may be a URL without its scheme, password and all.
        let shown = redact::typed(raw);
        if raw.is_empty() {
            return Err(Refusal::new(
                "the revision is empty; pass a branch, a tag or a commit SHA",
            ));
        }
        if raw.starts_with('-') {
            return Err(Refusal::new(format!(
                "{shown:?} starts with '-', which no branch, tag or commit does"
            )));
        }
        // Forgejo takes a branch, a tag or a commit id and nothing else: revision syntax
        // (`main~2`, `v1^`, `a..b`, `x@{1}`, `:path`) is answered "no valid ref or sha".
        if raw.contains("..") || raw.contains("@{") || raw.contains(REV_SYNTAX) {
            return Err(Refusal::new(format!(
                "{shown:?} is revision syntax, which Forgejo does not resolve; pass a branch, a tag \
                 or a commit SHA"
            )));
        }
        // The server resolves `HEAD` in its bare repository, where it is the default branch, not
        // the commit checked out here: "here" is the REF left out.
        if raw == "HEAD" || raw == "@" {
            return Err(Refusal::new(format!(
                "{shown:?} would name the server's default branch, not your checkout; leave the \
                 REF out for the commit you are on, or pass its branch or SHA"
            )));
        }
        // Git refuses a ref that starts or ends with `.`, and a commit id holds none: such a
        // value is a range split in the wrong place (`a....b` read as `a...` and `.b`).
        if raw.starts_with('.') || raw.ends_with('.') {
            return Err(Refusal::new(format!(
                "{shown:?} starts or ends with '.', which no branch, tag or commit does"
            )));
        }
        // The characters git keeps out of a ref name, and no more: a ref `fjo branch create`
        // can make must be one every command can name.
        if raw.chars().any(super::refname::not_in_a_ref) {
            return Err(Refusal::new(format!(
                "{shown:?} holds a space or a control character, which no branch, tag or \
                 commit does"
            )));
        }
        Ok(Self(raw.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_arg_refuses_empty_whitespace_and_leading_dash() {
        for ok in ["main", "feat/x", "v1.2.0", "f36d1a7", "HEADS", "release@1"] {
            assert_eq!(ok.parse::<RevArg>().map(|r| r.to_string()).ok().as_deref(), Some(ok));
        }
        for bad in [
            "", " ", "a b", "-x", "--all", "a\tb", "a\u{1b}b", " main", ".b", "a.", ".", "HEAD",
            "@", "HEAD~2", "@^", "main~2", "v1^", "a..b", "x@{1}", ":src", "*",
        ] {
            let err = forgejo_core::Error::from(bad.parse::<RevArg>().expect_err(bad));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }

    /// Bug this prevents: a branch whose name git accepts (a no-break space, a C1 character) that
    /// no command could name.
    #[test]
    fn rev_arg_accepts_every_character_git_does() {
        for name in ["a\u{a0}b", "a\u{85}b", "caf\u{e9}"] {
            assert!(name.parse::<crate::args::RefName>().is_ok(), "{name:?}");
            assert_eq!(name.parse::<RevArg>().map(|r| r.to_string()).ok().as_deref(), Some(name));
        }
    }

    /// **Security.** A URL pasted for a REF is refused here, not sent, and its password is not
    /// repeated, with a scheme or without.
    #[test]
    fn a_url_is_refused_with_its_password_masked() {
        for url in ["https://bob:hunter2@h.test/o/r", "bob:hunter2@h.test/o/r", "git@h.test:o/r"] {
            let refusal = url.parse::<RevArg>().expect_err(url).to_string();
            assert!(!refusal.contains("hunter2"), "{refusal}");
        }
    }
}
