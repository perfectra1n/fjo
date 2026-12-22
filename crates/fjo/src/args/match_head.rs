//! `--match-head-commit`: the commit a command about a pull request goes on for, and no other.

use std::str::FromStr;

use forgejo_core::types::{AbbrevSha, CommitSha};

use super::Refusal;

/// The head a pull request has to have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchHead {
    /// `current`: the one it has when the command starts.
    Current,
    /// This one, which may be abbreviated.
    Sha(AbbrevSha),
}

impl MatchHead {
    /// Whether `head`, the head as the command read it first, is the one meant.
    pub fn is(&self, head: &CommitSha) -> bool {
        match self {
            Self::Current => true,
            Self::Sha(sha) => sha.is_prefix_of(head),
        }
    }
}

impl std::fmt::Display for MatchHead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Current => f.write_str("current"),
            Self::Sha(sha) => sha.fmt(f),
        }
    }
}

impl FromStr for MatchHead {
    type Err = Refusal;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "current" {
            return Ok(Self::Current);
        }
        s.parse().map(Self::Sha).map_err(|_| {
            Refusal::new(format!(
                "{s:?} is not a commit id (7 to 64 hex digits), nor `current`, the head as it is \
                 when the command starts"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_is_a_commit_id_or_the_one_there_is() {
        let head: CommitSha = "abc1234000000000000000000000000000000000".parse().unwrap();
        let is = |typed: &str| typed.parse::<MatchHead>().map(|m| m.is(&head));
        assert_eq!(is("current"), Ok(true));
        assert_eq!(is("ABC1234"), Ok(true));
        assert_eq!(is("abc1235"), Ok(false));
        for bad in ["", "main", "HEAD", "abc12", "Current"] {
            assert!(is(bad).is_err(), "{bad}");
        }
    }
}
