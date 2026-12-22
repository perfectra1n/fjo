//! An HTTP client for the instance's web root, authenticated by cookie.
//!
//! # Why this is not [`crate::http::Client`] with another [`crate::http::Auth`] variant
//!
//! Three reasons, all structural rather than stylistic.
//!
//! **Redirects must not be followed.** A web route's answer to "you are not signed in" is a
//! `303` to `/user/login`, never a `401`. A client that follows redirects turns that into a
//! `200` carrying the login page, so every unauthenticated command would appear to succeed and
//! return HTML nobody asked for. reqwest's redirect policy is fixed per client, so this needs a
//! client of its own — the API client must keep following redirects, because pagination and
//! attachment downloads depend on it.
//!
//! **The credential must be absent, not merely unused.** `Credentials::apply` writes an
//! `Authorization` header for whatever `Auth` it holds. A web client that held one could send a
//! token to a redirect target, and the API token is the more valuable of the two secrets. This
//! type has no `Credentials` field at all, so there is nothing to leak: the same reasoning as
//! [`crate::http::Client::anonymous`], applied by construction.
//!
//! **A session is minted, not attached.** `apply` is a one-header-per-request contract with no
//! room for "and if the server says the session lapsed, get another one and try again". That
//! belongs a layer up, in [`super::session`].
//!
//! # Cross-origin protection
//!
//! Forgejo 16.0.5 guards state-changing web routes with Go's `http.CrossOriginProtection`, which
//! decides from the `Sec-Fetch-Site` and `Origin` headers rather than from a token in the page.
//! A request carrying neither is treated as same-origin or non-browser and is allowed. **This
//! client must therefore never send either header**, which is why it composes its headers
//! explicitly instead of letting a caller pass arbitrary ones into the auth path;
//! `no_browser_headers_are_ever_sent` asserts it.

use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use reqwest::Url;
use secrecy::{ExposeSecret, SecretString};

use crate::error::{Result, local_failure, usage};
use crate::http::connection::Connection;
use crate::http::transport::{HttpRequest, OutBody, Redirects, ReqwestTransport, Transport};
use crate::http::{InstanceRoot, encode, redact};

/// One cookie to present. The value is secret: a session cookie is a bearer credential.
#[derive(Clone)]
pub struct Cookie {
    pub name: &'static str,
    pub value: SecretString,
}

impl Cookie {
    pub fn new(name: &'static str, value: SecretString) -> Self {
        Self { name, value }
    }
}

/// What to send as a request body.
#[derive(Clone)]
pub enum WebBody {
    None,
    /// `application/x-www-form-urlencoded` — what Forgejo's HTML forms take.
    Form(Vec<(String, String)>),
    /// `application/json` — what the board's own JavaScript sends for moves.
    Json(Vec<u8>),
}

/// A response, fully buffered.
///
/// Web pages are small and are parsed whole; there is no streaming case here, and buffering
/// means [`WebResponse::redirects_to_login`] can be answered without the caller holding a
/// half-read body.
pub struct WebResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl WebResponse {
    /// The value of a `Set-Cookie` for `name`, if the response sets one.
    ///
    /// Reads **every** `Set-Cookie` header, not just the first: one sign-in response sets the
    /// session, the remember token and a locale cookie together, and `HeaderMap::get` would
    /// silently return whichever happened to be first.
    pub fn set_cookie(&self, name: &str) -> Option<SecretString> {
        self.set_cookie_attrs(name).map(|(v, _)| v)
    }

