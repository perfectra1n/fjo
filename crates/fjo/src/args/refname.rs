//! A branch or tag name, as git would accept it.

use std::fmt;
use std::str::FromStr;

use forgejo_core::http::redact;

use super::Refusal;

/// A branch or tag name as `git check-ref-format --branch` accepts it, checked at the command
/// line so a name git would refuse never reaches the server.
///
/// Refused: a URL; empty; a leading `-` (it would read as a flag) or `/`; a trailing `/`, `.` or
/// `.lock`; `..`, `//`, `@{`, a lone `@`; a component starting with `.`; an ASCII space or
/// control character, or any of `~ ^ : ? * [ \`. Anything else git accepts is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefName(String);

impl RefName {
    /// The name as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for RefName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RefName {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        super::ref_name(raw)?;
        match why_not(raw) {
            None => Ok(Self(raw.to_owned())),
            Some(why) => Err(Refusal::new(format!(
                "{:?} is not a valid branch or tag name: {why}",
                redact::typed(raw)
            ))),
        }
    }
}

/// What `git check-ref-format` would object to in `name`, if anything.
fn why_not(name: &str) -> Option<&'static str> {
    const FORBIDDEN: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];
    if name.is_empty() {
        return Some("it is empty");
    }
    if name == "@" {
        return Some("a lone '@' means HEAD");
    }
    if name == "HEAD" {
        return Some("HEAD names the checked-out commit, so a ref called HEAD is ambiguous");
    }
    if name.starts_with('-') {
        return Some("it starts with '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Some("it starts or ends with '/'");
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return Some("it ends with '.' or '.lock'");
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return Some("it contains '..', '//' or '@{'");
    }
    if name.split('/').any(|part| part.starts_with('.') || part.ends_with(".lock")) {
        return Some("a component starts with '.' or ends with '.lock'");
    }
    if name.chars().any(|c| not_in_a_ref(c) || FORBIDDEN.contains(&c)) {
        return Some("it contains a space, a control character, or one of ~ ^ : ? * [ \\");
    }
    None
}

/// Whether git refuses `c` anywhere in a ref name for being a space or a control character:
/// exactly git's set, ASCII space and ASCII control (DEL included). Other Unicode spaces and the
/// C1 range are bytes git accepts, so a ref holding them can exist and must stay nameable.
pub(super) fn not_in_a_ref(c: char) -> bool {
    c == ' ' || c.is_ascii_control()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refname_follows_check_ref_format() {
        // A no-break space and a C1 character are bytes git accepts; only ASCII ones are refused.
        let ok = [
            "main",
            "feat/x",
            "release/1.2",
            "v1.2.0",
            "a-b_c",
            "ünïcode",
            "x.y",
            "a\u{a0}b",
            "a\u{85}b",
        ];
        for name in ok {
            assert_eq!(name.parse::<RefName>().map(|r| r.to_string()).ok().as_deref(), Some(name));
        }
        let bad = [
            "",
            "-x",
            "a..b",
            "a b",
            "x.lock",
            "x/",
            "/x",
            "@{u}",
            "@",
            "HEAD",
            "x.",
            "a//b",
            ".hidden",
            "a/.b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "feat[1]",
            "a\\b",
            "tab\tx",
            "a/b.lock/c",
            "del\u{7f}",
        ];
        for name in bad {
            let err = forgejo_core::Error::from(name.parse::<RefName>().expect_err(name));
            assert_eq!(err.exit_code(), 2, "{name:?}");
        }
    }

    /// **Security.** A URL pasted for a name is refused without its password repeated.
    #[test]
    fn a_url_is_refused_with_its_password_masked() {
        for url in ["https://bob:hunter2@h.test/o/r", "bob:hunter2@h.test/o/r"] {
            let refusal = url.parse::<RefName>().expect_err(url).to_string();
            assert!(!refusal.contains("hunter2"), "{refusal}");
        }
    }
}
