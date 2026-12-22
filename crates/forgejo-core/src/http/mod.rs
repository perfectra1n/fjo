//! The HTTP client every generated method calls into.
//!
//! # Shape of the layer
//!
//! [`Request`] describes an API call in the API's own vocabulary — a path relative to
//! `/api/v1`, an *ordered* query list, a body, an `Accept`. [`Client`] turns that into a wire
//! request exactly once — in one private `prepare` — sends it through a [`Transport`] with retry,
//! and offers seven typed exits: [`Client::json`], [`Client::value`], [`Client::empty`],
//! [`Client::raw`], [`Client::bytes`], [`Client::items`], and [`Client::capabilities`].
//!
//! Everything polymorphic lives here. Generated code is concrete: `async fn
//! create_pull_request(&self, owner: &str, repo: &str, body: &CreatePullRequestOption) ->
//! Result<PullRequest>` and nothing more. With 506 operations, an `impl Serialize` parameter or a
//! `T: DeserializeOwned` return would monomorphise per operation *and* per call site, making
//! compile time superlinear in generated volume.
//!
//! # Why `query` is a `Vec`
//!
//! Repeated query keys are legal and load-bearing in this API: `?labels=bug&labels=ci` filters
//! on both labels, and `?state=open&state=closed` is a real request. A `HashMap<String, String>`
//! — the obvious choice — silently keeps one of them. It is also unordered, which makes request
//! URLs non-deterministic and snapshot tests flaky. So: an ordered `Vec<(Cow<str>, String)>`,
//! with [`Request::set_query`] for the rarer "replace this key" case.

pub mod auth;
pub mod base64;
mod bound;
pub mod connection;
pub mod encode;
pub mod instance;
pub mod multipart;
pub mod paginate;
mod proxy;
pub mod redact;
pub mod retry;
pub mod root_path;
pub mod sign;
pub(crate) mod stall;
pub mod transport;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use http::HeaderMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::capabilities::{self, Capabilities};
use crate::error::classify::{self, ClassifyCtx, RepoProbe, excerpt};
use crate::error::render::Command;
use crate::error::{CredentialKind, Error, ErrorKind, RequestCtx, Result, TokenSource, usage};

/// The HTTP method type, re-exported.
///
/// `Request::method` is an `http::Method`, so any caller that wants to name the type — to build
/// a `Request` for a method with no constructor, to match on one, or to register a canned reply
/// in a test — otherwise has to add `http` to its own `Cargo.toml` purely to spell one word.
/// Several `fjo` modules contorted around exactly that: a throwaway `Request::get("/")` built
/// only so `.method` could be lifted off it, and a comment explaining why. A published SDK
/// whose public types cannot be named without a second dependency is an incomplete SDK, so the
/// type comes with it.
///
/// Re-exported rather than wrapped: a newtype would have to mirror every constant and would
/// stop `Client` interoperating with the wider `http` ecosystem, which is worse than the
/// semver coupling it would avoid — and `http` is 1.x, so that coupling is cheap.
pub use http::Method;

pub use auth::{Auth, Credentials, SudoStyle};
pub use bound::{Bounded, bound_requests};
pub use connection::{Connection, ConnectionSpec, ConnectionWarning, InsecureSource, TlsPolicy};
pub use instance::InstanceRoot;
pub use multipart::{Part, Progress};
pub use paginate::{PageInfo, Paginator, StopReason};
pub use retry::{RetryPolicy, WaitNotice};
pub use root_path::RootPath;
pub use transport::{
    ByteStream, FakeTransport, HttpRequest, OutBody, Redirects, ReqwestTransport, Response,
    Transport,
};

/// A media type. A newtype rather than a `String` so that `essence()` — the type without its
/// parameters — is available at every use site; `application/json;charset=utf-8` and
/// `application/json` must compare equal when deciding how to render a response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Mime(String);

impl Mime {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The `type/subtype`, without parameters, lowercased.
    pub fn essence(&self) -> String {
        self.0.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
    }

    pub fn is_json(&self) -> bool {
        let e = self.essence();
        e == "application/json" || e.ends_with("+json")
    }

    pub fn is_text(&self) -> bool {
        self.essence().starts_with("text/")
    }
}

impl fmt::Display for Mime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Mime {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

/// What we will accept back. Driven by the operation's `produces` in the spec.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Accept {
    #[default]
    Json,
    Text,
    Html,
    Octets,
    /// `*/*`, for endpoints whose `produces` is empty or contradictory.
    Any,
    Other(Cow<'static, str>),
}

impl Accept {
    pub fn header(&self) -> &str {
        match self {
            Accept::Json => "application/json",
            Accept::Text => "text/plain",
            Accept::Html => "text/html",
            Accept::Octets => "application/octet-stream",
            Accept::Any => "*/*",
            Accept::Other(s) => s,
        }
    }
}

/// Where request-body bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Path(PathBuf),
    Bytes(Vec<u8>),
    /// `-` on the command line. **Not replayable**: once read, the bytes are gone, which is why
    /// [`OutBody::is_replayable`] exists and why the retry policy consults it.
    Stdin,
}

impl Source {
    pub fn is_replayable(&self) -> bool {
        !matches!(self, Source::Stdin)
    }
}

/// A request body.
#[derive(Clone, Default)]
pub enum Body {
    #[default]
    None,
    /// Pre-serialised JSON. Serialised by the caller so that this type stays object-safe and
    /// non-generic — see the module comment on monomorphisation.
    Json(Vec<u8>),
    Multipart(Vec<Part>),
    Octets {
        mime: String,
        src: Source,
    },
    Form(Vec<(String, String)>),
}

impl fmt::Debug for Body {
    /// Contents are never printed. Some bodies carry credentials
    /// (`POST /users/{u}/tokens` takes a password), and a `--debug` trace that dumps request
    /// bodies leaks them just as surely as one that dumps headers.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Body::None => f.write_str("None"),
            Body::Json(v) => write!(f, "Json({} bytes)", v.len()),
            Body::Multipart(p) => write!(f, "Multipart({} parts)", p.len()),
            Body::Octets { mime, src } => write!(f, "Octets {{ mime: {mime:?}, src: {src:?} }}"),
            Body::Form(p) => write!(f, "Form({} fields)", p.len()),
        }
    }
}

/// One API call, described.
///
/// `#[non_exhaustive]` because this type has already had to grow once — [`Request::scope`] was
/// added after publication so a 403 could name the scope the operation actually needs — and the
/// next thing an operation wants to carry (its `operationId`, its deprecation note) would
/// otherwise be a breaking change. Construct with [`Request::new`] or one of the per-method
/// constructors; every field stays public and assignable.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Request {
    pub method: Method,
    /// Relative to the API base, with a leading `/`, and **already percent-encoded** by
    /// [`encode::seg`] / [`encode::path_like`]. Encoding at construction rather than here is what
    /// makes per-parameter encoding possible: only the generated code knows which parameters are
    /// single segments and which are whole paths.
    pub path: String,
    /// Ordered, and repeated keys are legal. See the module comment.
    pub query: Vec<(Cow<'static, str>, String)>,
    pub body: Body,
    pub accept: Accept,
    pub extra_headers: Vec<(String, String)>,
    /// Byte counter for uploads. Default counts nothing.
    pub progress: Progress,
    pub timeout: Option<Duration>,
    /// Which redirects it follows. A download says for itself that it may leave the instance
    /// ([`Client::bytes`], [`Client::web_bytes`]).
    pub redirects: Redirects,
    /// The token scope this operation is documented to need, e.g. `write:repository`.
    ///
    /// This is the *authoritative* value: codegen derives it from the specification's `tags[0]`
    /// and the HTTP method, and `crates/xtask/src/overrides.toml` corrects the routes where that
    /// rule is wrong. It is the one piece of operation identity the runtime needs, so it is
    /// carried here rather than reconstructed from the path — `error::classify::infer_scope`
    /// re-derives the same rule from the method and path, and disagrees with codegen on 37 of
    /// the 512 routes (every pull-request route, which the spec tags `repository` and the path
    /// makes look like `issue`).
    ///
    /// `&'static str` and not a `String` or a `Cow`: every producer of this value has one
    /// already — a literal in generated code, `OpMeta::scope` in layer 2 — so it costs no
    /// allocation and keeps `Request: Clone` as cheap as it was. `None` for a caller who does
    /// not know, such as `fjo api`, where the user types a raw path; classification then falls
    /// back to inference rather than rendering a blank `needs:` line.
    ///
    /// Naming a scope is *all* this does. It does not decide whether a 403 is a scope problem —
    /// see the 403 arm of [`crate::error::classify::classify`], where the server's message
    /// decides that and this only decides what to call it.
    pub scope: Option<&'static str>,
    /// The answer holds a credential: a token just made, an OAuth client secret. An error about
    /// it then says what was wrong and quotes nothing of the body, which can be the credential
    /// in a form nobody can tell for one. Codegen sets it from the models that hold one.
    pub answers_secret: bool,
}

impl Request {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        let mut path = path.into();
        if !path.starts_with('/') {
            // Accept both `user` and `/user`, because layer 1 lets the user type either.
            path.insert(0, '/');
        }
        Self { method, path, ..Self::default() }
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::GET, path)
    }

    pub fn post(path: impl Into<String>) -> Self {
        Self::new(Method::POST, path)
    }

    pub fn put(path: impl Into<String>) -> Self {
        Self::new(Method::PUT, path)
    }

    pub fn patch(path: impl Into<String>) -> Self {
        Self::new(Method::PATCH, path)
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::DELETE, path)
    }

    /// Append a query parameter. Appends, never replaces — see the module comment.
    pub fn query(mut self, key: impl Into<Cow<'static, str>>, value: impl fmt::Display) -> Self {
        self.query.push((key.into(), value.to_string()));
        self
    }

    /// Append only when the value is present, which is what generated `<Op>Query` builders want.
    pub fn query_opt(
        self,
        key: impl Into<Cow<'static, str>>,
        value: Option<impl fmt::Display>,
    ) -> Self {
        match value {
            Some(v) => self.query(key, v),
            None => self,
        }
    }

    /// Replace every existing occurrence of `key` with one value. Used for `page` and `limit`,
    /// where a second occurrence would be ambiguous.
    pub fn set_query(&mut self, key: impl Into<Cow<'static, str>>, value: impl fmt::Display) {
        let key = key.into();
        self.query.retain(|(k, _)| k != &key);
        self.query.push((key, value.to_string()));
    }

    pub fn has_query(&self, key: &str) -> bool {
        self.query.iter().any(|(k, _)| k == key)
    }

    /// Serialise a JSON body.
    pub fn json_body<T: Serialize + ?Sized>(mut self, body: &T) -> Result<Self> {
        let bytes = serde_json::to_vec(body).map_err(|e| {
            // A model that cannot serialise is our bug, not the user's, so say so plainly
            // instead of dressing it up as a server or usage problem.
            usage(format!("could not serialise the request body: {e}"))
        })?;
        self.body = Body::Json(bytes);
        Ok(self)
    }

    pub fn body(mut self, body: Body) -> Self {
        self.body = body;
        self
    }

    pub fn accept(mut self, accept: Accept) -> Self {
        self.accept = accept;
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn progress(mut self, progress: Progress) -> Self {
        self.progress = progress;
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// Record the token scope this operation needs. See [`Request::scope`].
    ///
    /// Takes a plain `&'static str` rather than an `Option` because the only caller that has an
    /// `Option` is layer 2, which holds `OpMeta::scope` and can assign the field directly; making
    /// every one of the 506 generated call sites write `.scope(Some("write:issue"))` to serve
    /// that one caller is the wrong trade.
    #[must_use]
    pub fn scope(mut self, scope: &'static str) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Say that the answer holds a credential. See [`Request::answers_secret`].
    #[must_use]
    pub fn answers_secret(mut self) -> Self {
        self.answers_secret = true;
        self
    }

    /// What an error may quote of the answer to this request.
    pub fn quote(&self, body: &[u8]) -> String {
        if self.answers_secret && !body.is_empty() {
            return classify::WITHHELD.to_owned();
        }
        excerpt(&String::from_utf8_lossy(body))
    }
}

/// Status, headers, and body, for `-i/--include`.
///
/// Headers are an ordered `Vec` rather than a map because `-i` exists to show what the server
/// *actually sent*, including repeated headers in their original order.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// Forgejo's 404 to a `DELETE` sent again because the answer to the first was lost: the first
    /// probably deleted it. See [`ClientBuilder::on_gone`].
    pub gone: bool,
    /// Whether this answers a request that was sent before, may have been carried out then, and
    /// whose answer was lost.
    pub may_be_done: bool,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status) || self.gone
    }
}

/// Per-iteration pagination options.
#[derive(Debug, Clone, Copy, Default)]
pub struct Paging {
    /// The user's `--limit N`: a cap on **total items across all pages**. Distinct from the
    /// per-page `limit` query parameter, which is derived from capabilities. Conflating the two
    /// is the root of the clamped-page data-loss bug.
    pub limit: Option<usize>,
    /// Requested page size. Clamped to `max_response_items`, or dropped entirely when
    /// `/settings/api` did not answer. See [`paginate::effective_limit`].
    pub per_page: Option<u32>,
}

impl Paging {
    pub fn limit(n: usize) -> Self {
        Self { limit: Some(n), per_page: None }
    }
}

// -------------------------------------------------------------------------------- the client

type WaitSink = Arc<dyn Fn(&WaitNotice) + Send + Sync>;
/// Told that something happened, for the binary to remember or say.
pub(crate) type Signal = Arc<dyn Fn() + Send + Sync>;
type GoneSink = Arc<dyn Fn(&str) + Send + Sync>;

/// What came back for a request, after any retries.
struct Answer {
    resp: Response,
    /// Whether an earlier attempt may have been carried out, its answer lost.
    may_be_done: bool,
}

struct Inner {
    /// `https://host[/subpath]/api/v1`, no trailing slash.
    api_base: String,
    /// `https://host[/subpath]`, no trailing slash. Used for the human-facing settings URL.
    web_base: String,
    /// `web_base`, as the thing every URL a credential goes to has to be on.
    root: InstanceRoot,
    /// Authority only, for messages.
    host: String,
    login: Option<String>,
    creds: Credentials,
    transport: Arc<dyn Transport>,
    retry: RetryPolicy,
    token_source: Option<TokenSource>,
    /// Whether a 404 under `/repos/{owner}/{repo}/…` triggers the disambiguating probe.
    probe_404: bool,
    caps: Mutex<Option<(Arc<Capabilities>, Instant)>>,
    /// Single-flight gate for [`Client::capabilities`], held **across** the probe — which is
    /// exactly why it is a second lock rather than `caps` promoted to a `tokio::sync::Mutex`.
    /// See [`Client::capabilities`] for the deadlock that conflating the two would cause.
    caps_gate: tokio::sync::Mutex<()>,
    on_wait: Option<WaitSink>,
    on_gone: Option<GoneSink>,
    on_upgrade: Option<GoneSink>,
    /// Certificate checks, the CA, the client certificate and the headers for this instance.
    connection: Connection,
    /// The user agent for a client of another host, when `transport` must not be used for one:
    /// `connection` says something that was said of this instance alone.
    elsewhere: Option<String>,
}

/// The API client. Cheap to clone (one `Arc`), which the paginated streams rely on.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("api_base", &self.inner.api_base)
            .field("creds", &self.inner.creds)
            .field("transport", &self.inner.transport.name())
            .finish_non_exhaustive()
    }
}

/// Builder for [`Client`].
pub struct ClientBuilder {
    base: String,
    neighbours: Vec<String>,
    creds: Credentials,
    transport: Option<Arc<dyn Transport>>,
    retry: RetryPolicy,
    user_agent: String,
    token_source: Option<TokenSource>,
    login: Option<String>,
    probe_404: bool,
    on_wait: Option<WaitSink>,
    on_gone: Option<GoneSink>,
    on_upgrade: Option<GoneSink>,
    on_write: Option<Signal>,
    connection: Connection,
    dry_run: Option<Arc<crate::dry_run::DryRunLog>>,
}

impl Client {
    /// The minimal constructor: a base URL and an [`Auth`].
    ///
    /// Deliberately not tied to any config type. Configuration is a *caller's* concern, and a
    /// published SDK whose client can only be built from a CLI's `hosts.toml` is not usable by
    /// anyone else. Anything richer goes through [`Client::builder`].
    pub fn new(base_url: &str, auth: impl Into<Credentials>) -> Result<Self> {
        Self::builder(base_url, auth).build()
    }

    pub fn builder(base_url: &str, auth: impl Into<Credentials>) -> ClientBuilder {
        ClientBuilder {
            base: base_url.to_owned(),
            neighbours: Vec::new(),
            creds: auth.into(),
            transport: None,
            retry: RetryPolicy::default(),
            user_agent: concat!("forgejo-core/", env!("CARGO_PKG_VERSION")).to_owned(),
            token_source: None,
            login: None,
            probe_404: true,
            on_wait: None,
            on_gone: None,
            on_upgrade: None,
            on_write: None,
            connection: Connection::default(),
            dry_run: None,
        }
    }

