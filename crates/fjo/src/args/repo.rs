//! A repository on the command line.

use std::fmt;
use std::str::FromStr;

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::config::NamedHost;
use forgejo_core::http::redact;
use forgejo_core::types::{RepoRef, RepoSlug};

use super::Refusal;
use crate::runtime::RepoHost;

/// A repository argument: `name`, `owner/name`, `host/owner/name`, or a URL, as typed.
///
/// Parsing checks only the shape. Which owner a bare `name` belongs to, and whether a named host
/// is the one the command talks to, are answered by [`RepoArg::complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoArg {
    /// The argument as typed, through [`redact::typed`]: the credentials never sit in the type.
    typed: String,
    named: Named,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Named {
    /// `name` alone.
    Bare(String),
    /// With its owner, and perhaps its host.
    Full(RepoRef),
}

/// Whose repository a bare `name` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOwner<'a> {
    /// The authenticated user's, which costs a `GET /user`.
    Me,
    /// This owner's: an organization or a user, named without a request.
    Owner(&'a str),
}

impl RepoArg {
    /// The host the argument named, if it named one.
    pub fn host(&self) -> Option<&NamedHost> {
        match &self.named {
            Named::Bare(_) => None,
            Named::Full(repo) => repo.host.as_ref(),
        }
    }

    /// The owner the argument named, if it named one.
    pub fn owner(&self) -> Option<&str> {
        match &self.named {
            Named::Bare(_) => None,
            Named::Full(repo) => Some(&repo.slug.owner),
        }
    }

    /// The repository's name.
    pub fn name(&self) -> &str {
        match &self.named {
            Named::Bare(name) => name,
            Named::Full(repo) => &repo.slug.name,
        }
    }

    /// The repository this names, on `host`, which [`Runtime::host_of`](crate::runtime::Runtime)
    /// gives: the host the command talks to.
    ///
    /// A bare `name` belongs to `default`, and only [`DefaultOwner::Me`] costs a request. A host
    /// that is not the one the client is pointed at is a usage error rather than a silent request
    /// to the wrong instance: one client speaks to one host.
    pub async fn complete(
        &self,
        host: RepoHost<'_>,
        api: &Api,
        default: DefaultOwner<'_>,
    ) -> Result<RepoSlug> {
        let name = match &self.named {
            Named::Full(repo) => return host.instance().slug_of(&self.typed, repo),
            Named::Bare(name) => name,
        };
        let owner = match default {
            DefaultOwner::Owner(owner) => owner.to_owned(),
            DefaultOwner::Me => super::user::me(api).await?,
        };
        Ok(RepoSlug::new(owner, name.clone()))
    }
}

impl FromStr for RepoArg {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let named = match s.parse::<RepoRef>() {
            Ok(repo) => Named::Full(repo),
            // No `/` at all: a bare repository name, whose owner `complete` supplies, without a
            // `.git` as owner/name drops it. Not one with an `@`, which no name has: that is
            // credentials, refused as `RepoRef` refuses them.
            Err(_) if !s.contains(['/', '@']) && !bare_name(s).is_empty() => {
                Named::Bare(bare_name(s).to_owned())
            }
            Err(e) => return Err(Refusal::new(e.to_string())),
        };
        Ok(Self { typed: redact::typed(s), named })
    }
}

/// A repository with its owner, for where a bare name would not do. A value parser.
pub fn with_owner(s: &str) -> std::result::Result<RepoArg, Refusal> {
    s.parse::<RepoRef>().map_err(|e| Refusal::new(e.to_string()))?;
    s.parse()
}

/// The name of a repository about to be made, where its owner is said elsewhere: a name alone. A
/// value parser, so an `owner/name` or a URL is refused before it is sent as the name.
pub fn new_name(s: &str) -> std::result::Result<String, Refusal> {
    let shown = redact::typed(s);
    match s.parse::<RepoArg>() {
        Ok(RepoArg { named: Named::Bare(name), .. }) => Ok(name),
        _ => Err(Refusal::new(format!(
            "{shown:?} is not a repository name; give the name alone, without an owner or a host"
        ))),
    }
}

/// The repository a bare name names: trimmed, and without the `.git` a clone URL ends in.
fn bare_name(s: &str) -> &str {
    s.trim().trim_end_matches(".git")
}

impl fmt::Display for RepoArg {
    /// The argument as typed, with any credentials in it masked.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

#[cfg(test)]
mod tests {
    use forgejo_core::config::Instance;

    use super::*;

    fn parts(s: &str) -> (Option<String>, Option<String>, String) {
        let r: RepoArg = s.parse().unwrap_or_else(|e| panic!("{s:?}: {e}"));
        (r.host().map(ToString::to_string), r.owner().map(str::to_owned), r.name().to_owned())
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_owned())
    }

