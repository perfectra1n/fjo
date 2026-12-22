//! Making an API token with an account's password: the one write here whose answer cannot be
//! asked for again.

use forgejo_core::error::classify::WITHHELD;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Client, Redirects, Request, encode};
use forgejo_model::{AccessToken, CreateAccessTokenOption};

/// `POST /users/{login}/tokens` on a password-authenticated `client`.
///
/// A redirect is no answer: followed, it becomes a `GET` that makes nothing. Neither is a success
/// without the token's value, which would be saved or printed as an empty token. Forgejo shows
/// the value once, so an error after the token may have been made names it and says where to
/// delete it.
pub async fn create(
    client: &Client,
    login: &str,
    body: &CreateAccessTokenOption,
) -> Result<AccessToken> {
    let mut req = Request::post(format!("/users/{}/tokens", encode::seg(login)?))
        .scope("write:user")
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
        e.with_arrival(format!(
            "a token named {} may have been made all the same; if {login} has it at {}, delete it",
            body.name,
            client.settings_url()
        ))
    })
}