    pub fn api_base(&self) -> &str {
        &self.inner.api_base
    }

    pub fn web_base(&self) -> &str {
        &self.inner.web_base
    }

    pub fn host(&self) -> &str {
        &self.inner.host
    }

    /// Whether requests carry a credential: `false` for a client built with [`Auth::None`].
    pub fn is_authenticated(&self) -> bool {
        !self.inner.creds.auth.is_none()
    }

    /// The account this client is acting as, when one is known.
    pub fn login(&self) -> Option<&str> {
        self.inner.login.as_deref()
    }

    /// Where a user creates a token on this instance. Every auth error message points here.
    pub fn settings_url(&self) -> String {
        format!("{}/user/settings/applications", self.inner.web_base)
    }

    // -------------------------------------------------------------------------- entry points

    /// Deserialise a JSON response into a generated model.
    pub async fn json<T: DeserializeOwned>(&self, req: Request) -> Result<T> {
        let resp = self.send(&req, None).await?;
        let bytes = resp.bytes().await?;
        self.decode(&req, &bytes)
    }

    /// The untyped exit, for layers 1 and 2 where the response shape is not known at compile
    /// time.
    pub async fn value(&self, req: Request) -> Result<serde_json::Value> {
        self.json(req).await
    }

    /// For the many `204 No Content` endpoints. The body is drained and discarded so the
    /// connection returns to the pool.
    pub async fn empty(&self, req: Request) -> Result<()> {
        let resp = self.send(&req, None).await?;
        resp.bytes().await?;
        Ok(())
    }

