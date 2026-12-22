//! Making an API token, with an account's password or as a site administrator: the one write here
//! whose answer cannot be asked for again.

use forgejo_core::error::classify::WITHHELD;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Client, Redirects, Request, encode};
use forgejo_model::{AccessToken, CreateAccessTokenOption};

/// Whose right makes the token.
#[derive(Debug, Clone, Copy)]
pub enum By<'a> {
    /// The account's own password, which `client` is authenticated with.
    Password,
    /// A site administrator's token. `delete` is the command that deletes the new token.
    Administrator { delete: &'a Command },
}

/// `POST /users/{login}/tokens`, or an administrator's `POST /admin/users/{login}/tokens`.
///
/// A redirect is no answer: followed, it becomes a `GET` that makes nothing. Neither is a success
/// without the token's value, which would be saved or printed as an empty token. Forgejo shows
/// the value once, so an error after the token may have been made names it and says where to
/// delete it.
pub async fn create(
    client: &Client,
    by: By<'_>,
    login: &str,
    body: &CreateAccessTokenOption,
) -> Result<AccessToken> {
    let (under, scope) = match by {
        By::Password => ("", "write:user"),
        By::Administrator { .. } => ("/admin", "write:admin"),
    };
    let mut req = Request::post(format!("{under}/users/{}/tokens", encode::seg(login)?))
        .scope(scope)
        .answers_secret()
        .json_body(body)?;
    req.redirects = Redirects::Never;
    let ctx = client.request_ctx(&req);
    let made = client.json::<AccessToken>(req).await.and_then(|made| {
        if made.sha1.trim().is_empty() {
            return Err(Error::new(ErrorKind::Decode {
                pointer: "/sha1".to_owned(),
                expected: "the new token".to_owned(),
                body_excerpt: WITHHELD.to_owned(),
            })
            .with_ctx(ctx));
        }
        Ok(made)
    });
    made.map_err(|e| {
        if !e.may_have_arrived() {
            return e;
        }
        let name = &body.name;
        e.with_arrival(match by {
            By::Password => format!(
                "a token named {name} may have been made all the same; if {login} has it at {}, \
                 delete it",
                client.settings_url()
            ),
            By::Administrator { delete } => format!(
                "a token named {name} may have been made for {login} all the same; `{delete}` \
                 deletes it"
            ),
        })
    })
}
