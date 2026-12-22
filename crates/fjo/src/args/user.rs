//! A user on the command line, where `@me` means whoever the token belongs to.

use std::fmt;
use std::str::FromStr;

use forgejo_client::Api;
use forgejo_core::Result;

use super::Refusal;

/// How the authenticated user is spelled in any user-valued argument.
const ME: &str = "@me";

/// A user-valued argument: a login, or `@me` for the authenticated user.
///
/// `@me` is resolved by asking the server (`GET /user`) rather than by reading the login fjo has
/// on record for the host: that record names a credential, not a verified identity, and a rotated
/// or exported token can belong to somebody else. Parsing refuses only a URL; whether the login
/// exists is the server's question.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum UserArg {
    /// `@me`.
    Me,
    /// Any other value, as typed.
    Login(String),
}

impl UserArg {
    /// The login this names, asking the server only for `@me`.
    pub async fn resolve(&self, api: &Api) -> Result<String> {
        match self {
            Self::Me => me(api).await,
            Self::Login(login) => Ok(login.clone()),
        }
    }

    /// The login an optional user names, where leaving it out means `@me`.
    pub async fn resolve_or_me(user: Option<&Self>, api: &Api) -> Result<String> {
        user.unwrap_or(&Self::Me).resolve(api).await
    }

    /// The login an optional user names, where leaving it out means no user at all: a filter
    /// or an owner that is only there when given.
    pub async fn resolve_opt(user: Option<&Self>, api: &Api) -> Result<Option<String>> {
        match user {
            Some(user) => user.resolve(api).await.map(Some),
            None => Ok(None),
        }
    }

    /// The login, when it is spelled out rather than `@me`.
    pub fn login(&self) -> Option<&str> {
        match self {
            Self::Me => None,
            Self::Login(login) => Some(login),
        }
    }
}

/// The logins `users` name, in order, with at most one `GET /user` however many say `@me`.
pub async fn resolve_users(api: &Api, users: &[UserArg]) -> Result<Vec<String>> {
    let mut mine: Option<String> = None;
    let mut out = Vec::with_capacity(users.len());
    for user in users {
        let login = match (user, &mine) {
            (UserArg::Login(login), _) => login.clone(),
            (UserArg::Me, Some(login)) => login.clone(),
            (UserArg::Me, None) => mine.insert(me(api).await?).clone(),
        };
        out.push(login);
    }
    Ok(out)
}

/// The authenticated user's login, by asking the server.
pub async fn me(api: &Api) -> Result<String> {
    Ok(api.user().get_current().await?.login)
}

impl FromStr for UserArg {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        super::account_name(s).map(|s| if s == ME { Self::Me } else { Self::Login(s) })
    }
}

/// Never `From<String>`: clap would parse with that, and refuse nothing.
impl TryFrom<String> for UserArg {
    type Error = Refusal;

    fn try_from(s: String) -> std::result::Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<UserArg> for String {
    fn from(u: UserArg) -> Self {
        match u {
            UserArg::Me => ME.to_owned(),
            UserArg::Login(login) => login,
        }
    }
}

impl AsRef<str> for UserArg {
    /// The argument as typed: `@me`, or the login.
    fn as_ref(&self) -> &str {
        match self {
            Self::Me => ME,
            Self::Login(login) => login,
        }
    }
}

impl fmt::Display for UserArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    fn user(s: &str) -> UserArg {
        s.parse().unwrap()
    }

    #[test]
    fn at_me_is_the_authenticated_user_and_anything_else_a_login() {
        assert_eq!(user("@me"), UserArg::Me);
        assert_eq!(user("ada"), UserArg::Login("ada".to_owned()));
        // Only the exact spelling: `@ME` is somebody's (odd) login, not a second way to say it.
        assert_eq!(user("@ME"), UserArg::Login("@ME".to_owned()));
        assert_eq!(user("@me").to_string(), "@me");
        assert_eq!(serde_json::to_string(&[user("@me"), user("ada")]).unwrap(), r#"["@me","ada"]"#);
    }

    fn fake() -> Arc<FakeTransport> {
        Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"tester"}"#),
        ))
    }

    /// Bug this prevents: `-a @me -r @me` costing a `GET /user` per mention.
    #[tokio::test]
    async fn at_me_costs_one_request_however_often_it_appears() {
        let fake = fake();
        let api = testing::api(fake.clone());
        let users = [user("@me"), user("ada"), user("@me")];
        assert_eq!(resolve_users(&api, &users).await.unwrap(), ["tester", "ada", "tester"]);
        assert_eq!(fake.call_count(), 1);
    }

    #[tokio::test]
    async fn a_named_user_costs_no_request() {
        let fake = fake();
        let api = testing::api(fake.clone());
        assert_eq!(resolve_users(&api, &[user("ada")]).await.unwrap(), ["ada"]);
        assert_eq!(user("ada").resolve(&api).await.unwrap(), "ada");
        assert_eq!(fake.call_count(), 0);
        assert_eq!(UserArg::resolve_or_me(None, &api).await.unwrap(), "tester");
        assert_eq!(fake.call_count(), 1);
    }

    /// Bug this prevents: an owner given as `@me` reaching the server as a user called `@me`.
    /// Every owner argument that can be the authenticated user resolves it before the request
    /// that names the owner.
    #[test]
    fn at_me_as_an_owner_is_the_authenticated_user() {
        for argv in [
            &["repo", "list", "@me"][..],
            &["search", "repos", "--owner", "@me"],
            &["search", "issues", "--owner", "@me"],
            &["search", "prs", "--owner", "@me"],
            &["admin", "repo", "list", "--owner", "@me"],
            &["admin", "repo", "create", "x", "--owner", "@me"],
            &["status", "--org", "@me"],
            &["package", "list", "@me"],
        ] {
            let fake = Arc::new(
                FakeTransport::new()
                    .on(
                        testing::method("GET"),
                        "/api/v1/user",
                        Canned::json(200, r#"{"id":1,"login":"tester"}"#),
                    )
                    .fallback(Canned::json(200, "[]")),
            );
            // What the command makes of an empty answer is not the point; the request is.
            let _ = testing::run_argv(argv, fake.clone(), testing::checkout);
            let calls: Vec<String> = fake
                .calls()
                .iter()
                .filter(|c| c.path != "/api/v1/user")
                .map(|c| format!("{} {}?{}", c.method, c.path, c.query))
                .collect();
            let argv = argv.join(" ");
            assert!(calls.iter().any(|c| c.contains("tester")), "{argv}: {calls:#?}");
            assert!(
                !calls.iter().any(|c| c.contains("@me") || c.contains("%40me")),
                "{argv}: {calls:#?}"
            );
        }
    }
}
