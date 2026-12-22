//! A team named as `ORG/TEAM`.

use std::fmt;
use std::str::FromStr;

use super::Refusal;

/// A team named as `ORG/TEAM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRef {
    org: String,
    team: String,
}

impl TeamRef {
    /// The organization.
    pub fn org(&self) -> &str {
        &self.org
    }

    /// The team's name within it.
    pub fn team(&self) -> &str {
        &self.team
    }
}

impl FromStr for TeamRef {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        match raw.split_once('/') {
            Some((org, team)) if !org.is_empty() && !team.is_empty() && !team.contains('/') => {
                Ok(Self { org: org.to_owned(), team: team.to_owned() })
            }
            _ => Err(Refusal::new(format!(
                "{:?} is not ORG/TEAM; a team is its organization, one '/', and its name",
                forgejo_core::http::redact::typed(raw)
            ))),
        }
    }
}

impl fmt::Display for TeamRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.org, self.team)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_team_is_its_organization_one_slash_and_its_name() {
        let team: TeamRef = "acme/core".parse().unwrap();
        assert_eq!((team.org(), team.team()), ("acme", "core"));
        assert_eq!(team.to_string(), "acme/core");
        for bad in ["acme", "acme/", "/core", "a/b/c", "", "/"] {
            assert!(bad.parse::<TeamRef>().is_err(), "{bad:?}");
        }
        let said = "https://bob:hunter2@h.test/x".parse::<TeamRef>().unwrap_err().to_string();
        assert!(!said.contains("hunter2"), "{said}");
    }
}
