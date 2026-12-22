//! Who an allow-list or a review request names: a user, or a team of an organization.

use std::fmt;
use std::str::FromStr;

use super::{Refusal, UserArg};

/// A user (`alice`, `@me`) or a team (`acme/release`) in an allow-list or a review request.
///
/// One `/` makes a team: `ORG/TEAM`, both halves non-empty. Forgejo's logins cannot hold a `/`, so
/// the two never overlap. Whether the team belongs to the organization that owns the repository
/// is the server's question, asked before any write (`cmd::protection::check_teams`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// A user, `@me` included.
    User(UserArg),
    /// A team, as `ORG/TEAM`.
    Team(TeamRef),
}

/// A team named as `ORG/TEAM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRef {
    /// `ORG/TEAM` as typed.
    full: String,
    /// Where the `/` is.
    slash: usize,
}

impl TeamRef {
    /// The organization.
    pub fn org(&self) -> &str {
        &self.full[..self.slash]
    }

    /// The team's name within it, which is what Forgejo's allow-lists hold.
    pub fn team(&self) -> &str {
        &self.full[self.slash + 1..]
    }

    /// `raw` as `ORG/TEAM`: one `/`, and both halves there.
    fn read(raw: &str) -> Option<Self> {
        let (org, team) = raw.split_once('/')?;
        let whole = !org.is_empty() && !team.is_empty() && !team.contains('/');
        whole.then(|| Self { full: raw.to_owned(), slash: org.len() })
    }
}

/// A team where nothing else can be named (`activity --team`).
impl FromStr for TeamRef {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        Self::read(raw).ok_or_else(|| {
            Refusal::new(format!(
                "{:?} is not ORG/TEAM; a team is its organization, one '/', and its name",
                forgejo_core::http::redact::typed(raw)
            ))
        })
    }
}

impl Principal {
    /// The users and the teams of `list`, in order.
    pub fn split(list: &[Principal]) -> (Vec<&UserArg>, Vec<&TeamRef>) {
        let mut users = Vec::new();
        let mut teams = Vec::new();
        for p in list {
            match p {
                Self::User(u) => users.push(u),
                Self::Team(t) => teams.push(t),
            }
        }
        (users, teams)
    }
}

impl FromStr for Principal {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        super::account_name(raw)?;
        if raw.trim().is_empty() {
            return Err(Refusal::new("the user or team is empty; pass USER or ORG/TEAM"));
        }
        if !raw.contains('/') {
            return raw.parse().map(Self::User);
        }
        TeamRef::read(raw).map(Self::Team).ok_or_else(|| {
            Refusal::new(format!(
                "{raw:?} is neither USER nor ORG/TEAM; a team is its organization, one '/', and \
                 its name"
            ))
        })
    }
}

impl AsRef<str> for Principal {
    /// As typed: `@me`, `alice`, `acme/release`.
    fn as_ref(&self) -> &str {
        match self {
            Self::User(u) => u.as_ref(),
            Self::Team(t) => &t.full,
        }
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl fmt::Display for TeamRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_parses_user_me_and_org_team_and_refuses_half_teams() {
        assert_eq!(
            "alice".parse::<Principal>().ok(),
            Some(Principal::User(UserArg::Login("alice".into())))
        );
        assert_eq!("@me".parse::<Principal>().ok(), Some(Principal::User(UserArg::Me)));
        let Ok(Principal::Team(team)) = "acme/release".parse::<Principal>() else {
            panic!("a team")
        };
        assert_eq!(
            (team.org(), team.team(), team.to_string().as_str()),
            ("acme", "release", "acme/release")
        );
        for bad in ["acme/", "/t", "a/b/c", "", "  ", "/"] {
            let err = forgejo_core::Error::from(bad.parse::<Principal>().expect_err(bad));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }

    /// **Security.** A URL pasted for a user or a team is refused without its password repeated.
    #[test]
    fn a_url_is_refused_with_its_password_masked() {
        let refusal = "https://bob:hunter2@h.test/o".parse::<Principal>().expect_err("a URL");
        assert!(!refusal.to_string().contains("hunter2"), "{refusal}");
    }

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

    #[test]
    fn split_keeps_users_and_teams_apart_in_order() {
        let list: Vec<Principal> =
            ["a", "o/t1", "@me", "o/t2"].iter().map(|s| s.parse().expect(s)).collect();
        let (users, teams) = Principal::split(&list);
        assert_eq!(users.iter().map(|u| u.to_string()).collect::<Vec<_>>(), ["a", "@me"]);
        assert_eq!(teams.iter().map(|t| t.team()).collect::<Vec<_>>(), ["t1", "t2"]);
    }
}
