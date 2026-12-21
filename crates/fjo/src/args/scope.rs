//! Whose collection a command acts on: a repository's, an organization's, yours, or the
//! instance's.

use std::fmt;

use forgejo_core::Result;
use forgejo_core::types::RepoSlug;

/// The owner of a collection Forgejo serves at four levels, under `/repos/{owner}/{repo}`,
/// `/orgs/{org}`, `/user` and `/admin`.
///
/// Each command keeps its own flags (their names and help differ), and turns them into this with
/// [`OwnerScope::from_flags`]. A group whose API has fewer levels keeps a narrower type of its own
/// rather than carrying variants it can never produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerScope {
    /// A repository's, the default.
    Repo(RepoSlug),
    /// An organization's.
    Org(String),
    /// The authenticated user's own.
    Me,
    /// The instance's, which needs an admin token.
    Global,
}

impl OwnerScope {
    /// The scope that mutually exclusive `--org`, "mine" and "instance" flags name, and the
    /// repository's when none is given.
    ///
    /// `repo` is called only in that last case, so an organization, user or instance scope works
    /// outside a checkout.
    pub fn from_flags(
        org: Option<&str>,
        mine: bool,
        global: bool,
        repo: impl FnOnce() -> Result<RepoSlug>,
    ) -> Result<Self> {
        Ok(match (org, mine, global) {
            (Some(org), _, _) => Self::Org(org.to_owned()),
            (None, true, _) => Self::Me,
            (None, false, true) => Self::Global,
            (None, false, false) => Self::Repo(repo()?),
        })
    }
}

impl fmt::Display for OwnerScope {
    /// `owner/name`, `organization acme`, `your account`, `this instance`: the end of a sentence
    /// like "created webhook 3 on …".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(slug) => write!(f, "{slug}"),
            Self::Org(org) => write!(f, "organization {org}"),
            Self::Me => f.write_str("your account"),
            Self::Global => f.write_str("this instance"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> Result<RepoSlug> {
        Ok(RepoSlug::new("acme", "widget"))
    }

    fn outside() -> Result<RepoSlug> {
        Err(forgejo_core::error::usage("not in a checkout"))
    }

    #[test]
    fn a_flag_names_the_scope_and_none_means_the_repository() {
        let scope = |org, mine, global| OwnerScope::from_flags(org, mine, global, here).unwrap();
        assert_eq!(scope(Some("acme"), false, false), OwnerScope::Org("acme".to_owned()));
        assert_eq!(scope(None, true, false), OwnerScope::Me);
        assert_eq!(scope(None, false, true), OwnerScope::Global);
        assert_eq!(scope(None, false, false), OwnerScope::Repo(RepoSlug::new("acme", "widget")));
    }

    /// Bug this prevents: `--org acme` failing outside a checkout because the repository was
    /// resolved "just in case".
    #[test]
    fn the_repository_is_resolved_only_when_it_is_the_scope() {
        assert!(OwnerScope::from_flags(Some("acme"), false, false, outside).is_ok());
        assert!(OwnerScope::from_flags(None, true, false, outside).is_ok());
        assert!(OwnerScope::from_flags(None, false, true, outside).is_ok());
        assert!(OwnerScope::from_flags(None, false, false, outside).is_err());
    }

    #[test]
    fn each_scope_reads_as_the_end_of_a_sentence() {
        let shown: Vec<String> = [
            OwnerScope::Repo(RepoSlug::new("acme", "widget")),
            OwnerScope::Org("acme".to_owned()),
            OwnerScope::Me,
            OwnerScope::Global,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(shown, ["acme/widget", "organization acme", "your account", "this instance"]);
    }
}