    /// The cookie's value and its raw attribute string (`Path=/; Max-Age=2592000; …`).
    ///
    /// # The LAST header for a name wins, and that is load-bearing
    ///
    /// A response may set the same cookie twice, and Forgejo's sign-in does exactly that:
    ///
    /// ```text
    /// Set-Cookie: session=1adbe5fe03655ecc      <- before RegenerateSession
    /// Set-Cookie: persistent=…
    /// Set-Cookie: session=4f6bf17b6364e8e3      <- after it, and the authenticated one
    /// ```
    ///
    /// `RegenerateSession` is a session-fixation defence: the id a client arrived with is
    /// discarded and a fresh one issued *after* the user id is written into the session. Taking
    /// the first match therefore stores the **pre-authentication** id, which is not a broken
    /// credential but a valid anonymous one — so requests succeed against anything public and
    /// fail against anything private, with no `401` and no redirect to explain why. That cost a
    /// long debugging session; a browser applies these headers in order and the last value wins,
    /// which is both the standard behaviour and the only correct answer here.
    pub fn set_cookie_attrs(&self, name: &str) -> Option<(SecretString, String)> {
        let mut found = None;
        for raw in self.headers.get_all(header::SET_COOKIE) {
            let Ok(text) = raw.to_str() else { continue };
            let (pair, attrs) = text.split_once(';').unwrap_or((text, ""));
            let Some((k, v)) = pair.split_once('=') else { continue };
            if k.trim() != name {
                continue;
            }
            let v = v.trim();
            // An empty value is how a cookie is *cleared* — and a later clear genuinely does
            // override an earlier set, so this replaces rather than skips.
            found = (!v.is_empty()).then(|| (SecretString::from(v), attrs.trim().to_owned()));
        }
        found
    }

    pub fn location(&self) -> Option<&str> {
        self.headers.get(header::LOCATION).and_then(|v| v.to_str().ok())
    }

    /// Whether this is Forgejo's "you are not signed in" answer.
    ///
    /// This is the *only* such signal on a web route — there is no `401` — so every caller that
    /// cares about authentication asks this rather than inspecting a status code.
    pub fn redirects_to_login(&self) -> bool {
        self.status.is_redirection()
            && self.location().is_some_and(|l| {
                let path = l.split(['?', '#']).next().unwrap_or(l);
                path.ends_with("/user/login") || path == "/user/login"
            })
    }

    /// Where a redirect points, when it is one of the two-factor legs.
    pub fn second_factor(&self) -> Option<SecondFactor> {
        if !self.status.is_redirection() {
            return None;
        }
        let l = self.location()?;
        let path = l.split(['?', '#']).next().unwrap_or(l);
        if path.ends_with("/user/two_factor") {
            Some(SecondFactor::Totp)
        } else if path.ends_with("/user/webauthn") {
            Some(SecondFactor::WebAuthn)
        } else {
            None
        }
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

/// Which second factor a sign-in was redirected into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondFactor {
    Totp,
    WebAuthn,
}

/// A cookie-authenticated client for one instance's web root.
pub struct WebClient {
    transport: Arc<dyn Transport>,
    /// `https://host[/subpath]`, no trailing slash. Never ends in `/api/v1`.
    web_base: String,
    neighbours: Vec<String>,
    headers: HeaderMap,
}

impl std::fmt::Debug for WebClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebClient")
            .field("web_base", &self.web_base)
            .field("transport", &self.transport.name())
            .finish()
    }
}

impl WebClient {
    /// Build a client with its own redirects-off transport.
    pub fn new(web_base: &str, user_agent: &str) -> Result<Self> {
        Self::with_connection(web_base, user_agent, &Connection::default())
    }

    /// As [`WebClient::new`], reaching the instance as `connection` says — the same one the API
    /// client was built with, so certificate checks, the CA, the client certificate and the
    /// configured headers reach the web routes too. Those headers cannot be `Origin` or
    /// `Sec-Fetch-*` (they are refused when set), which keeps the cross-origin contract above.
    pub fn with_connection(
        web_base: &str,
        user_agent: &str,
        connection: &Connection,
    ) -> Result<Self> {
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(std::time::Duration::from_secs(10))
            // The whole point. See the module comment: a followed `303` destroys both the
            // `Set-Cookie` a sign-in returns and the only signal that a session has lapsed.
            .redirect(reqwest::redirect::Policy::none());
        let inner = connection
            .configure(crate::http::stall::telling(builder))
            .build()
            .map_err(|e| local_failure("could not initialise the web client", e))?;
        let transport = ReqwestTransport::from_client(inner)
            .stalling(connection.stall_timeout())
            .guarding(connection);
        let mut client = Self::with_transport(web_base, transport);
        connection.apply_headers(&mut client.headers);
        Ok(client)
    }