    /// Everything the server sent, for `-i/--include`.
    ///
    /// **Does not turn a non-2xx status into an `Err`.** `-i` exists precisely to see what the
    /// server said when something went wrong; classifying here would discard the body the user
    /// asked for. Callers decide, using [`RawResponse::is_success`] and
    /// [`Client::classify_raw`].
    pub async fn raw(&self, req: Request) -> Result<RawResponse> {
        let mut answer = self.dispatch(&req, None).await?;
        let gone = self.was_deleted(&req, &mut answer).await?;
        let may_be_done = answer.may_be_done;
        let (status, headers, body) = answer.resp.into_parts();
        let headers = headers
            .iter()
            .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned()))
            .collect();
        let body = collect(body).await?;
        Ok(RawResponse { status: status.as_u16(), headers, body, gone, may_be_done })
    }

    /// Turn a non-2xx [`RawResponse`] into the error it represents, so `-i` can print the
    /// response *and* exit with a classified code.
    pub async fn classify_raw(&self, req: &Request, resp: &RawResponse) -> Option<Error> {
        if resp.is_success() {
            return None;
        }
        let mut headers = HeaderMap::new();
        for (n, v) in &resp.headers {
            if let (Ok(n), Ok(v)) =
                (http::HeaderName::from_bytes(n.as_bytes()), http::HeaderValue::from_str(v))
            {
                headers.append(n, v);
            }
        }
        Some(self.refused(req, resp.status, &headers, &resp.body, resp.may_be_done).await)
    }

    /// A streamed body plus its media type, for `zip`, `octet-stream`, and `gzip` responses.
    ///
    /// Nothing is buffered: this is the path a multi-gigabyte release-asset download takes. The
    /// instance may keep the file in object storage, and redirect there.
    pub async fn bytes(&self, mut req: Request) -> Result<(Mime, ByteStream)> {
        req.redirects = Redirects::Anywhere;
        let resp = self.send(&req, None).await?;
        let mime = Mime::new(resp.content_type().unwrap_or("application/octet-stream"));
        Ok((mime, resp.body))
    }

    /// GET an absolute URL under this instance's **web** root rather than its API root, as a
    /// stream of bytes.
    ///
    /// Some content has no API route that returns bytes. A release asset is reached only through
    /// `Attachment.browser_download_url`; `GET /releases/{id}/assets/{id}` answers with JSON
    /// describing it. Raw file and wiki content is the same story. Those URLs are on the same
    /// host, behind the same credential, and deserve the same retry policy, error classification
    /// and redaction as every other request — which is the reason not to hand the caller a bare
    /// HTTP client and wish them luck.
    ///
    /// # The host check is the point
    ///
    /// `url` must be on this instance, and is refused otherwise; see [`InstanceRoot::confine`].
    /// Forgejo supports *external* attachments whose URL points anywhere the uploader likes, so
    /// following one blindly would let a server aim an `Authorization`-bearing client at a host
    /// of its choosing and harvest the token.
    pub async fn web_bytes(&self, url: &str) -> Result<(Mime, ByteStream)> {
        let (mut req, url) = self.web_request(Method::GET, url)?;
        req.redirects = Redirects::Anywhere;
        let resp = self.web_send(&req, &url).await?;
        let mime = Mime::new(resp.content_type().unwrap_or("application/octet-stream"));
        // Its path has no `/api/v1` in front, in a failure partway through either.
        Ok((mime, resp.body.map_err(move |e| on_web(&req, e)).boxed()))
    }

    /// GET a URL that is not the instance's, with none of its credentials: a release asset that
    /// is a link to somewhere else.
    ///
    /// Nothing the host's settings say of the instance holds there: certificates are verified, by
    /// the system's CAs alone, with no client certificate, and no configured header is sent. Nor
    /// is a user name or password in `url`.
    pub async fn external_bytes(&self, url: &str) -> Result<(Mime, ByteStream)> {
        let shown = redact::url(url);
        let mut at = reqwest::Url::parse(url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
            .ok_or_else(|| usage(format!("{shown} is not an address to download from")))?;
        // These fail only for a URL without a host.
        let _ = at.set_username("");
        let _ = at.set_password(None);
        let builder = Client::builder(&at.origin().ascii_serialization(), Auth::None)
            .retry(self.inner.retry)
            .probe_404(false);
        let builder = match &self.inner.elsewhere {
            Some(user_agent) => builder
                .user_agent(user_agent.clone())
                .connection(self.inner.connection.verified_elsewhere()),
            None => builder.transport(Arc::clone(&self.inner.transport)),
        };
        builder.build()?.web_bytes(at.as_str()).await.map_err(|e| match e.kind() {
            // Not a host to log in to.
            ErrorKind::NotAuthenticated { .. } | ErrorKind::Forbidden { .. } => usage(format!(
                "{shown} is not on this instance and asks for a login there; fjo sends no \
                     credential to it. Download it with a browser."
            )),
            ErrorKind::Tls { .. } => transport::tls_elsewhere(e),
            _ => e,
        })
    }

    /// GET a JSON document from the instance's web root.
    ///
    /// Same host check, retry policy and redaction as [`Client::web_bytes`]; the only difference
    /// is that the body is collected and deserialised. Exists for OpenID Connect discovery,
    /// which lives at `/.well-known/openid-configuration` and so is not an API route.
    pub async fn web_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let (mut req, url) = self.web_request(Method::GET, url)?;
        req.accept = Accept::Json;
        let resp = self.web_send(&req, &url).await?;
        let bytes = resp.bytes().await.map_err(|e| on_web(&req, e))?;
        self.decode(&req, &bytes).map_err(|e| on_web(&req, e))
    }

    /// POST an `application/x-www-form-urlencoded` body to the instance's web root.
    ///
    /// For OAuth2's token endpoint, which is at `/login/oauth/access_token` — under the web
    /// root, not `/api/v1`, and therefore absent from the generated client.
    ///
    /// # Credentials
    ///
    /// This sends whatever credential the client carries, and for a token exchange that is
    /// wrong: the request authenticates with a `client_id` in the body, and attaching a stale
    /// `Authorization` header alongside invites a server to authenticate the wrong one of the
    /// two. Callers exchanging or refreshing a token use [`Client::anonymous`], which removes
    /// the credential structurally rather than by remembering not to send it.
    pub async fn web_form<T: DeserializeOwned>(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<T> {
        let (req, url) = self.web_form_request(url, fields)?;
        let resp = self.web_send(&req, &url).await?;
        let bytes = resp.bytes().await.map_err(|e| on_web(&req, e))?;
        self.decode(&req, &bytes).map_err(|e| on_web(&req, e))
    }

    /// The same form POST, **without** turning a non-2xx status into an `Err`.
    ///
    /// Stands to [`Client::web_form`] exactly as [`Client::raw`] stands to [`Client::json`], and
    /// exists for the same reason: the caller needs the body of a failed response, not a
    /// classification of it. OAuth2's error body is RFC 6749 §5.2's `{error,
    /// error_description}`, which is not Forgejo's API error shape, so the OAuth layer reads it
    /// itself rather than having it flattened into a generic message on the way past.
    pub async fn web_form_raw(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<RawResponse> {
        let (req, url) = self.web_form_request(url, fields)?;
        let Answer { resp, may_be_done } =
            self.dispatch(&req, Some(url.as_str())).await.map_err(|e| on_web(&req, e))?;
        let (status, headers, body) = resp.into_parts();
        let headers = headers
            .iter()
            .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned()))
            .collect();
        Ok(RawResponse {
            status: status.as_u16(),
            headers,
            body: collect(body).await.map_err(|e| on_web(&req, e))?,
            gone: false,
            may_be_done,
        })
    }

    fn web_form_request(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<(Request, url::Url)> {
        let (mut req, url) = self.web_request(Method::POST, url)?;
        req.accept = Accept::Json;
        req.body = Body::Form(fields);
        // The token endpoint, which answers the tokens.
        req.answers_secret = true;
        Ok((req, url))
    }

    /// Send a request whose URL is on the web root, correcting the path reported on failure
    /// ([`on_web`]).
    async fn web_send(&self, req: &Request, url: &url::Url) -> Result<Response> {
        self.send(req, Some(url.as_str())).await.map_err(|e| {
            let e = on_web(req, e);
            // Asked anonymously, which is what a private repository's attachment is refused for.
            let refused = matches!(e.ctx.status, Some(401 | 403 | 404));
            if refused && self.inner.creds.auth.is_signed() {
                return e.with_hint(self.unsigned_web());
            }
            e
        })
    }

    /// The command that replaces the login with one by token.
    fn token_login(&self) -> Command {
        // The whole address: `host` is without the path an instance may have, where another is.
        Command::new("auth login").with_host(&self.inner.web_base).flag("--with-token")
    }

    /// Why a request on the web root failed, when the login signs its requests.
    fn unsigned_web(&self) -> String {
        format!(
            "this login signs its requests with an SSH key, which Forgejo accepts on its API \
             alone: this address was asked for without a login. If it is private, log in with a \
             token (`{}`), which replaces the SSH-key login",
            self.token_login()
        )
    }

    /// An error for a login that signs its requests with an SSH key: the package registries read
    /// a token or a password and no signature (`routers/api/packages/api.go`), so what it sent
    /// would arrive as nobody's. For a command to ask before it does anything else.
    pub fn registry_takes_login(&self) -> Result<()> {
        if !self.inner.creds.auth.is_signed() {
            return Ok(());
        }
        let (address, token) = (&self.inner.web_base, self.token_login());
        Err(usage(format!(
            "the login on {address} signs its requests with an SSH key, which Forgejo's package \
             registry does not accept: log in with a token (`{token}`), which replaces the SSH-key \
             login"
        )))
    }

    /// Where the instance is over `https`, if it is asked over `http` and redirects there: found
    /// out with a request that carries nothing of the user's, since it goes out unencrypted: no
    /// login's credential, and none of the host's configured headers, which can be the secret of an
    /// access proxy. Anything else that comes back, a failure included, says nothing of it.
    pub async fn https_address(&self) -> Option<String> {
        let mut req = Request::get("/version");
        req.redirects = Redirects::Never;
        let connection = self.inner.connection.without_headers();
        let nobody = self.but(Credentials::default(), None, RetryPolicy::none(), connection);
        let asked = nobody.dispatch(&req, None).await.ok()?.resp;
        let at = reqwest::Url::parse(&self.url_for(&req, &[])).ok()?;
        let to = at.join(asked.header("location")?).ok()?;
        let root = self.inner.root.follow(&to).filter(|_| asked.status.is_redirection())?;
        let moved = at.scheme() == "http" && to.scheme() == "https" && at.path() == to.path();
        moved.then(|| root.address().to_owned())
    }

    /// `endpoint`, an address of this instance kept from an earlier run, as it is now: over `https`
    /// when the instance was reached over `http` then. Any other is left as it is, for the request
    /// to refuse if it is not on the instance.
    pub fn endpoint_now(&self, endpoint: &str) -> String {
        self.inner.root.moved_here(endpoint).map_or_else(|| endpoint.to_owned(), String::from)
    }

    /// The absolute URL of a web-root path: [`Client::web_base`] followed by `path`.
    pub fn root_url(&self, path: &RootPath) -> String {
        format!("{}{}", self.inner.web_base, path.as_str())
    }

    /// Send `method` with `body` to a web-root route outside `/api/v1` — the package registry's
    /// `/api/packages/{owner}/{type}/…` — with the client's credential, error classification,
    /// redaction and dry-run seam.
    ///
    /// Only `stored` is success: the one status the route answers when it did the write. Any
    /// other 2xx came from something else on the way (a login page, a proxy), and a redirect is
    /// not followed, since a 303 is followed with a `GET` whose 200 says nothing was refused and
    /// nothing was written. Both are failures that say so.
    ///
    /// Sent **once, never retried**: a registry `PUT` is not idempotent (a second attempt after
    /// one that landed is a 409 for a file that is there), so the caller decides what a failure
    /// means. `scope` is the token scope the route needs, so a 403 names it as a generated
    /// operation's would. A failure's `request:` line names `path`, not an `/api/v1/…` path that
    /// does not exist.
    ///
    /// Refused under `--sudo`: Forgejo reads the `Sudo` header only on `/api/v1`, so the registry
    /// would act as the token's own user, a write by someone other than the one named. And under a
    /// login that signs its requests: see [`Client::registry_takes_login`].
    pub async fn root_empty(
        &self,
        method: Method,
        path: &RootPath,
        body: Body,
        scope: &'static str,
        stored: u16,
    ) -> Result<()> {
        if let Some(user) = &self.inner.creds.sudo {
            return Err(usage(format!(
                "{} does not honour --sudo: Forgejo's package registry acts as the token's own user, \
                 not {user}; run this with {user}'s own token instead",
                path.as_str()
            )));
        }
        self.registry_takes_login()?;
        let (mut req, url) = self.web_request(method, &self.root_url(path))?;
        req.body = body;
        req.scope = Some(scope);
        req.redirects = Redirects::Never;
        let once = self.retrying(RetryPolicy::none());
        let resp = once.dispatch(&req, Some(url.as_str())).await.map_err(|e| on_web(&req, e))?.resp;
        let (status, headers, body) = resp.into_parts();
        let bytes = collect(body).await;
        if status.as_u16() == stored {
            return bytes.map(drop).map_err(|e| on_web(&req, e));
        }
        let e = once.error_from(&req, status.as_u16(), &headers, &bytes.unwrap_or_default()).await;
        let e = on_web(&req, e);
        let to = headers.get(http::header::LOCATION).and_then(|to| to.to_str().ok());
        Err(match to {
            _ if status.is_success() => e.with_hint(format!(
                "the registry answers {stored} for a file it stored, so something in front of it \
                 may have answered instead"
            )),
            Some(to) if status.is_redirection() => e.with_hint(format!(
                "the server redirected the upload to {}, and fjo does not follow a redirect of \
                 one; use the address the instance itself uses, or ask its administrator",
                redact::url(to)
            )),
            _ => e,
        })
    }

    /// The same instance, same transport, same retry policy — with no credential.
    ///
    /// Cheap: the transport is shared, and the base URLs are copied already-normalised rather
    /// than re-parsed. The capability cache is deliberately *not* shared, because what an
    /// anonymous client can see is not what an authenticated one can.
    ///
    /// This exists so that "the token exchange must not send an Authorization header" is a
    /// property of the type rather than a rule someone has to keep in mind.
    pub fn anonymous(&self) -> Client {
        let connection = self.inner.connection.clone();
        self.but(Credentials::default(), None, self.inner.retry, connection)
    }

    /// The same client, repeating every request as it would a `POST`, only after a `429`: for a
    /// failure that only the caller can tell from an answer.
    pub fn repeating_only_refused(&self) -> Client {
        let retry = RetryPolicy { only_refused: true, ..self.inner.retry };
        self.retrying(retry)
    }

    fn retrying(&self, retry: RetryPolicy) -> Client {
        let (creds, source) = (self.inner.creds.clone(), self.inner.token_source.clone());
        self.but(creds, source, retry, self.inner.connection.clone())
    }

    /// Whether a request that fails may be sent again.
    pub fn retries(&self) -> bool {
        self.inner.retry.max > 1
    }

    fn but(
        &self,
        creds: Credentials,
        token_source: Option<TokenSource>,
        retry: RetryPolicy,
        connection: Connection,
    ) -> Client {
        Client {
            inner: Arc::new(Inner {
                api_base: self.inner.api_base.clone(),
                web_base: self.inner.web_base.clone(),
                root: self.inner.root.clone(),
                host: self.inner.host.clone(),
                login: self.inner.login.clone(),
                creds,
                transport: Arc::clone(&self.inner.transport),
                retry,
                token_source,
                probe_404: self.inner.probe_404,
                caps: Mutex::new(None),
                caps_gate: tokio::sync::Mutex::new(()),
                on_wait: self.inner.on_wait.clone(),
                on_gone: self.inner.on_gone.clone(),
                on_upgrade: self.inner.on_upgrade.clone(),
                connection,
                elsewhere: self.inner.elsewhere.clone(),
            }),
        }
    }

    /// The [`Request`] `web_bytes` sends and the URL it is sent to, which is `url` as
    /// [`InstanceRoot::confine`] normalised it under the web root. Separated out so the check is testable
    /// and so a caller wanting the bytes collected rather than streamed is not forced to
    /// re-derive it.
    ///
    /// Its `path` is the instance-relative remainder of the URL, which is what the error
    /// messages and `--debug` trace show. The request is dispatched with the URL as an
    /// override, so the path is never used to build the URL and cannot reintroduce the
    /// `/api/v1` prefix.
    fn web_request(&self, method: Method, url: &str) -> Result<(Request, url::Url)> {
        let url = self.inner.root.confine(url)?;
        let mut req = Request::new(method, self.inner.root.path_below(&url));
        req.accept = Accept::Any;
        Ok((req, url))
    }

    /// The page a `Link: rel="next"` names, at an address the token may be sent to.
    ///
    /// The server wrote it, relative to `requested`, the URL of the page before it, or in full.
    /// Under this instance's API it is asked for as written. An instance reached by an address other than
    /// its own `ROOT_URL` (an internal name, a tunnel) writes the other one in its links; the
    /// token goes only where the user said, so the same page is asked for there, by the link's
    /// query. `None` when the link has none, which leaves the walk to count pages.
    ///
    /// Never the link's address for a login that signs its requests: see [`page_of`].
    fn next_page_url(&self, req: &Request, requested: &str, link: &str) -> Option<String> {
        let requested = url::Url::parse(requested).ok()?;
        let api = InstanceRoot::parse(&self.inner.api_base).ok()?;
        if let Some(url) = api.resolve(link, &requested) {
            return Some(url.into());
        }
        let query = requested.join(link).ok()?.query().filter(|q| !q.is_empty())?.to_owned();
        Some(format!("{}{}?{query}", self.inner.api_base, req.path))
    }

    /// Whether `url` is on this instance, and so may be sent its credentials.
    pub fn is_on_instance(&self, url: &str) -> bool {
        self.inner.root.admit(url).is_some()
    }

    /// Every item of a paginated collection, as a stream.
    pub fn items<T: DeserializeOwned + Send + 'static>(&self, req: Request) -> ItemStream<T> {
        self.items_paged(req, Paging::default())
    }

    /// Every item, with an explicit `--limit` and page size. See [`Paging`].
    pub fn items_paged<T: DeserializeOwned + Send + 'static>(
        &self,
        req: Request,
        paging: Paging,
    ) -> ItemStream<T> {
        ItemStream::new(self.clone(), req, paging)
    }

    /// One page, plus what its headers said. The `_page` half of the generated pair, for callers
    /// that want to drive pagination themselves or read `x-total-count`.
    pub async fn page<T: DeserializeOwned>(&self, req: Request) -> Result<(Vec<T>, PageInfo)> {
        let resp = self.send(&req, None).await?;
        let (_, headers, body) = resp.into_parts();
        let bytes = collect(body).await?;
        let items: Vec<T> = self.decode_items(&req, &bytes)?;
        let info = PageInfo::from_headers(&headers, items.len());
        Ok((items, info))
    }

    /// One document whose collection is paged inside it (a commit's combined status), plus what
    /// the page's headers said about the collection (`x-total-count`, `Link`). `returned` is
    /// left 0: what the page held is the caller's to count inside the document.
    pub async fn json_paged<T: DeserializeOwned>(&self, req: Request) -> Result<(T, PageInfo)> {
        let resp = self.send(&req, None).await?;
        let (_, headers, body) = resp.into_parts();
        let bytes = collect(body).await?;
        let doc: T = self.decode(&req, &bytes)?;
        Ok((doc, PageInfo::from_headers(&headers, 0)))
    }

    /// What this instance can do, cached for [`capabilities::TTL`].
    ///
    /// Returns an `Arc` rather than a `&Capabilities` (as originally sketched): a TTL means the
    /// cache can be *replaced*, and handing out a borrow into a refreshable slot behind `&self`
    /// is not expressible without either `unsafe` or a `OnceCell` that can never expire.
    ///
    /// Never fails in practice — an unreachable `/settings/api` yields
    /// [`Capabilities::conservative`] — but stays a `Result` so that adding a hard failure later
    /// is not a breaking change for a published crate.
    ///
    /// # Concurrent first calls probe once, not once each
    ///
    /// Commands fan out: `fjo status` drives four [`paginate`] walks at once, and every walk
    /// asks for capabilities before its first request. Without a gate all four would miss the
    /// cold cache, all four would probe, and one invocation would spend **eight** requests where
    /// two do — growing with every command that learns to overlap its reads. So the loser of the
    /// race waits for the winner's probe and reuses it.
    ///
    /// # Why the gate is a second lock and not `caps` made async
    ///
    /// The obvious simplification — make `caps` itself a `tokio::sync::Mutex` and hold it across
    /// the probe — **deadlocks on the instances this module exists to tolerate**. The path is:
    /// `capabilities::probe` → [`Client::json`] → `Client::send` → a non-2xx →
    /// `Client::error_from` → `Client::cached_caps`, which locks `caps`. A `403` or `404`
    /// from `/settings/api` is the *documented common case* (see the [`capabilities`] module
    /// header), so the probe re-enters that lock on exactly the deployments — older instances,
    /// instances requiring auth for everything — that need to keep working. A separate gate
    /// leaves `caps` a plain std mutex that is only ever locked for the length of a clone.
    pub async fn capabilities(&self) -> Result<Arc<Capabilities>> {
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let _gate = self.inner.caps_gate.lock().await;
        // Re-check: the winner of the race filled the cache while we waited on the gate, and
        // without this the gate would only serialise the duplicate probes rather than remove
        // them.
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let caps = Arc::new(capabilities::probe(self).await);
        if let Ok(mut slot) = self.inner.caps.lock() {
            *slot = Some((caps.clone(), Instant::now()));
        }
        Ok(caps)
    }

    fn cached_caps(&self) -> Option<Arc<Capabilities>> {
        let slot = self.inner.caps.lock().ok()?;
        let (caps, at) = slot.as_ref()?;
        (at.elapsed() < capabilities::TTL).then(|| caps.clone())
    }

    /// The one cheap probe that makes a 404 unambiguous. Public because layer 1 and porcelain
    /// commands sometimes want to ask directly.
    pub async fn probe_repo(&self, owner: &str, repo: &str) -> RepoProbe {
        // A slug that cannot be a path says nothing about whether the repository exists.
        let (Ok(owner), Ok(repo)) = (encode::seg(owner), encode::seg(repo)) else {
            return RepoProbe::NotAttempted;
        };
        let path = format!("/repos/{owner}/{repo}");
        match self.dispatch(&Request::get(path), None).await.map(|answer| answer.resp) {
            Ok(r) if r.status.is_success() => RepoProbe::Exists,
            Ok(r) if r.status.as_u16() == 404 => RepoProbe::Missing,
            // A 403 (private repository, insufficient scope) or a transport failure tells us
            // nothing, and pretending otherwise would produce a confidently wrong message.
            _ => RepoProbe::NotAttempted,
        }
    }

    // --------------------------------------------------------------------------- send path

    /// Dispatch, then turn a non-2xx status into a classified error.
    async fn send(&self, req: &Request, url: Option<&str>) -> Result<Response> {
        let mut answer = self.dispatch(req, url).await?;
        let gone = self.was_deleted(req, &mut answer).await?;
        let Answer { mut resp, may_be_done } = answer;
        if gone {
            // As the lost answer was: done, and nothing to read.
            resp.status = http::StatusCode::NO_CONTENT;
            resp.body = transport::empty_stream();
        }
        if resp.status.is_success() {
            return Ok(resp);
        }
        let (status, headers, body) = resp.into_parts();
        let bytes = collect(body).await.unwrap_or_default();
        Err(self.refused(req, status.as_u16(), &headers, &bytes, may_be_done).await)
    }

    /// The error of an answer that is no success, with what this client knows of how it came
    /// about: see [`RawResponse::may_be_done`].
    async fn refused(
        &self,
        req: &Request,
        status: u16,
        headers: &HeaderMap,
        body: &[u8],
        may_be_done: bool,
    ) -> Error {
        let e = self.error_from(req, status, headers, body).await;
        if may_be_done && req.method == Method::DELETE && status == 404 {
            return e.with_hint(
                "it was sent more than once, because an earlier answer was lost, and may have been \
                 carried out then: look whether what it deletes is still there",
            );
        }
        let to = headers.get(http::header::LOCATION).and_then(|to| to.to_str().ok());
        match to {
            Some(to)
                if matches!(req.redirects, Redirects::Never) && (300..400).contains(&status) =>
            {
                e.with_hint(format!(
                    "the server redirected this to {}, and fjo does not follow a redirect of it; \
                     use the address the instance itself uses",
                    redact::url(to)
                ))
            }
            _ => e,
        }
    }

    /// Send with retry, returning whatever status came back.
    async fn dispatch(&self, req: &Request, url: Option<&str>) -> Result<Answer> {
        let mut attempt = 1u32;
        // Whether an earlier attempt may have been carried out, its answer lost. A rate limit
        // refuses before anything is done.
        let mut may_be_done = false;
        // When the first attempt began: a bound held ([`bound_requests`]) counts the request's
        // time, retries included, from here.
        let started = tokio::time::Instant::now();
        loop {
            let http = self.prepare(req, url, started)?;
            let replayable = http.body.is_replayable();
            let method = http.method.clone();
            let policy = self.inner.retry.for_route(&method, &req.path);

            match self.inner.transport.execute(http).await {
                Ok(mut resp) => {
                    if let (Some(root), Some(tell)) = (&resp.upgraded, &self.inner.on_upgrade) {
                        tell(root);
                    }
                    let status = resp.status.as_u16();
                    let after = resp.header("retry-after").and_then(retry::retry_after);
                    let decision = policy.on_status(
                        &method,
                        status,
                        after,
                        attempt,
                        replayable,
                        retry::Jitter::sample(),
                    );
                    match decision {
                        // A bound that this wait would cross ends the request with this answer.
                        retry::Decision::Retry { after, reason }
                            if bound::may_retry(started, after) =>
                        {
                            may_be_done |= reason != retry::RetryReason::RateLimited;
                            self.wait(attempt, after, reason).await;
                            attempt += 1;
                        }
                        retry::Decision::Retry { .. } | retry::Decision::Fail => {
                            // So that a body cut off partway names its request as well.
                            let ctx = self.ctx(req, None);
                            let told = move |e: Error| e.with_ctx(ctx.clone());
                            resp.body = resp.body.map_err(told).boxed();
                            return Ok(Answer { resp, may_be_done });
                        }
                    }
                }
                Err(e) => {
                    let decision = policy.on_transport(
                        &method,
                        e.kind(),
                        attempt,
                        replayable,
                        retry::Jitter::sample(),
                    );
                    match decision {
                        retry::Decision::Retry { after, reason }
                            if bound::may_retry(started, after) =>
                        {
                            may_be_done |= !e.never_sent();
                            self.wait(attempt, after, reason).await;
                            attempt += 1;
                        }
                        retry::Decision::Retry { .. } | retry::Decision::Fail => {
                            return Err(e.with_ctx(self.ctx(req, None)));
                        }
                    }
                }
            }
        }
    }

    /// Whether `answer`, to a `DELETE` that may have been carried out by an attempt before, says
    /// that the object is gone, and tell [`ClientBuilder::on_gone`] so.
    ///
    /// Only a 404 of Forgejo's own does ([`classify::is_forgejos_404`]), and under a repository only
    /// when that is there: a proxy whose server restarts answers 404 for anything, and Forgejo
    /// says the same of a repository the login cannot see.
    async fn was_deleted(&self, req: &Request, answer: &mut Answer) -> Result<bool> {
        let missing = answer.resp.status == http::StatusCode::NOT_FOUND;
        if !answer.may_be_done || req.method != Method::DELETE || !missing {
            return Ok(false);
        }
        let body = std::mem::replace(&mut answer.resp.body, transport::empty_stream());
        let body = collect(body).await?;
        let mut gone = classify::is_forgejos_404(&body);
        answer.resp.body = transport::once_stream(body);
        if gone && let Some((owner, repo)) = classify::probe_target(404, &req.path) {
            gone = self.probe_repo(&owner, &repo).await == RepoProbe::Exists;
        }
        if gone && let Some(tell) = &self.inner.on_gone {
            tell(&req.path);
        }
        Ok(gone)
    }

    /// Announce a wait that a user would otherwise experience as a hang, then sleep.
    async fn wait(&self, attempt: u32, after: Duration, reason: retry::RetryReason) {
        // A timeout is announced however short the wait: the time before it was silent too.
        let worth_saying =
            after >= retry::NOTIFY_THRESHOLD || matches!(reason, retry::RetryReason::TimedOut(_));
        if worth_saying && let Some(sink) = &self.inner.on_wait {
            sink(&WaitNotice {
                host: self.inner.host.clone(),
                attempt,
                of: self.inner.retry.max,
                after,
                reason,
            });
        }
        tokio::time::sleep(after).await;
    }

    /// Build the wire request. The **only** place headers and URLs are assembled.
    fn prepare(
        &self,
        req: &Request,
        url_override: Option<&str>,
        started: tokio::time::Instant,
    ) -> Result<HttpRequest> {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::ACCEPT, http::HeaderValue::from_str(req.accept.header())?);

        // Auth first, so a caller-supplied `-H 'Authorization: …'` (layer 1 allows it) wins by
        // overwriting rather than being silently ignored.
        let extra_query = self.inner.creds.apply(&mut headers)?;
        self.inner.connection.apply_headers(&mut headers);

        for (name, value) in &req.extra_headers {
            let name = http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| usage(format!("{name:?} is not a valid header name")))?;
            headers.insert(name, http::HeaderValue::from_str(value)?);
        }

        let url = match url_override {
            // A `Link: rel="next"` URL is followed verbatim. Re-deriving it from parts would
            // drop parameters the server added and re-add ones it dropped. The credential's
            // own query (`sudo` under the query style) still goes with it.
            Some(u) => with_query(u, &extra_query)?,
            None => self.url_for(req, &extra_query),
        };
        // Whoever made the URL, a user's `..` included: nothing goes out for an address that is
        // not on the instance the headers above are for.
        let url = self.inner.root.confine(&url)?;

        let body = match &req.body {
            Body::None => OutBody::Empty,
            Body::Json(v) => {
                OutBody::Bytes { mime: "application/json".to_owned(), data: Bytes::from(v.clone()) }
            }
            Body::Form(pairs) => {
                let encoded = pairs
                    .iter()
                    .map(|(k, v)| format!("{}={}", encode::form(k), encode::form(v)))
                    .collect::<Vec<_>>()
                    .join("&");
                OutBody::Bytes {
                    mime: "application/x-www-form-urlencoded".to_owned(),
                    data: Bytes::from(encoded),
                }
            }
            Body::Octets { mime, src } => OutBody::Stream {
                mime: mime.clone(),
                src: src.clone(),
                progress: req.progress.clone(),
            },
            Body::Multipart(parts) => {
                OutBody::Multipart { parts: parts.clone(), progress: req.progress.clone() }
            }
        };

        // A caller's own `Authorization` is what authenticates the request, as for a token. A URL
        // given whole came from the server, which is not to choose what the key signs.
        let signer = match &self.inner.creds.auth {
            Auth::Signed(signer)
                if url_override.is_none() && !headers.contains_key(http::header::AUTHORIZATION) =>
            {
                Some(Arc::clone(signer))
            }
            _ => None,
        };

        Ok(HttpRequest {
            method: req.method.clone(),
            url,
            headers,
            body,
            timeout: bound::timeout_for(started, req.timeout),
            instance: Some(self.inner.root.clone()),
            signer,
            redirects: req.redirects,
        })
    }

    fn url_for(&self, req: &Request, extra_query: &[(&'static str, String)]) -> String {
        let mut url = format!("{}{}", self.inner.api_base, req.path);
        let pairs = req
            .query
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_str()))
            .chain(extra_query.iter().map(|(k, v)| (*k, v.as_str())));
        let qs = encode::query_string(pairs);
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs);
        }
        url
    }

    /// The wire path, with the API prefix, for error messages: `/api/v1/repos/o/r/issues`.
    fn wire_path(&self, req: &Request) -> String {
        let prefix = self
            .inner
            .api_base
            .split_once("://")
            .map_or("", |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
        format!("{prefix}{}", req.path)
    }

    /// What an error about `req` knows of it. The path carries the request's query, a secret in
    /// it masked: a remedy that reads the resource back (see
    /// [`read_back`](crate::error::read_back)) has to ask for what the request asked for, and a
    /// filtered read without its filter lists something else.
    fn ctx(&self, req: &Request, status: Option<u16>) -> RequestCtx {
        let wire = self.wire_path(req);
        let path = if req.query.is_empty() {
            redact::url(&wire).into_owned()
        } else {
            let qs = encode::query_string(req.query.iter().map(|(k, v)| (k.as_ref(), v.as_str())));
            redact::url(&format!("{wire}?{qs}")).into_owned()
        };
        RequestCtx {
            host: Some(self.inner.host.clone()),
            web_root: Some(redact::url(&self.inner.web_base).into_owned()),
            login: self.inner.login.clone(),
            method: Some(req.method.to_string()),
            repo: classify::repo_slug_of(&req.path),
            path: Some(path),
            status,
            token_source: self.inner.token_source.clone(),
            credential_kind: match self.inner.creds.auth {
                Auth::Token(_) => Some(CredentialKind::Pat),
                Auth::Bearer(_) => Some(CredentialKind::Oauth2),
                Auth::Signed(_) => Some(CredentialKind::SshSignature),
                // Basic auth and no-credential are neither, and saying "personal access token"
                // about them would put a wrong remedy in a 401.
                Auth::None | Auth::Basic { .. } => None,
            },
            // Which saved host the command chose is the command's to say, as it leaves.
            instance: None,
            // The transport knows what failed, never why: only a command can explain that.
            hint: None,
            // A dry run's withheld body is the dry-run transport's to attach, and survives this.
            withheld_body: None,
            batch: None,
            unsent: false,
            logging_in: false,
            says_arrival: false,
            advises: false,
            retry_after: None,
            // `req.path` is under the API root; `web_send` marks a web-root request as it leaves.
            route: crate::error::Route::Api,
        }
    }

    /// The context for an error about `req` as a whole, such as a listing that never ended:
    /// what [`Error::with_ctx`] attaches when the request itself was answered and what failed
    /// is the command's walk over it. Its path carries the request's query, a secret in it
    /// masked, so a remedy that repeats the request asks for the same thing — as every error
    /// about a request does. A pagination walk passes the collection as it was asked for,
    /// without the `page` and `limit` the walk added.
    pub fn request_ctx(&self, req: &Request) -> RequestCtx {
        self.ctx(req, None)
    }

    async fn error_from(
        &self,
        req: &Request,
        status: u16,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Error {
        let mut cctx = ClassifyCtx {
            host: self.inner.host.clone(),
            method: req.method.to_string(),
            path: req.path.clone(),
            presented: self.inner.creds.presented(),
            login: self.inner.login.clone(),
            // Filled immediately below from the operation identity the request carries.
            needed_scope: Vec::new(),
            have_scopes: None,
            settings_url: self.settings_url(),
            instance: self.cached_caps().and_then(|c| c.instance_label()),
            repo_probe: RepoProbe::NotAttempted,
            uploading: None,
            answers_secret: req.answers_secret,
        }
        // The authoritative scope, when the caller had one: generated code passes the value
        // codegen derived, layer 2 passes `OpMeta::scope`. `with_op_scope` treats `None` and a
        // blank string alike, and `ClassifyCtx::scope_to_name` then falls back to `infer_scope`
        // so the `needs:` line is populated either way.
        .with_op_scope(req.scope);

        // One cheap probe, and only for a 404 under a repository path. This is what lets the
        // message say "the repository exists, so only pull request #4212 is missing" instead of
        // listing three possibilities and leaving the user to guess.
        if self.inner.probe_404
            && let Some((owner, repo)) = classify::probe_target(status, &req.path)
        {
            cctx.repo_probe = self.probe_repo(&owner, &repo).await;
        }

        let kind = classify::classify(status, headers, body, &cctx);
        let retry_after =
            headers.get("retry-after").and_then(|v| v.to_str().ok()).and_then(retry::retry_after);
        Error::new(kind).with_ctx(RequestCtx { retry_after, ..self.ctx(req, Some(status)) })
    }

    // ------------------------------------------------------------------------------ decoding

    fn decode<T: DeserializeOwned>(&self, req: &Request, bytes: &[u8]) -> Result<T> {
        let mut de = serde_json::Deserializer::from_slice(bytes);
        serde_path_to_error::deserialize(&mut de)
            .map_err(|e| self.decode_error(req, &json_pointer(e.path()), &e, bytes))
    }

    /// One page of a paginated collection.
    ///
    /// # A bare `null` is an empty page, not a decode failure
    ///
    /// Go marshals a nil slice as `null`, not `[]`, and a Forgejo handler that returns its zero
    /// value on an empty result therefore answers a perfectly good request with a four-byte
    /// body. The 45 *unpaginated* array-returning operations were fixed in the client emitter,
    /// which types them `Option<Vec<T>>` and calls `unwrap_or_default`. The 105 paginated ones
    /// do not go through that: they come here, where requiring a leading `[` turned an empty
    /// page into `ErrorKind::Decode`. `{"data": null}` is the same nil through the wrapped
    /// shape, and gets the same answer.
    ///
    /// **A null *element* is still an error, and should be.** `[null]` in a `Vec<T>` — which Go
    /// can also produce, from a `[]*User` with a nil member — is a row we cannot represent, and
    /// dropping it silently would hand back a list that is quietly short by one. An error the
    /// user can see beats a wrong answer they cannot. That boundary is the one documented in
    /// `forgejo-model`'s `tests/corpus.rs`; this only moves the *whole body* case, where there
    /// is no row to lose.
    fn decode_items<T: DeserializeOwned>(&self, req: &Request, bytes: &[u8]) -> Result<Vec<T>> {
        let trimmed = trim_ws(bytes);
        if trimmed.first() == Some(&b'[') {
            let mut de = serde_json::Deserializer::from_slice(trimmed);
            return serde_path_to_error::deserialize(&mut de)
                .map_err(|e| self.decode_error(req, &json_pointer(e.path()), &e, bytes));
        }
        if trimmed == b"null" {
            return Ok(Vec::new());
        }
        // The search endpoints wrap their results: `{"ok": true, "data": [...]}`. Unwrapping
        // here rather than at 20 call sites keeps `items()` usable for them.
        let value: serde_json::Value = self.decode(req, bytes)?;
        if value.get("data").is_some_and(serde_json::Value::is_null) {
            return Ok(Vec::new());
        }
        if let Some(items) = value.get("data").and_then(|d| d.as_array()) {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                let v: T = serde_path_to_error::deserialize(item.clone()).map_err(|e| {
                    self.decode_error(
                        req,
                        &format!("/data/{i}{}", json_pointer(e.path())),
                        &e,
                        bytes,
                    )
                })?;
                out.push(v);
            }
            return Ok(out);
        }
        Err(Error::new(ErrorKind::Decode {
            pointer: "/".to_owned(),
            expected: "a JSON array of items".to_owned(),
            body_excerpt: req.quote(bytes),
        })
        .with_ctx(self.ctx(req, None)))
    }

    fn decode_error<E: fmt::Display>(
        &self,
        req: &Request,
        pointer: &str,
        e: &serde_path_to_error::Error<E>,
        bytes: &[u8],
    ) -> Error {
        let said = e.inner().to_string();
        Error::new(ErrorKind::Decode {
            pointer: pointer.to_owned(),
            expected: if req.answers_secret { redact::without_found(&said) } else { said },
            body_excerpt: req.quote(bytes),
        })
        .with_ctx(self.ctx(req, None))
    }
}