    #[test]
    fn each_shape_parses() {
        assert_eq!(parts("fjo"), (None, None, "fjo".to_owned()));
        assert_eq!(parts(" fjo "), (None, None, "fjo".to_owned()));
        assert_eq!(parts("me/fjo"), (None, some("me"), "fjo".to_owned()));
        assert_eq!(parts("me/fjo.git"), (None, some("me"), "fjo".to_owned()));
        // A bare name loses `.git` as owner/name does: `templates.git` is the repository
        // `templates`, and `.git` alone names none.
        assert_eq!(parts("templates.git"), (None, None, "templates".to_owned()));
        assert_eq!(parts(" templates.git "), (None, None, "templates".to_owned()));
        assert!(".git".parse::<RepoArg>().is_err());
        assert_eq!(parts("h.example/me/fjo"), (some("h.example"), some("me"), "fjo".to_owned()));
        assert_eq!(
            parts("https://h.example/me/fjo.git"),
            (some("h.example"), some("me"), "fjo".to_owned())
        );
    }

    /// Bug this prevents: `repo fork --fork-name URL` sending the URL, password and all, as the
    /// name.
    #[test]
    fn a_new_name_is_a_name_alone() {
        assert_eq!(new_name("widget").unwrap(), "widget");
        for bad in ["o/widget", "https://me:s3cret@h.example/o/widget", "me:s3cret@h", ""] {
            let e = forgejo_core::Error::from(new_name(bad).unwrap_err()).to_string();
            assert!(!e.contains("s3cret"), "{e}");
        }
    }

    async fn complete(arg: &str, default: DefaultOwner<'_>) -> Result<RepoSlug> {
        let arg: RepoArg = arg.parse().expect("a repository");
        let host = Instance::alone("git.example.org").expect("a host");
        // No request is answered: a test that needed `GET /user` would fail.
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            forgejo_core::http::FakeTransport::new(),
        ));
        arg.complete(RepoHost::certain(&host), &api, default).await
    }

    #[tokio::test]
    async fn a_bare_name_takes_the_default_owner_and_a_named_one_is_kept() {
        let org = DefaultOwner::Owner("acme");
        assert_eq!(complete("anvil", org).await.unwrap(), RepoSlug::new("acme", "anvil"));
        assert_eq!(complete("them/anvil", org).await.unwrap(), RepoSlug::new("them", "anvil"));
        let here = complete("GIT.example.org/them/anvil", DefaultOwner::Me).await.unwrap();
        assert_eq!(here, RepoSlug::new("them", "anvil"));
    }

    /// Bug this prevents: a repository named on another instance quietly read as the same
    /// `owner/name` on this one.
    #[tokio::test]
    async fn another_host_is_refused() {
        let e = complete("other.example/them/anvil", DefaultOwner::Me).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("add --host other.example"), "{e}");
    }

    /// Bug this prevents: the host of a subpath install, or one written with its default port,
    /// refused as "another host" because the raw text was compared with the normalised key.
    #[tokio::test]
    async fn a_subpath_install_and_a_default_port_name_the_host_they_are() {
        let host = Instance::alone("example.org/forgejo").expect("a host");
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            forgejo_core::http::FakeTransport::new(),
        ));
        for typed in [
            "https://example.org/forgejo/o/r",
            "https://example.org:443/forgejo/o/r",
            "https://user:tok@EXAMPLE.org:443/forgejo/o/r.git/",
            "example.org/forgejo/o/r",
        ] {
            let arg: RepoArg = typed.parse().expect("a repository");
            let slug = arg.complete(RepoHost::certain(&host), &api, DefaultOwner::Me).await;
            assert_eq!(slug.expect(typed), RepoSlug::new("o", "r"), "{typed}");
        }
        for (typed, named) in [
            ("https://example.org/o/r", "example.org"),
            ("https://example.org/other/o/r", "example.org/other"),
            ("https://example.org:3000/forgejo/o/r", "example.org:3000/forgejo"),
        ] {
            let arg: RepoArg = typed.parse().expect("a repository");
            let e =
                arg.complete(RepoHost::certain(&host), &api, DefaultOwner::Me).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{typed}");
            assert!(e.to_string().contains(&format!("add --host {named}")), "{typed}: {e}");
        }
    }

    #[test]
    fn a_shape_that_names_no_repository_is_refused() {
        for bad in ["", "  ", "/", "me/"] {
            assert!(bad.parse::<RepoArg>().is_err(), "{bad:?} must be refused");
        }
    }
}