    /// Build a client over a supplied transport, for tests.
    pub fn with_transport(web_base: &str, transport: impl Transport + 'static) -> Self {
        let mut headers = HeaderMap::new();
        // Forgejo content-negotiates some of these routes; asking for HTML is what a browser
        // does, and the JSON routes answer JSON regardless of what is asked for.
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,application/json;q=0.9,*/*;q=0.8"),
        );
        Self {
            transport: Arc::new(transport),
            web_base: redact::without_userinfo(web_base)
                .trim_end_matches('/')
                .trim_end_matches("/api/v1")
                .to_owned(),
            neighbours: Vec::new(),
            headers,
        }
    }

    /// As [`crate::http::ClientBuilder::neighbours`]: a session cookie goes to none of these.
    #[must_use]
    pub fn neighbours<'a>(mut self, urls: impl IntoIterator<Item = &'a str>) -> Self {
        self.neighbours = urls.into_iter().map(str::to_owned).collect();
        self
    }

    fn root(&self) -> Result<InstanceRoot> {
        let neighbours = self.neighbours.iter().map(String::as_str);
        Ok(InstanceRoot::parse(&self.web_base)?.with_neighbours(neighbours))
    }

    /// As [`crate::http::ClientBuilder::on_write`]. Before [`WebClient::dry_run`], which then
    /// withholds what this would be told of.
    #[must_use]
    pub fn on_write<F: Fn() + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.transport = crate::http::transport::telling(self.transport, Some(Arc::new(f)));
        self
    }

    /// Send reads, and withhold every write into `log` instead of sending it: the web-route half
    /// of [`crate::http::ClientBuilder::dry_run`], over whichever transport this client has.
    #[must_use]
    pub fn dry_run(mut self, log: Arc<crate::dry_run::DryRunLog>) -> Self {
        self.transport = Arc::new(crate::dry_run::DryRunTransport::new(self.transport, log));
        self
    }

    pub fn web_base(&self) -> &str {
        &self.web_base
    }

    /// Resolve an instance-relative path against the web root.
    ///
    /// Refuses anything that would leave the instance, by [`InstanceRoot::admit`]:
    /// a caller passes paths built from a repository slug, and a slug is user input; without
    /// this, `-R '../../evil.example/x'` on a subpath install would aim a session cookie at
    /// another application on the host. `path` is always a path, never a URL: it is appended to
    /// the web root, so `//evil.example/x` is a path on this instance too.
    ///
    /// # Errors
    ///
    /// A usage error for a path that leaves the web root once normalised.
    pub fn url_for(&self, path: &str) -> Result<String> {
        self.locate(path).map(Into::into)
    }

    /// [`WebClient::url_for`], parsed.
    fn locate(&self, path: &str) -> Result<Url> {
        let shown = redact::typed(path);
        let below = path.trim_start_matches('/');
        if below.contains("://") || path.starts_with("//") {
            return Err(usage(format!(
                "a web path must be relative to the instance, but {shown} names a host"
            )));
        }
        // As the URL parser reads it: `%2e%2e` is `..`, and `\` separates like `/`.
        let only_path = below.split(['?', '#']).next().unwrap_or(below);
        if only_path.split(['/', '\\']).any(encode::climbs) {
            return Err(usage(format!(
                "a web path may not climb out of the instance with `..`: {shown}"
            )));
        }
        match self.root()?.admit(&format!("{}/{below}", self.web_base)) {
            Some(url) => Ok(url),
            None => Err(usage(format!(
                "{shown} is not on {}, and its session goes nowhere else",
                self.web_base
            ))),
        }
    }

    /// Send one request. No redirect is followed and no retry is made here; both are decisions
    /// for the caller, who is the only one who knows whether a `303` means "lapsed" or "done".
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: WebBody,
        cookies: &[Cookie],
    ) -> Result<WebResponse> {
        let url = self.locate(path)?;
        self.send_absolute(method, url, body, cookies).await
    }

    pub(crate) async fn send_absolute(
        &self,
        method: Method,
        url: Url,
        body: WebBody,
        cookies: &[Cookie],
    ) -> Result<WebResponse> {
        let mut headers = self.headers.clone();
        if !cookies.is_empty() {
            let joined = cookies
                .iter()
                .map(|c| format!("{}={}", c.name, c.value.expose_secret()))
                .collect::<Vec<_>>()
                .join("; ");
            let mut v = HeaderValue::from_str(&joined).map_err(|_| {
                usage("the stored web session contains characters that cannot be sent as a cookie")
            })?;
            // So `--debug` and any panic print `Cookie: <redacted>` rather than the session.
            v.set_sensitive(true);
            headers.insert(header::COOKIE, v);
        }

        let out = match body {
            WebBody::None => OutBody::Empty,
            // Encoded exactly as `Body::Form` is in the API client — `encode::form`, `+` for
            // space — so a form field cannot mean one thing on one layer and another here.
            WebBody::Form(fields) => {
                let encoded = fields
                    .iter()
                    .map(|(k, v)| {
                        format!("{}={}", crate::http::encode::form(k), crate::http::encode::form(v))
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                OutBody::Bytes {
                    mime: "application/x-www-form-urlencoded".to_owned(),
                    data: Bytes::from(encoded),
                }
            }
            WebBody::Json(data) => {
                OutBody::Bytes { mime: "application/json".to_owned(), data: Bytes::from(data) }
            }
        };

        let req = HttpRequest {
            method,
            url,
            headers,
            body: out,
            timeout: None,
            instance: Some(self.root()?),
            signer: None,
            redirects: Redirects::Never,
        };
        let resp = self.transport.execute(req).await?;
        let status = resp.status;
        let headers = resp.headers.clone();
        let body = resp.bytes().await?;
        Ok(WebResponse { status, headers, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::transport::{Canned, FakeTransport};

    /// Bug this prevents: a path that climbs out of the instance in a spelling only the URL
    /// parser recognises, taking the session cookie to another instance on the host.
    #[test]
    fn a_path_cannot_climb_out_of_the_instance_however_it_is_spelled() {
        let client = WebClient::with_transport("https://h.example/f1", FakeTransport::new());
        for climbs in [
            "../f2/x",
            "/a/../../f2/x",
            "/%2e%2e/f2/x",
            "/.%2E/f2/x",
            r"/..\f2/x",
            r"\..\f2/x",
            "/..%2ff2/x",
            "/.\t./f2/x",
            "//evil.example/x",
            "https://evil.example/x",
        ] {
            assert!(client.url_for(climbs).is_err(), "{climbs}");
            let e = client.url_for(&format!("{climbs}?token=s3cret")).unwrap_err();
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
        for (path, url) in [
            ("/o/r/projects?q=a/../b", "https://h.example/f1/o/r/projects?q=a/../b"),
            ("o/r/src/v1..v2", "https://h.example/f1/o/r/src/v1..v2"),
        ] {
            assert_eq!(client.url_for(path).unwrap(), url);
        }
        // A session of the instance at the root stays off the ones fjo knows below it.
        let root = WebClient::with_transport("https://h.example", FakeTransport::new());
        assert!(root.url_for("/f1/x").is_ok());
        let root = root.neighbours(["https://h.example", "https://h.example/f1"]);
        assert!(root.url_for("/f1/x").is_err());
        assert!(root.url_for("/f10/x").is_ok());
    }

    fn client(base: &str, t: &Arc<FakeTransport>) -> WebClient {
        WebClient::with_transport(base, Arc::clone(t))
    }

    #[test]
    fn a_path_resolves_under_the_web_root() {
        let t = Arc::new(FakeTransport::new());
        let c = client("https://h/forgejo/", &t);
        assert_eq!(c.url_for("/o/r/projects").unwrap(), "https://h/forgejo/o/r/projects");
        assert_eq!(c.url_for("o/r/projects?x=1").unwrap(), "https://h/forgejo/o/r/projects?x=1");
    }

    /// Bug this prevents: a path that climbs out of a subpath install in a spelling other than
    /// a literal `..`, which the URL parser resolves all the same, so the session cookie went to
    /// another application on the host.
    #[tokio::test]
    async fn a_path_that_climbs_out_of_a_subpath_is_refused_before_a_request() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = client("https://h/forgejo", &t);
        for path in ["..\\..\\admin", "%2e%2e/admin", ".%2e/admin", ".\t./admin", "o/../../other"] {
            let e = c.url_for(path).expect_err(path);
            assert_eq!(e.exit_code(), 2, "{path}: {e}");
            let sent = c.send(Method::GET, path, WebBody::None, &[]).await;
            assert!(sent.is_err(), "{path}");
        }
        assert_eq!(t.call_count(), 0, "a refused path must never reach the network");
    }
}