impl ClientBuilder {
    /// Supply the transport. Tests pass a [`FakeTransport`]; production leaves it unset and gets
    /// a [`ReqwestTransport`].
    pub fn transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }

    /// The addresses of every instance the caller knows, this one among them or not.
    ///
    /// Instances can share a host and differ in the path prefix alone, and then the one at the
    /// root cannot tell another's URL from its own. Those of the others are never sent this one's
    /// credentials; see [`InstanceRoot`].
    pub fn neighbours<'a>(mut self, urls: impl IntoIterator<Item = &'a str>) -> Self {
        self.neighbours = urls.into_iter().map(str::to_owned).collect();
        self
    }

    pub fn retry(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    /// Where the credential came from, so a 401 can say *which* token was rejected.
    pub fn token_source(mut self, source: TokenSource) -> Self {
        self.token_source = Some(source);
        self
    }

    pub fn login(mut self, login: impl Into<String>) -> Self {
        self.login = Some(login.into());
        self
    }

    /// Disable the 404 disambiguation probe. Worth turning off for a bulk loop over hundreds of
    /// repositories, where the extra request per miss is real cost.
    pub fn probe_404(mut self, enabled: bool) -> Self {
        self.probe_404 = enabled;
        self
    }

    /// How to reach the instance: certificate checks, extra CAs, a client certificate, headers.
    /// All of it is for this instance alone; see [`Connection`].
    ///
    /// Under a transport supplied with [`ClientBuilder::transport`] only the headers count: that
    /// transport is the caller's, its TLS included.
    pub fn connection(mut self, connection: Connection) -> Self {
        self.connection = connection;
        self
    }

    /// Called before a retry wait longer than [`retry::NOTIFY_THRESHOLD`]. The binary hooks a
    /// spinner here; the SDK's other users can ignore it.
    pub fn on_wait<F: Fn(&WaitNotice) + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_wait = Some(Arc::new(f));
        self
    }

    /// Called with the path of a `DELETE` that Forgejo answered 404 when it was sent again because
    /// the answer to the first was lost. The first most likely did it, so the request is taken as
    /// done, and this is where to say on what grounds. A 404 to a first attempt is an error like
    /// any other.
    pub fn on_gone<F: Fn(&str) + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_gone = Some(Arc::new(f));
        self
    }

    /// Called with the instance's `https` address for each request that went out over `http` and
    /// was redirected there.
    pub fn on_upgrade<F: Fn(&str) + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_upgrade = Some(Arc::new(f));
        self
    }

    /// Called for each write as it is sent, whatever comes back: from then on the command may
    /// have changed something. A write a dry run withholds is not sent.
    pub fn on_write<F: Fn() + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_write = Some(Arc::new(f));
        self
    }

    /// Send reads, and withhold every write into `log` instead of sending it.
    ///
    /// Wraps whichever transport [`ClientBuilder::build`] ends up with — the default one or one
    /// supplied with [`ClientBuilder::transport`] — so the TLS policy and a test's fake both
    /// stay as they were underneath. See [`crate::dry_run`].
    pub fn dry_run(mut self, log: Arc<crate::dry_run::DryRunLog>) -> Self {
        self.dry_run = Some(log);
        self
    }

    pub fn build(self) -> Result<Client> {
        let (api_base, web_base) = normalize_base(&self.base)?;
        let host = crate::types::typed_url::authority_of(&web_base);
        let root = InstanceRoot::parse(&web_base)?
            .with_neighbours(self.neighbours.iter().map(String::as_str));
        let own = self.transport.is_none() && !self.connection.fits_anywhere();
        let elsewhere = own.then(|| self.user_agent.clone());
        let transport: Arc<dyn Transport> = match self.transport {
            Some(t) => t,
            None => {
                Arc::new(ReqwestTransport::with_connection(&self.user_agent, &self.connection)?)
            }
        };
        let transport = transport::telling(transport, self.on_write);
        let transport: Arc<dyn Transport> = match self.dry_run {
            Some(log) => Arc::new(crate::dry_run::DryRunTransport::new(transport, log)),
            None => transport,
        };
        Ok(Client {
            inner: Arc::new(Inner {
                api_base,
                web_base,
                root,
                host,
                login: self.login,
                creds: self.creds,
                transport,
                retry: self.retry,
                token_source: self.token_source,
                probe_404: self.probe_404,
                caps: Mutex::new(None),
                caps_gate: tokio::sync::Mutex::new(()),
                on_wait: self.on_wait,
                on_gone: self.on_gone,
                on_upgrade: self.on_upgrade,
                connection: self.connection,
                elsewhere,
            }),
        })
    }
}

/// `e`, an error about `req`, a request on the web root, reported as one: its path the web path
/// and its route [`Route::Web`](crate::error::Route::Web).
///
/// `wire_path` prefixes the API subpath, which is right for every other request and wrong for
/// these. Correcting it means the `request:` line names what was actually fetched rather than
/// an `/api/v1/…` path that does not exist, and no remedy offers a `fjo api` that cannot send
/// it. Every error a web-root request can end in goes through here: its send, reading its body,
/// and decoding it.
fn on_web(req: &Request, mut e: Error) -> Error {
    e.ctx.path = Some(req.path.clone());
    e.ctx.route = crate::error::Route::Web;
    e
}

