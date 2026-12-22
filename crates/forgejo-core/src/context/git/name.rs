//! Names that reach git's command line as an argument of their own.
//!
//! The name of a branch comes from a server, and a server takes a push to `refs/heads/-f`: put
//! after `git checkout`, that is not a branch but the option that throws away the work tree. git
//! also reads `-`, `@{-1}` and `HEAD` as something else than a branch. So every method and
//! description here that puts a branch or a revision on a command line takes one of these types,
//! and only their constructors make one.

use std::fmt;

use super::spec::Refspec;
use crate::error::{Error, Result, usage};

/// What `git check-ref-format --branch` would object to in `name`, and what git takes for something
/// else than a branch, if anything.
pub fn not_a_branch(name: &str) -> Option<&'static str> {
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
    // Exactly git's set: other Unicode spaces and the C1 range are bytes it accepts.
    if name.chars().any(|c| c == ' ' || c.is_ascii_control() || FORBIDDEN.contains(&c)) {
        return Some("it contains a space, a control character, or one of ~ ^ : ? * [ \\");
    }
    None
}

/// The short name of a branch (`main`, `fix/x`) that git reads as that branch wherever it stands.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BranchName(String);

impl BranchName {
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        match not_a_branch(&name) {
            None => Ok(Self(name)),
            Some(why) => Err(refused("branch", &name, why)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `refs/heads/NAME`, which no tag of the same name answers for.
    pub fn full(&self) -> String {
        format!("refs/heads/{}", self.0)
    }

    /// The branch where git takes any revision.
    pub fn rev(&self) -> Rev {
        Rev(self.full())
    }
}

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&BranchName> for Refspec {
    fn from(branch: &BranchName) -> Self {
        Self::of(branch.full())
    }
}

/// A revision: a commit id, a full ref name, a range, `HEAD`. Not an option, not the exclusion
/// `^x`, and not `@{-1}`, the branch before this one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Rev(String);

impl Rev {
    pub fn new(rev: impl Into<String>) -> Result<Self> {
        let rev = rev.into();
        let why = match rev.chars().next() {
            None => "it is empty",
            Some('-') => "it starts with '-'",
            Some('^') => "it starts with '^'",
            _ if rev.starts_with("@{-") => "it names the branch checked out before",
            _ if rev.contains(|c: char| c.is_ascii_control()) => "it has a control character in it",
            _ => return Ok(Self(rev)),
        };
        Err(refused("revision", &rev, why))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(super) fn refused(what: &str, name: &str, why: &str) -> Error {
    usage(format!("git cannot be given {name:?} as a {what}: {why}"))
}

#[cfg(test)]
pub(super) mod testing {
    use super::{BranchName, Rev};

    pub fn branch(name: &str) -> BranchName {
        BranchName::new(name).expect("a branch name")
    }

    pub fn rev(rev: &str) -> Rev {
        Rev::new(rev).expect("a revision")
    }
}