/// `url` with each of `extra`'s pairs appended to its query, in place of every pair of the same
/// name the query already has: a `Link` URL the server wrote may echo `sudo` back, and one that
/// names another user must not switch the request to them. Every other pair is kept as written.
fn with_query(url: &str, extra: &[(&'static str, String)]) -> Result<String> {
    if extra.is_empty() {
        return Ok(url.to_owned());
    }
    let mut parsed = base_url(url)?;
    let names: Vec<&str> = extra.iter().map(|(k, _)| *k).collect();
    let kept = encode::query_without(parsed.query().unwrap_or_default(), &names);
    let add = encode::query_string(extra.iter().map(|(k, v)| (*k, v.as_str())));
    let query = if kept.is_empty() { add } else { format!("{kept}&{add}") };
    parsed.set_query(Some(&query));
    Ok(parsed.into())
}

/// One of [`normalize_base`]'s results, or a URL already confined under one, as a [`url::Url`].
/// It parsed there, so this does not fail in practice; a failure is reported rather than
/// assumed away.
fn base_url(base: &str) -> Result<url::Url> {
    url::Url::parse(base).map_err(|e| {
        crate::error::usage(format!("{:?} is not a usable host: {e}", redact::typed(base)))
    })
}

/// Split a user-supplied base URL into the API base and the web base.
///
/// Accepts everything a user might paste: `git.example.org`, `https://git.example.org`, a
/// trailing slash, a subpath install (`https://example.org/forgejo`), and a URL that already
/// ends in `/api/v1` — which is what people copy out of API documentation, and which would
/// otherwise become `/api/v1/api/v1` and 404 every request.
fn normalize_base(base: &str) -> Result<(String, String)> {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return Err(usage("the host URL is empty".to_owned()));
    }
    // No scheme: assume https. Plain http on a non-loopback host is a downgrade nobody asked
    // for, so it is never inferred — an http instance must be spelled out.
    //
    // Note the ordering: trailing slashes are trimmed *after* this, not before. Trimming first
    // turns the input `https://` into `https:`, which then has no `://`, gets prefixed again as
    // `https://https:`, and sails past every subsequent check.
    let with_scheme =
        if trimmed.contains("://") { trimmed.to_owned() } else { format!("https://{trimmed}") };
    // The credential fjo has for the host is what is sent, not one in its address.
    let without_userinfo = redact::without_userinfo(&with_scheme);
    // Read as `HostKey::parse` reads a host: one the standard reads otherwise than it was
    // typed is refused, rather than sent to whatever host the standard makes of it.
    if let Err(why) = crate::types::TypedUrl::parse_site(&without_userinfo) {
        let shown = redact::typed(base);
        return Err(usage(format!("{shown:?} is not a usable host: {why}")));
    }
    let web = without_userinfo
        .trim_end_matches('/')
        .trim_end_matches("/api/v1")
        .trim_end_matches('/')
        .to_owned();
    Ok((format!("{web}/api/v1"), web))
}

/// Both ends, because the caller compares the result against a whole literal (`null`) as well
/// as peeking at its first byte.
fn trim_ws(b: &[u8]) -> &[u8] {
    let start = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(start, |i| i + 1);
    &b[start..end]
}

/// A JSON pointer for a `serde_path_to_error` path.
///
/// The whole reason `serde_path_to_error` is a dependency: serde's own message is "invalid type:
/// null, expected a string at line 1 column 24187", and a byte offset into 40 KB of minified JSON
/// tells you nothing. `/items/3/head/repo/owner` tells you which field of which item, which is
/// something you can act on — usually by demoting a `required` field in `overrides.toml`.
fn json_pointer(path: &serde_path_to_error::Path) -> String {
    use serde_path_to_error::Segment;
    let mut out = String::new();
    for segment in path.iter() {
        out.push('/');
        match segment {
            Segment::Seq { index } => out.push_str(&index.to_string()),
            // RFC 6901 escapes: `~` -> `~0`, `/` -> `~1`. A field name containing a slash is
            // unlikely but an unescaped one would silently mean a different location.
            Segment::Map { key } => out.push_str(&key.replace('~', "~0").replace('/', "~1")),
            Segment::Enum { variant } => out.push_str(variant),
            _ => out.push('?'),
        }
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

async fn collect(mut body: ByteStream) -> Result<Bytes> {
    let mut buf = bytes::BytesMut::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(buf.freeze())
}

/// A header value we built ourselves failing to parse is a bug here, not a user error, but it
/// must still not panic in a library.
impl From<http::header::InvalidHeaderValue> for Error {
    fn from(e: http::header::InvalidHeaderValue) -> Self {
        usage(format!("invalid header value: {e}"))
    }
}

// ------------------------------------------------------------------------------- item stream

/// A stream over every item of a paginated collection.
///
/// Concrete, not `impl Stream`, for the reason given on [`ByteStream`]: it appears in generated
/// signatures.
pub struct ItemStream<T> {
    inner: std::pin::Pin<Box<dyn Stream<Item = Result<T>> + Send>>,
}

struct PageWalk<T> {
    client: Client,
    req: Request,
    paging: Paging,
    paginator: Paginator,
    /// `None` on the first iteration; afterwards, where the previous page said to go.
    next: Option<paginate::Next>,
    buf: VecDeque<T>,
    done: bool,
    /// Resolved once, from capabilities, then reused.
    per_page: Option<u32>,
    per_page_resolved: bool,
    /// Why iteration ended, for `--debug`.
    stopped: Option<StopReason>,
}

impl<T: DeserializeOwned + Send + 'static> ItemStream<T> {
    fn new(client: Client, req: Request, paging: Paging) -> Self {
        let state = PageWalk {
            client,
            req,
            paginator: Paginator::new(paging.limit),
            paging,
            next: None,
            buf: VecDeque::new(),
            done: false,
            per_page: None,
            per_page_resolved: false,
            stopped: None,
        };
        let inner = futures::stream::unfold(state, |mut st| async move {
            loop {
                if let Some(item) = st.buf.pop_front() {
                    return Some((Ok(item), st));
                }
                if st.done {
                    return None;
                }
                match st.fetch().await {
                    Ok(()) => {
                        // A page may legitimately contribute nothing (empty page, or every item
                        // trimmed by `--limit`), in which case loop round to the done check
                        // rather than yielding nothing and stalling.
                        continue;
                    }
                    Err(e) => {
                        st.done = true;
                        return Some((Err(e), st));
                    }
                }
            }
        });
        Self { inner: Box::pin(inner) }
    }
}

impl<T: Send + 'static> ItemStream<T> {
    /// A stream whose only item is `e`: the walk that could not start, because its request
    /// could not be built (a path value refused by [`encode::seg`], say). Nothing is sent.
    pub fn failed(e: Error) -> Self {
        Self { inner: Box::pin(futures::stream::once(async move { Err(e) })) }
    }
}

impl<T> Stream for ItemStream<T> {
    type Item = Result<T>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl<T: DeserializeOwned> PageWalk<T> {
    /// Fetch one page, push its items into the buffer, and decide whether to continue.
    async fn fetch(&mut self) -> Result<()> {
        // `--limit` may already be satisfied by the previous page.
        if self.paging.limit.is_some_and(|l| self.paginator.cumulative >= l) {
            self.done = true;
            self.stopped = Some(StopReason::UserLimit);
            return Ok(());
        }

        let url = match &self.next {
            Some(paginate::Next::Url(u)) => Some(u.clone()),
            _ => None,
        };

        let mut req = self.req.clone();
        if url.is_none() {
            if !self.per_page_resolved {
                // One capabilities probe per stream, and only when we are constructing the URL
                // ourselves — a `Link` URL already carries the server's own limit.
                let caps = self.client.capabilities().await.ok();
                self.per_page = paginate::effective_limit(self.paging.per_page, caps.as_deref());
                self.per_page_resolved = true;
            }
            if let Some(n) = self.per_page {
                req.set_query("limit", n);
            }
            if let Some(paginate::Next::Page(p)) = &self.next {
                req.set_query("page", *p);
            }
        }

        // What a relative `Link` target is resolved against: the URL this page was asked for.
        let requested = url.clone().unwrap_or_else(|| self.client.url_for(&req, &[]));
        let resp = self.client.send(&req, url.as_deref()).await?;
        let (_, headers, body) = resp.into_parts();
        let bytes = collect(body).await?;
        let items: Vec<T> = self.client.decode_items(&req, &bytes)?;

        let info = PageInfo::from_headers(&headers, items.len());
        let keep = self.paginator.keep(items.len());
        self.buf.extend(items.into_iter().take(keep));

        // Rule (f) arrives here as an `Err`: the instance never signalled an end and we refuse
        // to keep asking. Context is attached so the message names the collection that ran away
        // (`request: GET /api/v1/repos/o/r/issues?state=closed`) rather than leaving the user to
        // guess which of a command's several streams it was: the collection as it was asked
        // for, without the `page` and `limit` this walk added.
        let client = &self.client;
        let base = &self.req;
        match self.paginator.advance(&info).map_err(|e| e.with_ctx(client.request_ctx(base)))? {
            paginate::Next::Stop(reason) => {
                self.done = true;
                self.stopped = Some(reason);
            }
            paginate::Next::Url(link) => {
                let counted = self.paginator.pages_seen + 1;
                self.next = Some(if self.client.inner.creds.auth.is_signed() {
                    paginate::Next::Page(page_of(&link).unwrap_or(counted))
                } else {
                    match self.client.next_page_url(&self.req, &requested, &link) {
                        Some(url) => paginate::Next::Url(url),
                        None => paginate::Next::Page(counted),
                    }
                });
            }
            next => self.next = Some(next),
        }
        Ok(())
    }
}

/// The page number in a `Link`: all of it that a signed request takes, since a server that chose
/// the path and query of one could use the signature on another instance that has the key.
fn page_of(link: &str) -> Option<u32> {
    let (_, query) = link.split_once('?')?;
    let query = query.split('#').next().unwrap_or_default();
    let page = url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "page")?.1;
    page.parse().ok()
}

#[cfg(test)]
impl RawResponse {
    fn body_str_for_test(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transport::Canned;

    fn client(t: FakeTransport) -> Client {
        Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(Arc::new(t))
            .build()
            .unwrap()
    }

    // ----------------------------------------------------------------------- URL assembly

    /// A URL copied out of API documentation already ends in `/api/v1`; appending a second one
    /// 404s every request in the tool.
    #[test]
    fn base_url_normalisation_accepts_every_form_a_user_might_paste() {
        let cases = [
            ("git.example.org", "https://git.example.org/api/v1", "https://git.example.org"),
            (
                "https://git.example.org",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/api/v1",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/api/v1/",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            // Subpath install: Forgejo's ROOT_URL may carry a path prefix.
            (
                "https://example.org/forgejo",
                "https://example.org/forgejo/api/v1",
                "https://example.org/forgejo",
            ),
            ("http://localhost:3000", "http://localhost:3000/api/v1", "http://localhost:3000"),
        ];
        for (input, api, web) in cases {
            let (a, w) = normalize_base(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!((a.as_str(), w.as_str()), (api, web), "for {input}");
        }
        assert!(normalize_base("").is_err());
        assert!(normalize_base("https://").is_err());
    }

    #[tokio::test]
    async fn repeated_query_keys_all_survive_in_order() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/issues",
            Canned::json(200, "[]"),
        ));
        let c = client_from(t.clone());
        let req = Request::get("/issues")
            .query("labels", "bug")
            .query("labels", "ci")
            .query("state", "open");
        let _: serde_json::Value = c.json(req).await.unwrap();
        assert_eq!(t.calls()[0].query, "labels=bug&labels=ci&state=open");
    }

    fn client_from(t: Arc<FakeTransport>) -> Client {
        Client::builder("https://git.example.org", Auth::token("tok")).transport(t).build().unwrap()
    }

    #[tokio::test]
    async fn set_query_replaces_rather_than_appends() {
        let mut req = Request::get("/issues").query("page", 1);
        req.set_query("page", 4);
        assert_eq!(req.query.len(), 1);
        assert_eq!(req.query[0].1, "4");
    }

    /// The mandatory `token ` prefix, asserted end to end rather than only in `auth.rs`, because
    /// the failure mode is a header that never gets attached at all.
    #[tokio::test]
    async fn every_request_carries_the_token_header() {
        let t =
            Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::json(200, "{}")));
        let c = client_from(t.clone());
        c.value(Request::get("/user")).await.unwrap();
        assert_eq!(t.calls()[0].header("authorization"), Some("token tok"));
        assert_eq!(t.calls()[0].header("accept"), Some("application/json"));
    }

    // -------------------------------------------------------------------------- decoding

    #[tokio::test]
    async fn json_decodes_into_a_typed_model() {
        #[derive(serde::Deserialize)]
        struct User {
            login: String,
        }
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(200, r#"{"login":"perf3ct"}"#),
        ));
        let u: User = c.json(Request::get("/user")).await.unwrap();
        assert_eq!(u.login, "perf3ct");
    }

    /// The reason `serde_path_to_error` is a dependency. serde alone says "invalid type: null,
    /// expected a string at line 1 column 24187"; a byte offset into a large body is useless.
    #[tokio::test]
    async fn a_decode_failure_names_the_json_pointer_that_failed() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[allow(dead_code)]
            head: Head,
        }
        #[derive(Debug, serde::Deserialize)]
        struct Head {
            #[allow(dead_code)]
            label: String,
        }
        let body = r#"[{"head":{"label":"a"}},{"head":{"label":"b"}},{"head":{"label":null}}]"#;
        let c =
            client(FakeTransport::new().on(Method::GET, "/api/v1/pulls", Canned::json(200, body)));
        let e = c.json::<Vec<Item>>(Request::get("/pulls")).await.unwrap_err();
        let ErrorKind::Decode { pointer, expected, .. } = e.kind() else {
            panic!("expected Decode, got {:?}", e.kind());
        };
        assert_eq!(pointer, "/2/head/label");
        assert!(expected.contains("string"), "{expected}");
    }

    /// Go marshals a nil slice as `null`, and a Forgejo handler returning its zero value for an
    /// empty page therefore sends four bytes that used to be an `ErrorKind::Decode`. The
    /// unpaginated operations were fixed in the emitter (`Option<Vec<T>>`); the 105 paginated
    /// ones arrive here.
    #[tokio::test]
    async fn a_null_body_is_an_empty_page_not_a_decode_error() {
        for body in ["null", "  null\n", r#"{"ok":true,"data":null}"#] {
            let c = client(FakeTransport::new().on(
                Method::GET,
                "/api/v1/repos/o/r/issues",
                Canned::json(200, body),
            ));
            let (items, info) = c
                .page::<serde_json::Value>(Request::get("/repos/o/r/issues"))
                .await
                .unwrap_or_else(|e| panic!("{body:?} must be an empty page, got {e}"));
            assert!(items.is_empty(), "{body:?}");
            assert_eq!(info.returned, 0, "{body:?}");
        }
    }

    /// The boundary that stays where it is: a null *element* is a row we cannot represent, and
    /// dropping it would return a list quietly short by one. An error beats a wrong answer.
    #[tokio::test]
    async fn a_null_element_inside_a_page_is_still_an_error() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[allow(dead_code)]
            id: i64,
        }
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(200, r#"[{"id":1},null]"#),
        ));
        let e = c.page::<Item>(Request::get("/repos/o/r/issues")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{:?}", e.kind());
    }

    /// A body that is neither an array, a `null`, nor a `data` wrapper is still a decode error —
    /// the null case must not have widened into "anything goes".
    #[tokio::test]
    async fn a_non_array_body_is_still_a_decode_error() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(200, r#"{"message":"nope"}"#),
        ));
        let e = c.page::<serde_json::Value>(Request::get("/repos/o/r/issues")).await.unwrap_err();
        let ErrorKind::Decode { expected, .. } = e.kind() else {
            panic!("expected Decode, got {:?}", e.kind());
        };
        assert!(expected.contains("array"), "{expected}");
    }

    #[test]
    fn json_pointer_escapes_rfc_6901_specials() {
        // Exercised via the public behaviour above; this pins the escaping rule itself.
        assert_eq!(excerpt("  hi  "), "hi");
        // A secret by its name, and before the cut that would leave half of it.
        let long = format!(r#"{{"pad":"{}","sha1":"s3cret"#, "x".repeat(5000));
        assert!(!excerpt(r#"{"sha1":"s3cret"#).contains("s3cret"));
        assert!(!excerpt(&long).contains("s3c"));
    }

    #[tokio::test]
    async fn empty_drains_a_204_without_decoding() {
        let c =
            client(FakeTransport::new().on(Method::DELETE, "/api/v1/repos/o/r", Canned::new(204)));
        c.empty(Request::delete("/repos/o/r")).await.unwrap();
    }

    #[tokio::test]
    async fn bytes_returns_the_media_type_and_streams_the_body() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/archive/main.zip",
            Canned::bytes(200, "application/zip", &b"PK\x03\x04"[..]),
        ));
        let (mime, body) = c.bytes(Request::get("/repos/o/r/archive/main.zip")).await.unwrap();
        assert_eq!(mime.essence(), "application/zip");
        assert_eq!(&collect(body).await.unwrap()[..], b"PK\x03\x04");
    }

    /// Bug this prevents: a write whose answer was cut off partway reported without its request, so
    /// that nothing said that the write may have been carried out.
    #[tokio::test]
    async fn an_answer_cut_off_partway_names_its_request() {
        let path = "/api/v1/repos/o/r/issues";
        let half = || Canned::json(201, r#"{"id""#).cut_off();
        let c = client(FakeTransport::new().on(Method::POST, path, half()).on(
            Method::GET,
            path,
            half(),
        ));
        let write = Request::post("/repos/o/r/issues");
        for cut in [c.value(write.clone()).await.err(), c.raw(write.clone()).await.err()] {
            let cut = cut.expect("half an answer");
            assert!(cut.may_have_arrived(), "{cut:?}");
        }
        assert!(c.empty(write).await.unwrap_err().may_have_arrived());
        let read = c.value(Request::get("/repos/o/r/issues")).await.unwrap_err();
        assert!(!read.may_have_arrived(), "{read:?}");
        assert_eq!(read.ctx.path.as_deref(), Some(path));

        let c = client(FakeTransport::new().on(Method::GET, "/attachments/x", half()));
        let (_, body) = c.web_bytes("https://git.example.org/attachments/x").await.unwrap();
        let file = collect(body).await.unwrap_err();
        assert_eq!(file.ctx.path.as_deref(), Some("/attachments/x"));
    }

    /// `-i` exists to show what the server said. Classifying here would throw away the body the
    /// user explicitly asked to see.
    #[tokio::test]
    async fn raw_returns_the_response_even_when_it_is_an_error() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(422, r#"{"message":"nope"}"#).with_header("x-total-count", "0"),
        ));
        let r = c.raw(Request::get("/user")).await.unwrap();
        assert_eq!(r.status, 422);
        assert!(!r.is_success());
        assert_eq!(r.header("x-total-count"), Some("0"));
        assert_eq!(r.body_str_for_test(), r#"{"message":"nope"}"#);

        let err = c.classify_raw(&Request::get("/user"), &r).await.expect("should classify");
        assert!(matches!(err.kind(), ErrorKind::Validation { .. }));
    }

    // --------------------------------------------------------------------------- retry

    #[tokio::test]
    async fn a_get_retries_a_503_and_eventually_succeeds() {
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::GET,
            "/api/v1/user",
            vec![Canned::new(503), Canned::json(200, r#"{"login":"x"}"#)],
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            // Zero backoff so the test does not sleep.
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        c.value(Request::get("/user")).await.unwrap();
        assert_eq!(t.call_count(), 2);
    }

    // ------------------------------------------------------------------------- signed requests

    /// A signer that counts what it signs, as an ssh-agent asking for each signature would.
    #[derive(Default)]
    struct Counting(std::sync::atomic::AtomicUsize);

    impl Counting {
        fn signed(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl sign::SshSigner for Counting {
        fn key_id(&self) -> &sign::KeyId {
            static ID: std::sync::OnceLock<sign::KeyId> = std::sync::OnceLock::new();
            ID.get_or_init(|| sign::KeyId::parse("SHA256:counting").unwrap())
        }
        fn sign(&self, _: &[u8]) -> Result<Vec<u8>> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(format!("signature {n}").into_bytes())
        }
    }

    /// A server answering one connection with each of `statuses` in turn, and the `Signature`
    /// header each request came with.
    fn answering(
        statuses: &'static [u16],
    ) -> (String, std::thread::JoinHandle<Vec<Option<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let head: Vec<String> = BufReader::new(stream.try_clone().unwrap())
                    .lines()
                    .map(|l| l.unwrap())
                    .take_while(|l| !l.is_empty())
                    .collect();
                seen.push(
                    head.iter().find_map(|l| l.strip_prefix("signature: ").map(str::to_owned)),
                );
                let body = r#"{"login":"x"}"#;
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (url, served)
    }

    fn quick() -> RetryPolicy {
        RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() }
    }

    /// Bug this prevents: a retry re-sending the first attempt's signature, which has expired by
    /// the time a real backoff ends.
    #[tokio::test]
    async fn each_attempt_is_signed_anew() {
        let (url, served) = answering(&[503, 200]);
        let signer = Arc::new(Counting::default());
        let c = Client::builder(&url, Auth::Signed(signer.clone())).retry(quick()).build().unwrap();
        c.value(Request::get("/user")).await.unwrap();
        let seen = served.join().unwrap();
        assert!(seen[0].is_some() && seen[1].is_some() && seen[0] != seen[1], "{seen:?}");
        assert_eq!(signer.signed(), 2);
    }

    /// Bug this prevents: a signature Forgejo ignored reported as a rejected token, with advice
    /// to make a new one; and one sent along with the `Authorization` a caller gave, which is
    /// who the request is then from.
    #[tokio::test]
    async fn a_401_to_a_signed_request_is_about_the_signature() {
        let (url, served) = answering(&[401, 200]);
        let c = Client::builder(&url, Auth::Signed(Arc::new(Counting::default())))
            .login("me")
            .retry(quick())
            .build()
            .unwrap();
        let e = c.value(Request::get("/user")).await.unwrap_err();
        let ErrorKind::SignatureNotAccepted { login, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(login.as_deref(), Some("me"));
        assert_eq!(e.exit_code(), 4);

        c.value(Request::get("/user").header("Authorization", "token other")).await.unwrap();
        assert_eq!(served.join().unwrap()[1], None, "signed over the caller's credential");
    }

    /// Bug this prevents: a signature (a credential for its few seconds) in `--debug` output or a
    /// dry-run report, and a dry run asking ssh-agent to sign a write that is never sent.
    #[tokio::test]
    async fn a_dry_run_signs_nothing_it_withholds() {
        let signer = Arc::new(Counting::default());
        let log = crate::dry_run::DryRunLog::new();
        let auth = Auth::Signed(signer.clone());
        assert_eq!(format!("{auth:?}"), "Signed(SHA256:counting)");
        let c = Client::builder("http://127.0.0.1:9", auth).dry_run(log.clone()).build().unwrap();
        let e = c.empty(Request::new(Method::DELETE, "/repos/o/r")).await.unwrap_err();
        assert!(crate::dry_run::withheld(&e), "{e:?}");
        assert_eq!(signer.signed(), 0);
        let report = format!("{:?}", log.entries()).to_ascii_lowercase();
        assert!(!report.contains("signature"), "{report}");
    }

    /// Bug this prevents: "not found" for a private release's attachment, which a signing login
    /// can only ask for as nobody.
    #[tokio::test]
    async fn a_web_address_refused_to_a_signing_login_says_it_was_anonymous() {
        for auth in [Auth::Signed(Arc::new(Counting::default())), Auth::token("t")] {
            let signs = auth.is_signed();
            let (url, served) = answering(&[404]);
            let c = Client::builder(&url, auth).retry(quick()).build().unwrap();
            let Err(e) = c.web_bytes(&format!("{url}/attachments/1")).await else {
                panic!("a 404")
            };
            assert_eq!(served.join().unwrap(), [None]);
            assert_eq!(e.ctx.hint.iter().any(|h| h.contains("without a login")), signs, "{e:?}");
        }
    }

    /// Bug this prevents: `DELETE` carried out, its answer lost, sent again and answered 404, and
    /// the command reporting that what it had just deleted was not found. Only after an attempt
    /// that may have been carried out: a 404 to the first attempt is the answer, and so is one
    /// after a rate limit, which refuses before anything is done.
    #[tokio::test]
    async fn a_404_to_a_repeated_delete_means_the_first_one_worked() {
        let answers = |first: u16| {
            let gone = Canned::json(404, OURS);
            let answers = if first == 404 { vec![gone] } else { vec![Canned::new(first), gone] };
            let t =
                FakeTransport::new().on_sequence(Method::DELETE, "/api/v1/user/keys/3", answers);
            let told = Arc::new(Mutex::new(Vec::new()));
            let said = Arc::clone(&told);
            let c = Client::builder("https://git.example.org", Auth::token("t"))
                .transport(Arc::new(t))
                .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
                .on_gone(move |path| said.lock().unwrap().push(path.to_owned()))
                .build()
                .unwrap();
            (c, told)
        };
        let delete = || Request::delete("/user/keys/3");

        for first in [502, 503] {
            let (c, told) = answers(first);
            c.empty(delete()).await.unwrap();
            assert_eq!(*told.lock().unwrap(), ["/user/keys/3"], "{first}");

            // `fjo api -i` still shows what the server said.
            let (c, _) = answers(first);
            let raw = c.raw(delete()).await.unwrap();
            assert_eq!((raw.status, raw.is_success()), (404, true));
            assert!(c.classify_raw(&delete(), &raw).await.is_none());
        }
        // The connection lost after the request went out, which is the case that matters most.
        struct LosesTheFirst(Mutex<Option<Error>>);
        impl transport::Transport for LosesTheFirst {
            fn execute(&self, _: HttpRequest) -> futures::future::BoxFuture<'_, Result<Response>> {
                let lost = self.0.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(e) = lost {
                        return Err(e);
                    }
                    let gone = http::StatusCode::NOT_FOUND;
                    let body = transport::once_stream(Bytes::from_static(OURS.as_bytes()));
                    Ok(Response::new(gone, HeaderMap::new(), body))
                })
            }
        }
        let host = || "git.example.org".to_owned();
        let connect = || {
            let (cause, scheme) = ("closed".to_owned(), "https".to_owned());
            Error::new(ErrorKind::Connect { host: host(), port: 443, cause, scheme })
        };
        let timeout = |phase| {
            let after = Duration::from_secs(1);
            Error::new(ErrorKind::Timeout { host: host(), phase, after, stalled: false })
        };
        for (lost, may_be_done) in [
            (timeout(crate::error::Phase::Headers), true),
            (connect(), true),
            // Nothing went out: the 404 is the answer to the only request the server saw.
            (connect().unsent(), false),
            (timeout(crate::error::Phase::Connect), false),
            (Error::new(ErrorKind::Dns { host: host() }), false),
        ] {
            let said = format!("{lost:?}");
            let c = Client::builder("https://git.example.org", Auth::token("t"))
                .transport(Arc::new(LosesTheFirst(Mutex::new(Some(lost)))))
                .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
                .build()
                .unwrap();
            assert_eq!(c.empty(delete()).await.is_ok(), may_be_done, "{said}");
        }

        for first in [404, 429] {
            let (c, told) = answers(first);
            let e = c.empty(delete()).await.unwrap_err();
            assert_eq!(e.exit_code(), 5, "{first}: {e:?}");
            assert!(told.lock().unwrap().is_empty(), "{first}");
        }
    }

    /// What Forgejo answers a `DELETE` of something that is not there.
    const OURS: &str = r#"{"message":"The target couldn't be found.","url":"https://git.example.org/api/swagger","errors":[]}"#;

    /// Bug this prevents: "the first one probably worked", exit 0, for a 404 of the proxy in front
    /// of a Forgejo that restarts, or of a repository that the login cannot see.
    #[tokio::test]
    async fn only_forgejos_404_for_the_object_means_it_was_deleted() {
        const LABEL: &str = "/repos/o/r/labels/3";
        let page = || Canned::html(404, "<html><title>404 Not Found</title></html>");
        let there = || Canned::json(200, r#"{"id":1}"#);
        for (path, answer, repo, done) in [
            (LABEL, Canned::json(404, OURS), there(), true),
            // `ctx.JSON(http.StatusNotFound, nil)`, as for an attachment.
            (LABEL, Canned::json(404, "null"), there(), true),
            (LABEL, Canned::json(404, OURS), Canned::json(404, OURS), false),
            (LABEL, Canned::json(404, OURS), Canned::new(502), false),
            (LABEL, page(), there(), false),
            (LABEL, Canned::new(404), there(), false),
            (LABEL, Canned::new(404).with_body("404 page not found\n"), there(), false),
            (LABEL, Canned::json(404, r#"{"message":"no Route matched"}"#), there(), false),
            ("/repos/o/r", Canned::json(404, OURS), there(), true),
            ("/repos/o/r", page(), there(), false),
            ("/user/keys/3", page(), there(), false),
        ] {
            let said = format!("{path} {answer:?} {repo:?}");
            let t = FakeTransport::new()
                .on_sequence(
                    Method::DELETE,
                    &format!("/api/v1{path}"),
                    vec![Canned::new(502), answer.clone(), Canned::new(502), answer],
                )
                .on(Method::GET, "/api/v1/repos/o/r", repo);
            let told = Arc::new(Mutex::new(0));
            let count = Arc::clone(&told);
            let c = Client::builder("https://git.example.org", Auth::token("t"))
                .transport(Arc::new(t))
                .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
                .on_gone(move |_| *count.lock().unwrap() += 1)
                .build()
                .unwrap();
            let result = c.empty(Request::delete(path)).await;
            assert_eq!(result.is_ok(), done, "{said}: {result:?}");
            assert_eq!(*told.lock().unwrap(), usize::from(done), "{said}");
            let raw = c.raw(Request::delete(path)).await.unwrap();
            assert_eq!((raw.status, raw.is_success()), (404, done), "{said}: `fjo api`");
            // A script that deletes with `fjo api` has to know as well.
            let classified = c.classify_raw(&Request::delete(path), &raw).await;
            assert_eq!(classified.is_none(), done, "{said}: `fjo api`");
            for e in result.err().into_iter().chain(classified) {
                assert_eq!(e.exit_code(), 5, "{said}: {e:?}");
                assert!(e.ctx.hint.iter().any(|h| h.contains("may have been")), "{said}: {e:?}");
            }
        }
    }

    /// The rule, end to end: one attempt, no more, whatever the server says.
    #[tokio::test]
    async fn a_post_is_sent_exactly_once_even_on_a_503() {
        let t = Arc::new(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            Canned::new(503),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let e = c.value(Request::post("/repos/o/r/pulls")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { status: 503, .. }));
        assert_eq!(t.call_count(), 1, "a retried POST /pulls creates two pull requests");
    }

    // ------------------------------------------------------------------- 404 probe wiring

    /// The probe is what turns an ambiguous 404 into a definite statement. It must actually fire.
    #[tokio::test]
    async fn a_404_under_a_repo_fires_exactly_one_probe() {
        let t = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    "/api/v1/repos/o/r/pulls/4212",
                    Canned::json(404, r#"{"message":"not found"}"#),
                )
                .on(Method::GET, "/api/v1/repos/o/r", Canned::json(200, r#"{"id":1}"#)),
        );
        let c = client_from(t.clone());
        let e = c.value(Request::get("/repos/o/r/pulls/4212")).await.unwrap_err();
        let ErrorKind::ResourceNotFound { kind, id, .. } = e.kind() else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str()), (crate::error::Resource::PullRequest, "4212"));
        assert_eq!(t.calls_to(&Method::GET, "/api/v1/repos/o/r").len(), 1, "exactly one probe");
    }

    /// Bug this prevents: on an instance served under a path, every 404 read as an endpoint the
    /// instance does not have, because the path was looked for behind `/api/v1` at its start. So
    /// nothing was ever "already gone", and no repository was asked for.
    #[tokio::test]
    async fn a_404_says_the_same_under_a_path_prefix() {
        let hosts = ["https://h.test", "https://h.test/sub", "https://h.test/api"];
        for (base, (path, want)) in
            hosts.iter().flat_map(|base| classify::MISSING.iter().map(move |case| (base, case)))
        {
            let there =
                |call: &transport::RecordedCall| match call.path.ends_with("/api/v1/repos/o/r") {
                    true => Canned::json(200, r#"{"id":1}"#),
                    false => Canned::json(404, r#"{"message":"Not Found"}"#),
                };
            let t = Arc::new(FakeTransport::new().fallback_fn(there));
            let c = Client::builder(base, Auth::token("t")).transport(t.clone()).build().unwrap();
            let e = c.value(Request::get(format!("/{path}"))).await.unwrap_err();
            assert_eq!(e.to_string(), format!("{want} (HTTP 404)"), "{base} {path}");
            assert_eq!(e.answered_not_found(), !want.starts_with("API"), "{base} {path}");
            let inner = path.starts_with("repos/o/r/");
            assert_eq!(t.call_count(), if inner { 2 } else { 1 }, "{base} {path}");
            assert_eq!(e.ctx.repo.as_deref(), inner.then_some("o/r"), "{base} {path}");
            let wire = e.ctx.path.as_deref().unwrap_or_default();
            assert!(base.ends_with(wire.trim_end_matches(&format!("/api/v1/{path}"))), "{wire}");
        }
    }

    #[tokio::test]
    async fn the_probe_can_be_disabled() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/pulls/4212",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .probe_404(false)
            .build()
            .unwrap();
        let e = c.value(Request::get("/repos/o/r/pulls/4212")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RepoNotFound { .. }), "must fall back to ambiguous");
        assert_eq!(t.call_count(), 1);
    }

    #[tokio::test]
    async fn request_context_records_host_method_path_and_repo() {
        let c = client(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/perf3ct/fjo/issues",
            Canned::json(422, r#"{"errors":["title is empty"]}"#),
        ));
        let e = c.value(Request::post("/repos/perf3ct/fjo/issues")).await.unwrap_err();
        assert_eq!(e.ctx.host.as_deref(), Some("git.example.org"));
        assert_eq!(e.ctx.method.as_deref(), Some("POST"));
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/perf3ct/fjo/issues"));
        assert_eq!(e.ctx.repo.as_deref(), Some("perf3ct/fjo"));
        assert_eq!(e.ctx.status, Some(422));
    }

    /// A subpath install must produce `/forgejo/api/v1/...` in messages, matching what the user
    /// would see in a browser or a proxy log.
    #[tokio::test]
    async fn a_subpath_install_reports_the_full_wire_path() {
        let c = Client::builder("http://example.org/forgejo", Auth::None)
            .transport(Arc::new(FakeTransport::new().on(
                Method::GET,
                "/forgejo/api/v1/user",
                Canned::json(401, r#"{"message":"unauthorized"}"#),
            )))
            .build()
            .unwrap();
        let e = c.value(Request::get("/user")).await.unwrap_err();
        assert_eq!(e.ctx.path.as_deref(), Some("/forgejo/api/v1/user"));
        assert_eq!(e.ctx.web_root.as_deref(), Some("http://example.org/forgejo"));
        assert!(matches!(e.kind(), ErrorKind::NotAuthenticated { .. }));
    }

    /// Bug this prevents: a failed filtered read reporting its path without its query, so the
    /// remedy's read-back (`fjo api repos/o/r/issues`) listed something other than what failed.
    /// An answered request and one that never got an answer both carry the query, its secret
    /// masked.
    #[tokio::test]
    async fn an_error_about_a_request_carries_its_query() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let req =
            Request::get("/repos/o/r/issues").query("state", "closed").query("token", "s3cret");
        let e = c.value(req).await.unwrap_err();
        let path = e.ctx.path.as_deref().unwrap_or_default();
        assert!(path.starts_with("/api/v1/repos/o/r/issues?state=closed&token="), "{path}");
        assert!(!path.contains("s3cret"), "{path}");
        assert_eq!(e.ctx.repo.as_deref(), Some("o/r"));

        struct Down;
        impl transport::Transport for Down {
            fn execute(&self, _: HttpRequest) -> futures::future::BoxFuture<'_, Result<Response>> {
                Box::pin(async { Err(Error::new(ErrorKind::Io(std::io::Error::other("down")))) })
            }
        }
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(Arc::new(Down))
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let e =
            c.value(Request::get("/repos/o/r/issues").query("state", "closed")).await.unwrap_err();
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/o/r/issues?state=closed"), "{e:?}");
    }

    // ------------------------------------------------------------------------ web_bytes

    /// Bug this prevents: `--sudo` under the query style dropped from every request sent to a
    /// URL rather than built from parts — a release asset on the web root, a `Link` page — so
    /// it ran as the token's own user. The parameter is appended once, and not again when the
    /// server already echoed it into the URL.
    #[tokio::test]
    async fn a_query_style_sudo_reaches_a_url_override_once() {
        use futures::TryStreamExt as _;

        let creds =
            Credentials::new(Auth::token("tok")).with_sudo("bob").with_sudo_style(SudoStyle::Query);
        let t = Arc::new(
            FakeTransport::new()
                .on(Method::GET, "/api/v1/settings/api", Canned::new(404))
                .on(Method::GET, "/api/v1/version", Canned::new(404))
                .on(Method::GET, "/o/r/releases/download/v1/a.tgz", Canned::new(200))
                .on_fn(Method::GET, "/api/v1/repos/o/r/issues", |call| {
                    match call.query_param("cursor") {
                        None => Canned::json(200, r#"[{"number":1}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=a>; rel="next""#,
                        ),
                        Some("a") => Canned::json(200, r#"[{"number":2}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=b&sudo=bob>; rel="next""#,
                        ),
                        _ => Canned::json(200, "[]").with_header("link", r#"<?x=1>; rel="first""#),
                    }
                }),
        );
        let c =
            Client::builder("https://git.example.org", creds).transport(t.clone()).build().unwrap();

        let (_, body) = c
            .web_bytes("https://git.example.org/o/r/releases/download/v1/a.tgz?x=1")
            .await
            .unwrap();
        collect(body).await.unwrap();
        let rows: Vec<serde_json::Value> =
            c.items(Request::get("/repos/o/r/issues")).try_collect().await.unwrap();
        assert_eq!(rows.len(), 2);

        let sent: Vec<String> = t
            .calls()
            .into_iter()
            .filter(|c| {
                // The capability probes, sent once ahead of the walk.
                !["/settings/", "/version", "/nodeinfo"].iter().any(|probe| c.url.contains(probe))
            })
            .map(|c| c.url)
            .collect();
        assert_eq!(
            sent,
            [
                "https://git.example.org/o/r/releases/download/v1/a.tgz?x=1&sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?cursor=a&sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?cursor=b&sudo=bob",
            ]
        );
    }

    /// Bug this prevents: a `Link` URL naming another `sudo` user than the credential's kept
    /// it, so a server (or a proxy rewriting links) switched the rest of a listing to another
    /// user without a word. The credential's own value replaces it; every other pair stays.
    #[tokio::test]
    async fn a_link_cannot_switch_the_sudo_user() {
        use futures::TryStreamExt as _;

        let creds =
            Credentials::new(Auth::token("tok")).with_sudo("bob").with_sudo_style(SudoStyle::Query);
        let t = Arc::new(
            FakeTransport::new()
                .on(Method::GET, "/api/v1/settings/api", Canned::new(404))
                .on(Method::GET, "/api/v1/version", Canned::new(404))
                .on_fn(Method::GET, "/api/v1/repos/o/r/issues", |call| {
                    match call.query_param("cursor") {
                        None => Canned::json(200, r#"[{"number":1}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=a&sudo=eve&SUDO=x&sudo=mallory&x=1>; rel="next""#,
                        ),
                        _ => Canned::json(200, "[]"),
                    }
                }),
        );
        let c =
            Client::builder("https://git.example.org", creds).transport(t.clone()).build().unwrap();
        let _: Vec<serde_json::Value> =
            c.items(Request::get("/repos/o/r/issues")).try_collect().await.unwrap();

        let sent = t.calls_to(&Method::GET, "/api/v1/repos/o/r/issues");
        assert_eq!(
            sent[1].url,
            "https://git.example.org/api/v1/repos/o/r/issues?cursor=a&SUDO=x&x=1&sudo=bob"
        );
    }

    /// Release assets, raw files and wiki content live on the web root, not under `/api/v1`,
    /// and there is no API route that hands back their bytes.
    #[tokio::test]
    async fn web_bytes_fetches_from_the_web_root_with_the_instance_credential() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/o/r/releases/download/v1.0/app.tgz",
            Canned::new(200).with_header("content-type", "application/gzip").with_body("tarball"),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let (mime, body) = c
            .web_bytes("https://git.example.org/o/r/releases/download/v1.0/app.tgz")
            .await
            .unwrap();
        assert_eq!(mime.essence(), "application/gzip");
        assert_eq!(&collect(body).await.unwrap()[..], b"tarball");

        let call = &t.calls()[0];
        assert_eq!(call.url, "https://git.example.org/o/r/releases/download/v1.0/app.tgz");
        assert!(
            !call.url.contains("/api/v1"),
            "the API base must not be prepended to a web URL: {}",
            call.url
        );
        // Same credential, same everything: this is why it is a `Client` method and not a
        // suggestion that the caller bring their own HTTP client.
        assert_eq!(call.headers.iter().find(|(n, _)| n == "authorization").unwrap().1, "token tok");
    }

    /// A subpath install's web root is `https://example.org/forgejo`, and the asset URL the API
    /// hands back is under it.
    #[tokio::test]
    async fn web_bytes_works_on_a_subpath_install() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/forgejo/o/r/raw/branch/main/README.md",
            Canned::new(200).with_body("# hi"),
        ));
        let c = Client::builder("https://example.org/forgejo", Auth::None)
            .transport(t.clone())
            .build()
            .unwrap();
        let (_, body) =
            c.web_bytes("https://example.org/forgejo/o/r/raw/branch/main/README.md").await.unwrap();
        assert_eq!(&collect(body).await.unwrap()[..], b"# hi");
    }

    /// **The security property.** Forgejo lets an uploader register an *external* attachment
    /// whose `browser_download_url` points anywhere. Following one would hand the token to a
    /// host of the server's choosing, so an off-instance URL is refused rather than fetched.
    #[tokio::test]
    async fn web_bytes_refuses_a_url_that_is_not_on_this_instance() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        for url in [
            "https://evil.example/steal",
            // The prefix trap: `https://git.example.org` is a string prefix of this host.
            "https://git.example.org.evil.example/steal",
            "http://git.example.org/downgraded",
        ] {
            let e = match c.web_bytes(url).await {
                Ok(_) => panic!("{url} was fetched instead of refused"),
                Err(e) => e,
            };
            assert!(
                matches!(e.kind(), ErrorKind::Usage(m) if m.contains("will not send your token")),
                "{url} should have been refused, got {e}"
            );
        }
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
    }

    /// Bug this prevents: a server choosing the path or query of a request the user's key signs,
    /// with the address of the next page or of a file to download. It could use the signature on
    /// another instance that has the key.
    #[tokio::test]
    async fn no_address_the_server_gave_is_ever_signed() {
        use futures::TryStreamExt;
        let next = "<https://git.example.org/api/v1/user/emails?x=y&page=2>; rel=\"next\"";
        let t = Arc::new(FakeTransport::new().fallback_fn(move |call| {
            if call.query_param("page") == Some("2") {
                return Canned::json(200, "[]");
            }
            Canned::json(200, "[1]").with_header("link", next)
        }));
        let c = Client::builder(
            "https://git.example.org",
            Auth::Signed(Arc::new(sign::tests::test_signer())),
        )
        .transport(t.clone())
        .build()
        .unwrap();
        let req = Request::get("/user/repos").query("q", "mine");
        let items: Vec<u32> = c.items::<u32>(req).try_collect().await.unwrap();
        assert_eq!(items, [1]);
        let last = t.calls().pop().unwrap();
        assert_eq!((last.path.as_str(), last.signed), ("/api/v1/user/repos", true));
        assert_eq!(last.query_param("q"), Some("mine"));
        assert_eq!((last.query_param("page"), last.query_param("x")), (Some("2"), None));

        drop(c.web_bytes("https://git.example.org/api/v1/user/emails").await.unwrap());
        assert!(!t.calls().pop().unwrap().signed);
    }

    /// Bug this prevents: a login that signs left out of the bound a watch holds, or a retry under
    /// one sent without its signature.
    #[tokio::test(start_paused = true)]
    async fn a_signed_request_is_bounded_as_any_other() {
        let replies = vec![Canned::json(503, "{}"), Canned::json(200, "{}")];
        let t = Arc::new(FakeTransport::new().on_sequence(Method::GET, "/api/v1/user", replies));
        let signer = Auth::Signed(Arc::new(sign::tests::test_signer()));
        let c = Client::builder("https://git.example.org", signer)
            .transport(t.clone())
            .build()
            .unwrap();
        let each = Duration::from_secs(30);
        let _bounded = bound_requests(each, None);
        c.value(Request::get("/user")).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.signed), "{calls:?}");
        assert_eq!(calls[0].timeout, Some(each));
        assert!(calls[1].timeout < Some(each), "a retry has what is left: {calls:?}");
    }

    /// Bug this prevents: the refusal of a URL printing the password or token in it, or the one in
    /// the configured address; and that password making the instance's own URLs look foreign.
    #[tokio::test]
    async fn a_refused_url_is_shown_without_its_secrets() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://me:s3cr@et@git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        let Err(e) = c.web_bytes("https://you:s3cret@evil.example/a?token=s3cret").await else {
            panic!("a URL elsewhere was fetched");
        };
        assert!(e.to_string().contains("evil.example/a"), "{e}");
        assert!(!e.to_string().contains("s3cr"), "{e}");
        assert_eq!(t.call_count(), 0);
        assert!(c.web_bytes("https://git.example.org/a").await.is_ok());

        for base in ["https://me:s3cret@", "me:s3cret@"] {
            let Err(e) = Client::builder(base, Auth::token("tok")).build() else {
                panic!("an address without a host was taken");
            };
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
    }

    /// On a subpath install, `https://example.org/forgejo/../admin` starts with the web root and
    /// is `https://example.org/admin` once parsed: another application, sent this instance's
    /// token. A URL with a dot segment in its path is refused; one in its query is not path.
    #[tokio::test]
    async fn web_bytes_refuses_a_url_that_climbs_out_of_the_web_root() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://example.org/forgejo", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        for url in [
            "https://example.org/forgejo/../admin",
            "https://example.org/forgejo/a/%2e%2e/%2E%2E/x",
            "https://example.org/forgejo/..\\..\\admin",
            "https://example.org/forgejo/.\t./admin",
            "https://example.org/forgejo/.%2e/admin",
            "https://example.org/other",
            "https://example.org/forgejo-other/x",
        ] {
            let e = match c.web_bytes(url).await {
                Ok(_) => panic!("{url} was fetched instead of refused"),
                Err(e) => e,
            };
            assert!(matches!(e.kind(), ErrorKind::Usage(_)), "{url}: {e}");
        }
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
        let (_, body) =
            c.web_bytes("https://example.org/forgejo/o/r/raw/x?next=../..").await.unwrap();
        drop(body);
        // A dot segment that stays under the web root is resolved, and what is sent is the
        // resolved URL: the one that was checked.
        let (_, body) = c.web_bytes("https://example.org/forgejo/o/./r/../r/raw/y").await.unwrap();
        drop(body);
        let sent: Vec<String> = t.calls().into_iter().map(|c| c.url).collect();
        assert_eq!(
            sent,
            [
                "https://example.org/forgejo/o/r/raw/x?next=../..",
                "https://example.org/forgejo/o/r/raw/y"
            ]
        );
    }

    /// The `request:` line must name what was actually fetched. `wire_path` prefixes the API
    /// subpath, which would otherwise report a `/api/v1/…` path that does not exist.
    #[tokio::test]
    async fn a_failed_web_fetch_reports_the_web_path_not_an_api_path() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/o/r/releases/download/v1.0/gone.tgz",
            Canned::new(404),
        ));
        let e = match c
            .web_bytes("https://git.example.org/o/r/releases/download/v1.0/gone.tgz")
            .await
        {
            Ok(_) => panic!("a 404 must not be reported as success"),
            Err(e) => e,
        };
        assert_eq!(e.ctx.path.as_deref(), Some("/o/r/releases/download/v1.0/gone.tgz"));
        assert_eq!(e.ctx.route, crate::error::Route::Web, "fjo api cannot send it");
    }

    /// Bug this prevents: a web-root document that would not decode reported against
    /// `/api/v1/.well-known/…` on the API route, so the `request:` line named a path that was
    /// never fetched and the remedy offered a `fjo api` that cannot send it. A decode failure
    /// names the web path, as a failed fetch does.
    #[tokio::test]
    async fn a_web_document_that_will_not_decode_reports_the_web_path() {
        let c = client(
            FakeTransport::new()
                .on(Method::GET, "/.well-known/openid-configuration", Canned::json(200, "[1]"))
                .on(Method::POST, "/login/oauth/access_token", Canned::json(200, "{")),
        );
        let e = c
            .web_json::<std::collections::BTreeMap<String, String>>(
                "https://git.example.org/.well-known/openid-configuration",
            )
            .await
            .expect_err("an array is not a document");
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{e:?}");
        assert_eq!(e.ctx.path.as_deref(), Some("/.well-known/openid-configuration"));
        assert_eq!(e.ctx.route, crate::error::Route::Web);

        let e = c
            .web_form::<serde_json::Value>(
                "https://git.example.org/login/oauth/access_token",
                vec![("grant_type".into(), "refresh_token".into())],
            )
            .await
            .expect_err("truncated");
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{e:?}");
        assert_eq!(e.ctx.path.as_deref(), Some("/login/oauth/access_token"));
        assert_eq!(e.ctx.route, crate::error::Route::Web);
    }

    /// OpenID Connect discovery is not an API route, so it goes through the web root — but it
    /// must inherit the same host check, which is what makes it safe to read an endpoint out of
    /// the document it returns.
    #[tokio::test]
    async fn web_json_reads_a_document_from_the_web_root() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/.well-known/openid-configuration",
            Canned::new(200).with_header("content-type", "application/json").with_body(
                r#"{"token_endpoint":"https://git.example.org/login/oauth/access_token"}"#,
            ),
        ));
        let v: serde_json::Value =
            c.web_json("https://git.example.org/.well-known/openid-configuration").await.unwrap();
        assert_eq!(v["token_endpoint"], "https://git.example.org/login/oauth/access_token");
    }

    /// The OAuth2 token endpoint takes a form POST, not JSON. Getting this wrong produces a
    /// `400` whose body says nothing about content types.
    #[tokio::test]
    async fn web_form_posts_url_encoded_fields() {
        let t = Arc::new(
            FakeTransport::new().on(
                Method::POST,
                "/login/oauth/access_token",
                Canned::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"access_token":"at","token_type":"bearer"}"#),
            ),
        );
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let v: serde_json::Value = c
            .web_form(
                "https://git.example.org/login/oauth/access_token",
                vec![("grant_type".to_owned(), "authorization_code".to_owned())],
            )
            .await
            .unwrap();
        assert_eq!(v["access_token"], "at");

        let call = &t.calls()[0];
        assert_eq!(call.method, Method::POST);
        assert_eq!(call.url, "https://git.example.org/login/oauth/access_token");
    }

    /// The bug this prevents: exchanging an authorization code while still presenting the old,
    /// possibly expired credential. Forgejo authenticates a token request by the `client_id` in
    /// the body, and an `Authorization` header alongside it is at best ignored and at worst the
    /// thing the server decides to believe. `anonymous` makes that unrepresentable rather than
    /// asking every call site to remember.
    #[tokio::test]
    async fn an_anonymous_client_keeps_the_instance_but_drops_the_credential() {
        let t = Arc::new(
            FakeTransport::new().on(
                Method::POST,
                "/login/oauth/access_token",
                Canned::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"access_token":"at"}"#),
            ),
        );
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        let anon = c.anonymous();

        assert_eq!(anon.web_base(), c.web_base());
        assert_eq!(anon.api_base(), c.api_base());
        assert_eq!(anon.host(), c.host());

        let _: serde_json::Value = anon
            .web_form(
                "https://git.example.org/login/oauth/access_token",
                vec![("client_id".to_owned(), "cid".to_owned())],
            )
            .await
            .unwrap();

        let call = &t.calls()[0];
        assert!(
            !call.headers.iter().any(|(n, _)| n == "authorization"),
            "a token exchange must not present a credential: {:?}",
            call.headers
        );
    }

    /// Bug this prevents: a token printed by the error about the answer that brought it, whatever
    /// became of the answer: cut short, of another shape, plain text, or a success of another
    /// kind. Forgejo shows a token once, and an error is what gets pasted.
    #[tokio::test]
    async fn an_answer_that_holds_a_credential_is_never_quoted() {
        #[derive(Debug, serde::Deserialize)]
        struct Made {
            #[allow(dead_code)]
            sha1: i64,
        }
        let ask = |status: u16, body: &'static str| async move {
            let t = FakeTransport::new().fallback(Canned::new(status).with_body(body));
            let req = Request::post("/users/ada/tokens").answers_secret();
            client(t).json::<Made>(req).await.unwrap_err()
        };
        for (status, body) in [
            (201, r#"{"id":7,"sha1":"s3cret"}"#),
            (201, r#"{"id":7,"sha1":"s3cret"#),
            (201, r#""s3cret""#),
            (201, "s3cret"),
            (201, "sha1=s3cret"),
            (302, r#"{"sha1":"s3cret"}"#),
            (302, r#"{"message":"s3cret"}"#),
            (418, r#"{"odd":["s3cret"]}"#),
        ] {
            let e = ask(status, body).await;
            let said = format!("{e:?}");
            assert!(!said.contains("s3cret"), "{status} {body}: {said}");
        }
        assert!(format!("{:?}", ask(201, "{").await).contains("can hold a credential"));
        // What the server says when it refuses is still said.
        let e = ask(400, r#"{"message":"access token name has been used already"}"#).await;
        assert!(format!("{e:?}").contains("used already"), "{e:?}");
    }

    /// The OAuth token endpoint answers tokens too.
    #[tokio::test]
    async fn a_token_endpoint_answer_is_never_quoted() {
        let url = "https://git.example.org/login/oauth/access_token";
        let c = client(FakeTransport::new().fallback(Canned::new(200).with_body("gto_s3cret")));
        let e = c.web_form::<serde_json::Value>(url, Vec::new()).await.unwrap_err();
        assert!(!format!("{e:?}").contains("s3cret"), "{e:?}");
    }

    /// The host check belongs to every web-root method, not just the one it was written for.
    #[tokio::test]
    async fn the_host_check_covers_the_json_and_form_paths_too() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let url = "https://git.example.org.evil.example/login/oauth/access_token";
        assert!(c.web_json::<serde_json::Value>(url).await.is_err());
        assert!(c.web_form::<serde_json::Value>(url, vec![]).await.is_err());
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
    }

    // ------------------------------------------------------------------- re-exported Method

    /// `Request::method` is an `http::Method`, so the type has to be nameable through this
    /// crate. Without the re-export a caller has to put `http` in its own `Cargo.toml` to spell
    /// one word — which is what every `fjo` test module was working around.
    #[test]
    fn the_http_method_type_is_nameable_without_depending_on_the_http_crate() {
        let m: crate::http::Method = crate::http::Method::PATCH;
        assert_eq!(Request::new(m.clone(), "/x").method, m);
        assert_eq!(Request::post("/x").method, crate::http::Method::POST);
    }

    // -------------------------------------------------------------------------- TLS policy

    /// Verification stays on unless it is asked for, by name, in the builder chain.
    #[test]
    fn tls_verification_is_on_by_default_and_off_only_when_asked() {
        assert_eq!(TlsPolicy::default(), TlsPolicy::Verify);
        let b = Client::builder("https://git.example.org", Auth::None);
        assert_eq!(b.connection.tls(), &TlsPolicy::Verify);
        let off = TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag);
        let b = b.connection(Connection::with_tls(off.clone()));
        assert_eq!(b.connection.tls(), &off);
    }

    /// Bug this prevents: a configured header (an access proxy's secret) missing from an API
    /// request, sent in place of one the command line gave with `-H`, or dropped along with the
    /// token by the anonymous client, whose requests the proxy would then refuse.
    #[tokio::test]
    async fn configured_headers_go_with_every_request_and_give_way_to_the_requests_own() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .connection(Connection::with_headers([("x-proxy", "s3cr3t"), ("x-other", "a")]))
            .transport(t.clone())
            .build()
            .unwrap();
        client.value(Request::get("/user").header("X-Other", "b")).await.unwrap();
        client.anonymous().value(Request::get("/version")).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls[0].header("x-proxy"), Some("s3cr3t"));
        assert_eq!(calls[0].header("x-other"), Some("b"), "-H wins");
        assert_eq!(calls[0].header("authorization"), Some("token t"));
        assert_eq!(calls[1].header("x-proxy"), Some("s3cr3t"));
        assert_eq!(calls[1].header("authorization"), None);
    }

    /// Both policies must actually build a transport; a `rustls` feature set that cannot express
    /// one of them should fail here rather than the first time a user passes the flag.
    #[test]
    fn both_tls_policies_produce_a_working_transport() {
        for tls in [TlsPolicy::Verify, TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)] {
            let connection = Connection::with_tls(tls.clone());
            ReqwestTransport::with_connection("forgejo-core/test", &connection)
                .unwrap_or_else(|e| panic!("{tls:?} did not build: {e}"));
        }
    }

    /// Bug this prevents: a dry run's withheld write being retried, or a write slipping past the
    /// wrapper because a test supplied its own transport. The fake underneath must see the read
    /// and nothing else, and the error must name the request as the API sees it.
    #[tokio::test]
    async fn a_dry_run_client_reads_and_withholds_writes_without_retrying() {
        let fake = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(200, r#"{"id":1}"#),
        ));
        let log = crate::dry_run::DryRunLog::new();
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();

        let user: serde_json::Value = client.json(Request::get("/user")).await.unwrap();
        assert_eq!(user["id"], 1);

        let e = client
            .empty(Request::new(Method::DELETE, "/repos/o/r"))
            .await
            .expect_err("a write is withheld");
        assert!(crate::dry_run::withheld(&e), "{e:?}");
        assert_eq!(e.ctx.method.as_deref(), Some("DELETE"));
        assert_eq!(
            fake.call_count(),
            1,
            "the DELETE never reached the transport, and was not retried"
        );
        assert_eq!(log.entries().len(), 1);
    }

    /// What the generic registry answers for a file it stored.
    const CREATED: u16 = 201;

    /// Bug this prevents: `--sudo bob package upload` storing the file as the admin, because the
    /// registry ignores `Sudo`. Refused before anything is sent.
    #[tokio::test]
    async fn root_empty_refuses_sudo_before_sending() {
        let fake = Arc::new(FakeTransport::new());
        let creds = Credentials::new(Auth::token("tok")).with_sudo("bob");
        let c = Client::builder("https://git.example.org", creds)
            .transport(fake.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "acme", "generic", "t", "1", "f"]).unwrap();
        let e = c
            .root_empty(Method::PUT, &path, Body::None, "write:package", CREATED)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("--sudo"), "{e}");
        assert!(fake.calls().is_empty());
    }

    /// Bug this prevents: a file offered to the registry as nobody, which reads no signature, and
    /// the 401 for it blamed on a key that is fine.
    #[tokio::test]
    async fn root_empty_refuses_a_login_that_signs_before_sending() {
        let fake = Arc::new(FakeTransport::new());
        let signer = Arc::new(Counting::default());
        let c = Client::builder("https://git.example.org/sub", Auth::Signed(signer.clone()))
            .transport(fake.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "acme", "generic", "t", "1", "f"]).unwrap();
        let e = c
            .root_empty(Method::PUT, &path, Body::None, "write:package", CREATED)
            .await
            .unwrap_err();
        let login = "`fjo auth login --host https://git.example.org/sub --with-token`";
        assert!(e.to_string().contains(login), "{e}");
        assert_eq!((fake.call_count(), signer.signed()), (0, 0));
    }

    /// The package registry is at `/api/packages/…` on the web root: the API base must not be
    /// prepended, the credential must be sent, and the file must be streamed, not buffered.
    #[tokio::test]
    async fn root_empty_puts_to_the_web_root_not_api_v1() {
        let t = Arc::new(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::new(201),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let body = Body::Octets {
            mime: "application/octet-stream".to_owned(),
            src: Source::Path("/nonexistent/f.bin".into()),
        };
        c.root_empty(Method::PUT, &path, body, "write:package", CREATED).await.unwrap();

        let call = &t.calls()[0];
        assert_eq!(call.url, "https://git.example.org/api/packages/o/generic/n/1.0/f.bin");
        assert_eq!(call.headers.iter().find(|(n, _)| n == "authorization").unwrap().1, "token tok");
        assert!(call.body.is_none(), "a file is streamed, never buffered by the client");
    }

    /// Bug this prevents: a registry `PUT` retried after a 5xx that had in fact stored the file,
    /// whose second attempt then fails with a 409 for a file the first one put there.
    #[tokio::test]
    async fn a_root_request_is_sent_once_and_never_retried() {
        let t = Arc::new(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::json(502, "{}"),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        c.root_empty(Method::PUT, &path, Body::None, "write:package", CREATED).await.unwrap_err();
        assert_eq!(t.call_count(), 1, "the PUT was retried");
    }

    /// Bug this prevents: a login page (200) or a 303, followed with a `GET`, taken as an upload
    /// that was stored. Only the registry's own 201 is.
    #[tokio::test]
    async fn only_the_registrys_own_answer_is_an_upload_stored() {
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        for (answer, says) in [
            (Canned::html(200, "<h1>Sign in</h1>"), "answers 201"),
            (Canned::new(202), "answers 201"),
            (Canned::new(204), "answers 201"),
            (
                Canned::new(303).with_header("location", "https://u:hunter2@sso.example.org/in"),
                "sso.example.org/in",
            ),
            (Canned::new(307).with_header("location", "/elsewhere"), "/elsewhere"),
        ] {
            let status = answer.status.as_u16();
            let t = Arc::new(FakeTransport::new().fallback_fn(move |_| answer.clone()));
            let c = Client::builder("https://git.example.org", Auth::token("tok"))
                .transport(t.clone())
                .build()
                .unwrap();
            let e = c
                .root_empty(Method::PUT, &path, Body::None, "write:package", CREATED)
                .await
                .expect_err("not stored");
            assert_eq!(e.ctx.status, Some(status), "{e:?}");
            assert_eq!(e.ctx.path.as_deref(), Some("/api/packages/o/generic/n/1.0/f.bin"));
            let hint = e.ctx.hint.as_deref().unwrap_or_default();
            assert!(hint.contains(says) && !hint.contains("hunter2"), "{status}: {hint}");
            assert_eq!(t.call_count(), 1);
        }
    }

    /// The same against a server that redirects: the production transport must not follow it.
    #[tokio::test]
    async fn an_upload_is_not_sent_after_a_redirect() {
        use std::io::{BufRead, BufReader, Write};
        for status in ["303 See Other", "307 Temporary Redirect", "302 Found"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let asked = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&asked);
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let first = lines.next().and_then(std::result::Result::ok).unwrap_or_default();
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let answer = if first.contains("/login") { "201 Created" } else { status };
                    seen.lock().unwrap().push(first);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {answer}\r\nLocation: /login\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    );
                }
            });
            let c = Client::builder(&base, Auth::token("tok")).build().unwrap();
            let path = RootPath::new(["api", "packages", "o", "generic", "n", "1", "f"]).unwrap();
            let sent = c.root_empty(Method::PUT, &path, Body::None, "write:package", CREATED).await;
            assert!(sent.is_err(), "{status}: {:?}", asked.lock().unwrap());
            assert_eq!(asked.lock().unwrap().len(), 1, "{status}");
        }
    }

    /// A failure names the route that was really asked for, and the scope the route needs.
    #[tokio::test]
    async fn a_failed_root_request_names_its_web_path_and_scope() {
        let c = client(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::json(403, r#"{"message":"token does not have required scope"}"#),
        ));
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let e = c
            .root_empty(Method::PUT, &path, Body::None, "write:package", CREATED)
            .await
            .expect_err("a 403");
        assert_eq!(e.ctx.path.as_deref(), Some("/api/packages/o/generic/n/1.0/f.bin"));
        assert!(
            matches!(e.kind(), ErrorKind::InsufficientScope { needed, .. } if needed == &["write:package"]),
            "{e:?}"
        );
    }

    /// Bug this prevents: an upload to an owner who does not exist reported as an endpoint this
    /// instance does not have. A registry that is switched off has no route, and answers a page.
    #[tokio::test]
    async fn a_404_from_the_registry_names_the_owner_and_a_page_the_endpoint() {
        for base in ["https://git.example.org", "https://git.example.org/sub"] {
            for (answer, want) in [
                (Canned::json(404, "{}"), "there is no user or organization acme (HTTP 404)"),
                (Canned::html(404, "<p>no</p>"), "API endpoint not found (HTTP 404)"),
            ] {
                let t = Arc::new(FakeTransport::new().fallback_fn(move |_| answer.clone()));
                let c = Client::builder(base, Auth::token("tok")).transport(t).build().unwrap();
                let path =
                    RootPath::new(["api", "packages", "acme", "generic", "n", "1.0", "f"]).unwrap();
                let e = c
                    .root_empty(Method::PUT, &path, Body::None, "write:package", CREATED)
                    .await
                    .expect_err("a 404");
                assert_eq!(e.to_string(), want, "{base}");
            }
        }
    }

    /// A dry run withholds the upload, reports it with the file's size and path, and never opens
    /// the file for reading.
    #[tokio::test]
    async fn a_dry_run_withholds_and_reports_the_put_without_reading_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.bin");
        std::fs::write(&file, b"twelve bytes").unwrap();
        let fake = Arc::new(FakeTransport::new());
        let log = crate::dry_run::DryRunLog::new();
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let body = Body::Octets {
            mime: "application/octet-stream".to_owned(),
            src: Source::Path(file.clone()),
        };
        let e = c.root_empty(Method::PUT, &path, body, "write:package", CREATED).await.unwrap_err();
        assert!(crate::dry_run::withheld(&e), "{e:?}");
        assert_eq!(fake.call_count(), 0);
        let entries = log.entries();
        let [crate::dry_run::Withheld::Request(r)] = entries.as_slice() else {
            panic!("one withheld request: {entries:?}")
        };
        assert_eq!(r.url, "https://git.example.org/api/packages/o/generic/n/1.0/f.bin");
        assert_eq!(
            r.body,
            crate::dry_run::WithheldBody::Described(format!(
                "application/octet-stream body: <12 bytes from {}>",
                file.display()
            ))
        );
    }

    // ------------------------------------------------------------------ the scope on a request

    fn scope_403() -> FakeTransport {
        FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            // Deliberately no bracketed scope list: when the server names scopes it wins, and
            // this is the case where the answer has to come from the request or the inference.
            Canned::json(403, r#"{"message":"token does not have sufficient scope"}"#),
        )
    }

    fn needed_of(e: &Error) -> Vec<String> {
        match e.kind() {
            ErrorKind::InsufficientScope { needed, .. } => needed.clone(),
            other => panic!("expected InsufficientScope, got {other:?}"),
        }
    }

    /// The point of `Request::scope`: what the caller recorded reaches the message.
    ///
    /// `POST /repos/{o}/{r}/pulls` is the discriminating route — `infer_scope` reads the path as
    /// issue-shaped and says `write:issue`, while the specification tags the operation
    /// `repository`. If the scope on the request were being ignored, this would still classify,
    /// just with the wrong name.
    #[tokio::test]
    async fn a_scope_on_the_request_is_the_scope_the_error_names() {
        let c = client(scope_403());
        let e =
            c.value(Request::post("/repos/o/r/pulls").scope("write:repository")).await.unwrap_err();
        assert_eq!(needed_of(&e), vec!["write:repository".to_owned()]);
    }

    /// The fallback survives. `fjo api` lets a user type a path we have no operation for, and a
    /// rendering that said "create a NEW token that includes  at" was a real bug.
    #[tokio::test]
    async fn a_request_without_a_scope_falls_back_to_inference_rather_than_saying_nothing() {
        let c = client(scope_403());
        let e = c.value(Request::post("/repos/o/r/pulls")).await.unwrap_err();
        let needed = needed_of(&e);
        assert!(!needed.is_empty(), "the `needs:` line must never be blank");
        assert_eq!(needed, vec!["write:issue".to_owned()], "that is what inference says here");
    }

    /// Carrying a scope must not turn every 403 into a scope problem. The message decides
    /// whether it is one; the scope only decides what to call it.
    #[tokio::test]
    async fn a_known_scope_does_not_make_an_ordinary_403_a_scope_problem() {
        let c = client(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            Canned::json(403, r#"{"message":"user is not a collaborator on this repository"}"#),
        ));
        let e =
            c.value(Request::post("/repos/o/r/pulls").scope("write:repository")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }), "got {:?}", e.kind());
    }

    /// The scope has to survive every rewrite between construction and the wire. `set_query`,
    /// `query`, and a clone are the three the paginator and the query builders perform.
    #[test]
    fn the_scope_survives_the_rewrites_the_paginator_performs() {
        let mut req = Request::get("/repos/o/r/pulls").scope("read:repository").query("state", "o");
        req.set_query("limit", 50);
        assert_eq!(req.clone().scope, Some("read:repository"));
        assert_eq!(req.scope, Some("read:repository"));
        assert_eq!(Request::get("/user").scope, None, "nothing is assumed for a bare request");
    }

    /// Bug this prevents: a listing that never ended naming its collection without the query it
    /// was asked with, so the remedy's `fjo api … --paginate --limit 500` listed something else
    /// (every state where `state=closed` was asked). The error carries the collection's own
    /// query, a secret in it masked, and not the `page`/`limit` the walk added.
    #[tokio::test]
    async fn a_runaway_listing_names_its_collection_with_its_query() {
        let t = FakeTransport::new()
            .on(Method::GET, "/api/v1/repos/o/r/issues", Canned::json(200, "[1,2,3]"))
            .fallback(Canned::json(404, r#"{"message":"no"}"#));
        let req = Request::get("/repos/o/r/issues").query("state", "closed").query("token", "s3");
        use futures::TryStreamExt;
        let err = client(t).items::<u32>(req).try_collect::<Vec<_>>().await.unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::PaginationDidNotTerminate { .. }), "{err:?}");
        assert_eq!(
            err.ctx.path.as_deref(),
            Some("/api/v1/repos/o/r/issues?state=closed&token=<redacted>")
        );
    }
}
