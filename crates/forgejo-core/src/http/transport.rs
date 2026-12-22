//! The transport seam.
//!
//! [`Transport`] is the single point where this crate touches the network, and it exists so
//! that everything above it — auth injection, retry, pagination, error classification, the
//! entire generated client — can be tested without one. [`FakeTransport`] answers a
//! `(method, path)` pair from a table in memory, which means the pagination and error-handling
//! tests need no `wiremock`, bind no port, spawn no server, and run in microseconds. A test
//! that binds a port is a test that flakes on a busy CI machine and that cannot run in a
//! sandbox; a test that cannot run is a test that stops being written.
//!
//! The trait is intentionally *below* the interesting logic. It takes a fully-formed URL and
//! header map and returns status + headers + a byte stream, and nothing else. Retry lives
//! above it (so a fake can assert how many attempts happened), and classification lives above
//! it (so a fake can serve a real Forgejo error body).
//!
//! # Redirects
//!
//! [`ReqwestTransport`] follows redirects itself (`next_hop`), with reqwest's own following turned
//! off: reqwest can only follow, stop or fail, not change what the next request carries, and it
//! drops only `Authorization` and `Cookie` on its way to another host. Every rule about a
//! redirect lives there, for every connection; [`ReqwestTransport::from_client`] leaves them to
//! the client it wraps.
//!
//! - **How far.** At most `MAX_REDIRECTS`, reqwest's default, and only to `http` and `https`
//!   URLs; past either, the request fails with [`ErrorKind::RedirectRefused`], never retried.
//! - **What goes along.** On the instance ([`InstanceRoot`]), everything. Off it, only the
//!   content-negotiation and transport headers in `PORTABLE_HEADERS`, and no `sudo` the instance
//!   echoed into the URL; any other query parameter is kept byte for byte, since a signed
//!   download URL is signed over them. Nor do the instance's CA and client certificate: such a
//!   hop, and any after it, goes over a connection of its own.
//!   A signature ([`super::sign`]) is made only for what fjo asked itself: a signed request goes on
//!   to the same path and query over `https` or with a slash more or less, and off the instance
//!   unsigned. Any other redirect of one is refused.
//! - **What leaves.** Only a download, or a read whose caller says so aloud: see [`Redirects`]. A
//!   write, and an answer fjo would read as the instance's own, never comes from anywhere else
//!   ([`ErrorKind::RedirectNotFollowed`]).

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt, TryStreamExt};
use http::{HeaderMap, Method, StatusCode};
use reqwest::Url;

use super::auth::SUDO_QUERY;
use super::connection::Connection;
use super::instance::{InstanceRoot, is_upgrade, origin_of};
use super::multipart::{self, Part, Progress};
use super::proxy::ProxyGuard;
use super::sign::{self, SshSigner};
use super::{Source, encode, redact, stall};
use crate::config::hosts;
use crate::error::{
    Error, ErrorKind, Phase, RedirectRefusal, Result, TlsProblem, local_failure, usage,
};
use crate::types::RepoSlug;

/// A stream of response body chunks.
///
/// **Concrete on purpose.** This is a boxed trait object rather than `impl Stream` because it
/// appears in the return type of generated client methods, and there are 506 of them. An
/// `impl Stream` return type is a distinct anonymous type per function, which monomorphises
/// every downstream combinator per call site — superlinear compile cost across 42k generated
/// lines — and, because the concrete type is unnameable, it also leaks into the published API
/// in a way that makes a future refactor a breaking change. One `Box<dyn>` indirection per
/// *response* is unmeasurable next to a network round trip.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Wrap already-buffered bytes as a [`ByteStream`].
pub fn once_stream(b: Bytes) -> ByteStream {
    Box::pin(futures::stream::once(async move { Ok(b) }))
}

/// An empty [`ByteStream`], for 204 responses.
pub fn empty_stream() -> ByteStream {
    Box::pin(futures::stream::empty())
}

/// A request as the transport sees it: absolute URL, final headers, materialisable body.
///
/// `Clone` matters — [`super::retry`] re-issues the same request, and a request that could not
/// be cloned would have to be rebuilt from scratch on every attempt (and the rebuild is where
/// a divergence between attempt 1 and attempt 2 would hide).
#[derive(Clone)]
pub struct HttpRequest {
    pub method: Method,
    /// Absolute, and parsed once: what decides over a request (the instance it is on, the proxy it
    /// would take, what is signed) and what sends it read the same value, so no spelling can pass
    /// a check as one address and go out as another.
    pub url: Url,
    pub headers: HeaderMap,
    pub body: OutBody,
    /// Whole-request deadline. `None` means "use the transport's default", which is what
    /// downloads want, since a 2 GB asset legitimately takes minutes.
    pub timeout: Option<Duration>,
    /// The instance the headers are for: `redirects` says whether one that leaves it is followed.
    /// `None` means the whole origin of `url`.
    pub instance: Option<InstanceRoot>,
    /// Signs the request for the API of `instance`: see [`super::sign`]. The signature is made
    /// here, for what is really sent, and is in no [`HttpRequest`]: a write a dry run withholds is
    /// never signed, a retry and each redirect on the instance are signed afresh, and a request
    /// that left the instance is not signed at all.
    pub signer: Option<Arc<dyn SshSigner>>,
    pub redirects: Redirects,
}

/// Which redirects a request follows, decided where it is made. One that leaves the instance goes
/// on without anything of the user's, and only for a `GET` or a `HEAD`, whatever is said here.
#[derive(Debug, Clone, Copy, Default)]
pub enum Redirects {
    /// Those that stay on the instance. For everything the instance itself has to answer: from
    /// another server, a list of issues would be printed, and scripted with, as the instance's.
    #[default]
    Within,
    /// Those to other servers as well: a download, which an instance may keep in object storage.
    Anywhere,
    /// As [`Redirects::Anywhere`], calling this with the masked address of each that leaves.
    Announced(fn(&str)),
    /// None: the redirect is the answer.
    Never,
}

impl fmt::Debug for HttpRequest {
    /// Redacted, because this is exactly what a `--debug` trace prints.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method.as_str())
            .field("url", &redact::url(self.url.as_str()))
            .field("headers", &redact::header_map(&self.headers))
            .field("body", &self.body)
            .finish()
    }
}

/// A body the transport can materialise, described rather than pre-built.
///
/// Describing it means [`FakeTransport`] can *inspect* it (a test can assert what JSON we would
/// have sent) and the retry loop can decide whether replaying is even possible.
#[derive(Clone)]
pub enum OutBody {
    Empty,
    /// Fully buffered: JSON bodies and form encodings.
    Bytes {
        mime: String,
        data: Bytes,
    },
    /// Streamed from a source, for `application/octet-stream` uploads.
    Stream {
        mime: String,
        src: Source,
        progress: Progress,
    },
    /// `multipart/form-data`. The boundary is chosen by the transport.
    Multipart {
        parts: Vec<Part>,
        progress: Progress,
    },
}

impl OutBody {
    /// Whether this body can be sent a second time.
    ///
    /// Anything reading stdin cannot: the bytes are gone after the first attempt, and a retry
    /// would send a truncated or empty body while reporting success. The retry loop refuses to
    /// retry when this is false — a wrong answer here is silent corruption, not a slow request.
    pub fn is_replayable(&self) -> bool {
        match self {
            OutBody::Empty | OutBody::Bytes { .. } => true,
            OutBody::Stream { src, .. } => src.is_replayable(),
            OutBody::Multipart { parts, .. } => parts.iter().all(|p| p.src.is_replayable()),
        }
    }

    pub fn content_type(&self) -> Option<&str> {
        match self {
            OutBody::Empty | OutBody::Multipart { .. } => None,
            OutBody::Bytes { mime, .. } | OutBody::Stream { mime, .. } => Some(mime),
        }
    }
}

impl fmt::Debug for OutBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutBody::Empty => f.write_str("Empty"),
            OutBody::Bytes { mime, data } => {
                // Bodies can carry secrets (`POST /users/{u}/tokens` echoes a password), so a
                // debug trace shows the shape, never the contents.
                write!(f, "Bytes {{ mime: {mime:?}, len: {} }}", data.len())
            }
            OutBody::Stream { mime, src, .. } => {
                write!(f, "Stream {{ mime: {mime:?}, src: {src:?} }}")
            }
            OutBody::Multipart { parts, .. } => write!(f, "Multipart {{ parts: {} }}", parts.len()),
        }
    }
}

/// Status, headers, and an unbuffered body.
///
/// The body stays a stream so that `fjo release download` of a 2 GB asset never buffers. The
/// error paths buffer explicitly via [`Response::bytes`], because classification needs the
/// whole (small) error body.
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ByteStream,
    /// The instance's address over `https`, when it was asked over `http` and answered there.
    pub upgraded: Option<String>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status.as_u16())
            .field("headers", &redact::header_map(&self.headers))
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn new(status: StatusCode, headers: HeaderMap, body: ByteStream) -> Self {
        Self { status, headers, body, upgraded: None }
    }

    /// Build a fully-buffered response. Used by fakes and by anything that has already read
    /// the body.
    pub fn from_bytes(status: StatusCode, headers: HeaderMap, body: Bytes) -> Self {
        Self::new(status, headers, once_stream(body))
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// Drain the body into memory.
    pub async fn bytes(self) -> Result<Bytes> {
        let mut body = self.body;
        let mut buf = bytes::BytesMut::new();
        while let Some(chunk) = body.next().await {
            buf.extend_from_slice(&chunk?);
        }
        Ok(buf.freeze())
    }

    /// Split into head and body, so the head survives buffering the body.
    pub fn into_parts(self) -> (StatusCode, HeaderMap, ByteStream) {
        (self.status, self.headers, self.body)
    }
}

/// The one place this crate talks to a network — or pretends to.
///
/// `Send + Sync` so a `Client` is shareable across tasks, which the paginated streams and any
/// concurrent porcelain command need.
pub trait Transport: Send + Sync {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>>;

    /// Named in diagnostics, so a confusing test failure says `FakeTransport` out loud.
    fn name(&self) -> &'static str {
        "transport"
    }
}

impl<T: Transport + ?Sized> Transport for std::sync::Arc<T> {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        (**self).execute(req)
    }

    fn name(&self) -> &'static str {
        (**self).name()
    }
}

/// `inner`, calling `on_write` for each write as it goes out. Under a
/// [`DryRunTransport`](crate::dry_run::DryRunTransport) it is called for none, as none does.
pub(crate) fn telling(
    inner: std::sync::Arc<dyn Transport>,
    on_write: Option<super::Signal>,
) -> std::sync::Arc<dyn Transport> {
    match on_write {
        Some(on_write) => std::sync::Arc::new(Telling { inner, on_write }),
        None => inner,
    }
}

struct Telling {
    inner: std::sync::Arc<dyn Transport>,
    on_write: super::Signal,
}

impl Transport for Telling {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        if !crate::dry_run::is_read(&req.method, req.url.as_str()) {
            (self.on_write)();
        }
        self.inner.execute(req)
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }
}

// ---------------------------------------------------------------------------------- reqwest

/// Production transport.
///
/// Redirects are followed here rather than by reqwest, which drops credentials only when the
/// *host* changes, and only the headers it knows to be credentials: another instance under the
/// same host would be sent the token, and another host a two-factor code, a `Sudo` or whatever
/// the user added with `-H`.
pub struct ReqwestTransport {
    /// Follows no redirect itself.
    inner: reqwest::Client,
    /// How redirects are followed, or `None` to hand every one back.
    follow: Option<Follow>,
    /// How long a request may go without moving: see [`super::stall`].
    stall: Option<Duration>,
    /// Keeps the instance's own TLS settings from a proxy, when it has any.
    proxy: Option<ProxyGuard>,
}

/// How [`ReqwestTransport`] follows a redirect.
struct Follow {
    /// Certificate checks are off, which holds for the instance alone.
    insecure: bool,
    /// The client for a hop that left the instance, where the instance's CA and client
    /// certificate have no business; `None` when it has neither, and one client does for both.
    elsewhere: Option<Elsewhere>,
}

/// [`Follow::elsewhere`], built when the first hop needs it.
struct Elsewhere {
    user_agent: String,
    connection: Connection,
    client: OnceLock<reqwest::Client>,
}

impl Elsewhere {
    fn client(&self) -> Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = reqwest_client(&self.user_agent, &self.connection)?;
        Ok(self.client.get_or_init(|| client))
    }
}

/// A client that follows no redirect itself, reaching the instance as `connection` says.
fn reqwest_client(user_agent: &str, connection: &Connection) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    connection
        .configure(stall::telling(builder))
        .build()
        .map_err(|e| local_failure("could not initialise the HTTP client", e))
}

impl fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl ReqwestTransport {
    /// Sensible CLI defaults: a short connect timeout (a wrong host should fail fast, not hang
    /// for 60 seconds) and **no** whole-request timeout, because a release-asset download or a
    /// repository migration legitimately runs for minutes. Per-request deadlines are set by the
    /// caller through [`HttpRequest::timeout`].
    pub fn new(user_agent: &str) -> Result<Self> {
        Self::with_connection(user_agent, &Connection::default())
    }

    /// As [`ReqwestTransport::new`], reaching the instance as `connection` says. Its configured
    /// headers are not added here: they are for the instance, and [`HttpRequest::headers`] is
    /// where every header for it is.
    pub fn with_connection(user_agent: &str, connection: &Connection) -> Result<Self> {
        let elsewhere = connection.for_instance_only().then(|| Elsewhere {
            user_agent: user_agent.to_owned(),
            connection: connection.elsewhere(),
            client: OnceLock::new(),
        });
        let insecure = connection.tls().accepts_invalid_certs();
        Ok(Self {
            inner: reqwest_client(user_agent, connection)?,
            follow: Some(Follow { insecure, elsewhere }),
            stall: connection.stall_timeout(),
            proxy: ProxyGuard::of(connection),
        })
    }

    /// A transport over a client of the caller's own making, under whose redirect policy it is.
    pub fn from_client(inner: reqwest::Client) -> Self {
        Self { inner, follow: None, stall: None, proxy: None }
    }

    /// Refuse to take `connection`'s own TLS settings to a proxy: what the client given to
    /// [`ReqwestTransport::from_client`] was configured with.
    #[must_use]
    pub(crate) fn guarding(mut self, connection: &Connection) -> Self {
        self.proxy = ProxyGuard::of(connection);
        self
    }

    /// Give up on a request once nothing of it has moved, in either direction, for `limit`.
    #[must_use]
    pub(crate) fn stalling(mut self, limit: Option<Duration>) -> Self {
        self.stall = limit;
        self
    }

    /// Send one request and take whatever comes back, a redirect included. `left` says a redirect
    /// led it off the instance: it goes without the instance's CA and client certificate, and a
    /// TLS failure there is about that host.
    async fn send(&self, req: HttpRequest, left: bool) -> Result<Response> {
        if let Some(proxy) = self.proxy.as_ref().filter(|_| !left) {
            proxy.check(&req.url)?;
        }
        let client = match &self.follow {
            Some(Follow { elsewhere: Some(elsewhere), .. }) if left => elsewhere.client()?,
            _ => &self.inner,
        };
        let host = host_of(req.url.as_str());
        let scheme = req.url.scheme().to_owned();
        let (headers, signed_at) = match &req.signer {
            Some(signer) if !left => sign::signed_headers(signer, &req).await?,
            _ => (req.headers, None),
        };
        let mut rb = client.request(req.method.clone(), req.url.clone()).headers(headers);
        if let Some(t) = req.timeout {
            rb = rb.timeout(t);
        }
        rb = match req.body {
            OutBody::Empty => rb,
            OutBody::Bytes { mime, data } => rb.header(http::header::CONTENT_TYPE, mime).body(data),
            OutBody::Stream { mime, src, progress } => {
                let (stream, len) = multipart::source_stream(&src, &progress).await?;
                let mut rb = rb.header(http::header::CONTENT_TYPE, mime);
                if let Some(n) = len {
                    rb = rb.header(http::header::CONTENT_LENGTH, n);
                }
                rb.body(reqwest::Body::wrap_stream(stream))
            }
            OutBody::Multipart { parts, progress } => {
                rb.multipart(multipart::build_form(&parts, &progress).await?)
            }
        };

        let failed = |e: reqwest::Error| {
            let error = classify_reqwest(&e, &host, &scheme);
            let error = if left { tls_elsewhere(error) } else { error };
            if e.is_connect() { error.unsent() } else { error }
        };
        let request = rb.build().map_err(&failed)?;
        let resp = match self.stall {
            Some(limit) => stall::execute(client, request, limit)
                .await
                .map_err(|phase| stalled(&host, limit, phase))?,
            None => client.execute(request).await,
        }
        .map_err(failed)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if let Some(created) = signed_at {
            let date = headers.get(http::header::DATE);
            sign::check_clock(&host, date, created, jiff::Timestamp::now())?;
        }
        // `bytes_stream` keeps large downloads out of RAM. A mid-body failure becomes a
        // `Timeout { phase: Body }` rather than a connect error, which matters because the
        // retry policy treats them differently: bytes already delivered means the request
        // *was* processed.
        let chunks = resp.bytes_stream();
        let body = match self.stall {
            // Timed from when the next chunk is asked for, so a slow reader of the body (a pager)
            // is no stall.
            Some(limit) => futures::stream::unfold(Some(chunks), move |chunks| {
                let host = host.clone();
                async move {
                    let mut chunks = chunks?;
                    match tokio::time::timeout(limit, chunks.next()).await {
                        Ok(chunk) => {
                            let chunk = chunk?.map_err(|e| classify_reqwest_body(&e, &host));
                            Some((chunk, Some(chunks)))
                        }
                        Err(_) => Some((Err(stalled(&host, limit, Phase::Body)), None)),
                    }
                }
            })
            .boxed(),
            None => chunks.map_err(move |e| classify_reqwest_body(&e, &host)).boxed(),
        };
        Ok(Response::new(status, headers, body))
    }
}

/// Nothing moved for `limit`, the stall timeout.
fn stalled(host: &str, limit: Duration, phase: Phase) -> Error {
    let host = host.to_owned();
    Error::new(ErrorKind::Timeout { host, after: limit, phase, stalled: true })
}

/// How many redirects one request follows, the same as reqwest's own default.
const MAX_REDIRECTS: usize = 10;

/// The headers a request keeps on a redirect off its instance: content negotiation and transport.
/// What to keep is listed, not what to drop: a header nobody thought of stays behind.
const PORTABLE_HEADERS: [http::HeaderName; 10] = [
    http::header::ACCEPT,
    http::header::ACCEPT_ENCODING,
    http::header::ACCEPT_LANGUAGE,
    http::header::USER_AGENT,
    http::header::RANGE,
    http::header::IF_MATCH,
    http::header::IF_NONE_MATCH,
    http::header::IF_MODIFIED_SINCE,
    http::header::IF_UNMODIFIED_SINCE,
    http::header::IF_RANGE,
];

/// The headers that describe a body, dropped with it when a redirect turns a request into a `GET`.
const PAYLOAD_HEADERS: [http::HeaderName; 4] = [
    http::header::CONTENT_TYPE,
    http::header::CONTENT_LENGTH,
    http::header::CONTENT_ENCODING,
    http::header::TRANSFER_ENCODING,
];

/// A request a redirect leads to.
struct Hop {
    req: HttpRequest,
    /// It is off the instance the request before it was on.
    leaves: bool,
    /// The instance's address over `https`, when that is what it leads to from `http`.
    upgraded: Option<String>,
}

/// A TLS failure on a host that is not the instance, said as one: the instance's settings are no
/// remedy for it.
pub(super) fn tls_elsewhere(e: Error) -> Error {
    match e.kind() {
        ErrorKind::Tls { host, cause, problem } => {
            let (host, cause, problem) = (host.clone(), cause.clone(), *problem);
            let mut elsewhere = Error::new(ErrorKind::TlsElsewhere { host, cause, problem });
            elsewhere.ctx = e.ctx;
            elsewhere
        }
        _ => e,
    }
}

/// The request that follows `req`'s redirect, or `None` when the response is the answer.
///
/// Within the instance the request goes on as it was: a renamed repository, an upgrade to
/// `https`. Anywhere else a download goes on with nothing of the user's but what it accepts — a
/// release asset served by object storage is downloaded, and object storage learns no token — and
/// anything else is refused ([`Redirects`]).
///
/// With verification off, a redirect is followed only where [`may_follow`] allows.
/// `--insecure-skip-tls-verify` is a statement about one instance's certificate; following a
/// redirect elsewhere with checks still off would extend it to a host nobody vouched for.
///
/// `asked` is the method and address the chain started with.
fn next_hop(
    req: &HttpRequest,
    (asked, start): (&Method, &Url),
    status: StatusCode,
    location: Option<&http::HeaderValue>,
    insecure: bool,
) -> Result<Option<Hop>> {
    // Only a 303 says that the request was carried out and what to read is somewhere else. For any
    // other the request itself goes on, a POST too, which browsers make a GET: Forgejo answers a
    // 301 for a renamed repository, and the GET would report a success that never happened.
    let as_get = match status {
        StatusCode::SEE_OTHER => req.method != Method::HEAD,
        StatusCode::MOVED_PERMANENTLY
        | StatusCode::FOUND
        | StatusCode::TEMPORARY_REDIRECT
        | StatusCode::PERMANENT_REDIRECT => false,
        _ => return Ok(None),
    };
    let current = &req.url;
    let Some(mut next) = location.and_then(|v| v.to_str().ok()).and_then(|l| current.join(l).ok())
    else {
        return Ok(None);
    };
    if !matches!(next.scheme(), "http" | "https") {
        let scheme = next.scheme().to_owned();
        return Err(redirect_refused(RedirectRefusal::NotHttp { scheme }, next.as_str()));
    }
    if insecure && !may_follow(start, &next) {
        return Err(Error::new(ErrorKind::InsecureRedirectRefused {
            from: origin_of(start),
            to: origin_of(&next),
        }));
    }

    let on = req.instance.clone().unwrap_or_else(|| InstanceRoot::of_origin(current));
    let followed = on.follow(&next);
    let upgraded = followed.as_ref().filter(|_| current.scheme() != next.scheme());
    let upgraded = upgraded.map(|root| root.address().to_owned());
    let renamed = || renamed(&on, current, &next);
    if req.signer.is_some() && followed.is_some() && !same_request(req, current, &next) {
        let reason = match (&upgraded, renamed()) {
            (Some(root), _) if current.path() == next.path() => {
                RedirectRefusal::SignedUpgrade { root: root.clone() }
            }
            (_, renamed) => RedirectRefusal::Signed { renamed },
        };
        return Err(redirect_refused(reason, next.as_str()));
    }
    // A write that is sent on to a login page was not done. A 307 or 308 asks for the same again.
    let ambiguous = matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND);
    let itself = || {
        renamed().is_some() || (current.path() == next.path() && current.query() == next.query())
    };
    if followed.is_some() && req.method == Method::POST && ambiguous && !itself() {
        return Err(not_followed(current, &next, true));
    }
    let (method, body) =
        if as_get { (Method::GET, OutBody::Empty) } else { (req.method.clone(), req.body.clone()) };
    // The bytes are gone: the redirect itself is all there is to report.
    if !body.is_replayable() {
        return Ok(None);
    }

    let (headers, instance, signer, leaves) = match followed {
        Some(on) => {
            let mut headers = req.headers.clone();
            if as_get {
                for name in &PAYLOAD_HEADERS {
                    headers.remove(name);
                }
            }
            (headers, on, req.signer.clone(), false)
        }
        // Once out, nothing comes back, even if the chain returns.
        None => {
            let to = redact::url(next.as_str()).into_owned();
            let read = matches!(*asked, Method::GET | Method::HEAD);
            match req.redirects {
                Redirects::Anywhere if read => {}
                Redirects::Announced(tell) if read => tell(&to),
                _ => return Err(not_followed(current, &next, !read)),
            }
            next = without_echoed_sudo(next, current);
            (portable(&req.headers), InstanceRoot::of_origin(&next), None, true)
        }
    };
    let req = HttpRequest {
        method,
        url: next,
        headers,
        body,
        timeout: req.timeout,
        instance: Some(instance),
        signer,
        redirects: req.redirects,
    };
    Ok(Some(Hop { req, leaves, upgraded }))
}

/// Whether `next`, on the instance `req` was sent to at `current`, is `req` again, so that signing
/// it says nothing the server chose: a read of the same path and query, over `https` instead of
/// `http`, or with or without a slash at its end.
fn same_request(req: &HttpRequest, current: &Url, next: &Url) -> bool {
    matches!(req.method, Method::GET | Method::HEAD)
        && current.query() == next.query()
        && if origin_of(current) == origin_of(next) {
            let bare = |url: &Url| url.path().strip_suffix('/').map(str::to_owned);
            bare(current).as_deref() == Some(next.path())
                || bare(next).as_deref() == Some(current.path())
        } else {
            current.path() == next.path()
        }
}

/// The repository's name in `next`, when it is `current` with another one: what Forgejo answers
/// for a renamed or transferred repository (`RedirectToRepo` in `services/context/repo.go`).
fn renamed(on: &InstanceRoot, current: &Url, next: &Url) -> Option<RepoSlug> {
    let moved_to = on.follow(next)?;
    let (asked, answered) = (on.path_below(current), moved_to.path_below(next));
    let split = |path: &str| {
        let mut parts = path.strip_prefix("/api/v1/repos/")?.splitn(3, '/');
        let (owner, name) = (parts.next()?.to_owned(), parts.next()?);
        let end = name.find('?').unwrap_or(name.len());
        let rest = format!("{}/{}", &name[end..], parts.next().unwrap_or_default());
        Some((format!("{owner}/{}", &name[..end]), rest))
    };
    let ((from, rest), (to, same)) = (split(&asked)?, split(&answered)?);
    (from != to && rest == same).then(|| to.parse().ok())?
}

/// `headers` reduced to [`PORTABLE_HEADERS`], and of those the ones that hold no secret: a header
/// the host's settings add is marked as one, and may have any name.
fn portable(headers: &HeaderMap) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for name in &PORTABLE_HEADERS {
        for value in headers.get_all(name).iter().filter(|v| !v.is_sensitive()) {
            kept.append(name.clone(), value.clone());
        }
    }
    kept
}

/// `next` without the `sudo` its server copied from the query of `asked`.
fn without_echoed_sudo(mut next: Url, asked: &Url) -> Url {
    if let Some(query) = next.query()
        && asked.query_pairs().any(|(name, _)| name == SUDO_QUERY)
    {
        let kept = encode::query_without(query, &[SUDO_QUERY]);
        next.set_query((!kept.is_empty()).then_some(kept.as_str()));
    }
    next
}

/// The refusal of a redirect to `next`, which names it masked.
fn redirect_refused(reason: RedirectRefusal, next: &str) -> Error {
    let location = redact::url(next).into_owned();
    Error::new(ErrorKind::RedirectRefused { reason, location })
}

/// The refusal of a redirect from `from` to `to`, for a `write` or a read.
fn not_followed(from: &Url, to: &Url, write: bool) -> Error {
    let [from, to] = [from, to].map(|url| redact::url(url.as_str()).into_owned());
    Error::new(ErrorKind::RedirectNotFollowed { from, to, write })
}

/// Whether a redirect from `start` to `next` stays on the host whose certificate is not checked:
/// the same origin, or the same host moving from `http` to `https`.
fn may_follow(start: &Url, next: &Url) -> bool {
    origin_of(start) == origin_of(next) || is_upgrade(start, next)
}

impl Transport for ReqwestTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        Box::pin(async move {
            let follow = self.follow.as_ref();
            let Some(follow) = follow.filter(|_| !matches!(req.redirects, Redirects::Never)) else {
                return self.send(req, false).await;
            };
            let asked = (req.method.clone(), req.url.clone());
            let deadline = req.timeout.map(|t| Instant::now() + t);
            let mut req = req;
            // Once out, nothing comes back, even if the chain returns.
            let mut left = false;
            let mut upgraded = None;
            for _ in 0..=MAX_REDIRECTS {
                req.timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                let mut resp = self.send(req.clone(), left).await?;
                let location = resp.headers.get(http::header::LOCATION);
                match next_hop(&req, (&asked.0, &asked.1), resp.status, location, follow.insecure)?
                {
                    Some(hop) => {
                        // What another server does with its own address says nothing of the
                        // instance's.
                        if !left {
                            upgraded = upgraded.or(hop.upgraded);
                        }
                        left |= hop.leaves;
                        req = hop.req;
                    }
                    None => {
                        resp.upgraded = upgraded;
                        return Ok(resp);
                    }
                }
            }
            Err(redirect_refused(
                RedirectRefusal::TooMany { limit: MAX_REDIRECTS },
                req.url.as_str(),
            ))
        })
    }

    fn name(&self) -> &'static str {
        "ReqwestTransport"
    }
}

/// Best-effort authority extraction, for error messages only. Never used for routing, so a
/// malformed URL yielding a slightly odd host string is harmless.
fn host_of(url: &str) -> String {
    crate::types::typed_url::authority_of(url)
}

/// Split a reqwest failure into the taxonomy the renderer can give advice for.
///
/// reqwest's own predicates only distinguish connect/timeout/body, so the finer distinctions —
/// DNS versus TCP versus certificate, and specifically *private CA* — come from walking the
/// source chain. String matching on an error chain is unlovely, but the alternative is telling
/// a user behind a corporate CA "connection failed", which sends them to debug their network
/// instead of their trust store.
fn classify_reqwest(e: &reqwest::Error, host: &str, scheme: &str) -> Error {
    let chain = masked_chain(e);
    // What the failure was is read from its causes alone. reqwest's own message names the
    // request URL, and a repository called `certificate-manager` or `proxy` must not decide it.
    let lower =
        std::error::Error::source(e).map(error_chain).unwrap_or_default().to_ascii_lowercase();

    if e.is_timeout() {
        // A timeout opening the connection (the TCP connect or the TLS handshake) sent nothing.
        // Any other came before a response head, so nothing was necessarily processed. Both are
        // retryable for idempotent methods; only the first is safe to repeat for a write.
        let phase = if e.is_connect() { Phase::Connect } else { Phase::Headers };
        return Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: Duration::ZERO,
            phase,
            stalled: false,
        });
    }

    if is_dns(&lower) {
        return Error::new(ErrorKind::Dns { host: host.to_owned() });
    }

    // A TLS failure that a second attempt would meet again is `Tls`, which is never retried.
    // A handshake that was only interrupted (cut short, reset, timed out) falls through to
    // `Connect`, which the retry policy may repeat.
    if let Some(problem) = tls_problem(&lower) {
        return Error::new(ErrorKind::Tls { host: host.to_owned(), cause: chain, problem });
    }

    if lower.contains("proxy") {
        return Error::new(ErrorKind::Proxy { proxy: host.to_owned(), cause: chain });
    }

    if e.is_connect() || e.is_request() {
        let (h, port) = split_port(host);
        return Error::new(ErrorKind::Connect {
            host: h,
            port,
            cause: chain,
            scheme: scheme.to_owned(),
        });
    }

    Error::new(ErrorKind::Connect {
        host: host.to_owned(),
        port: 0,
        cause: chain,
        scheme: scheme.to_owned(),
    })
}

/// A failure *after* the response head arrived. The request reached the server and was
/// processed, so this is never safely retryable for a mutating method.
fn classify_reqwest_body(e: &reqwest::Error, host: &str) -> Error {
    if e.is_timeout() {
        return Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: Duration::ZERO,
            phase: Phase::Body,
            stalled: false,
        });
    }
    Error::new(ErrorKind::BodyCut { host: host.to_owned(), cause: masked_chain(e) })
}

fn is_dns(lower: &str) -> bool {
    lower.contains("dns error")
        || lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("no such host")
}

/// The TLS failure an error chain (lowercased) records, when it is one a second attempt would
/// meet again: a certificate this machine does not accept, a server answering in plain HTTP, or
/// two ends that cannot agree on a handshake.
///
/// `None` for anything else, including a handshake that was only interrupted (the peer closed
/// or reset the connection, or it ran out of time) or an alert such as `InternalError`: those
/// may go differently on the next attempt, and are connection failures the retry policy can
/// repeat.
fn tls_problem(lower: &str) -> Option<TlsProblem> {
    // Before the trust failures, whose `certificate` match these alerts would otherwise meet:
    // the server refusing the certificate this end did not present is no fault of its own.
    if asks_for_a_client_certificate(lower) {
        return Some(TlsProblem::ClientCertificate);
    }
    if is_trust_failure(lower) {
        // `UnknownIssuer` is what rustls reports for a certificate signed by a CA that is not in
        // the trust store — i.e. the corporate/self-hosted case, which has a completely
        // different remedy from an expired or mismatched certificate.
        let private_ca = lower.contains("unknownissuer")
            || lower.contains("unknown issuer")
            || lower.contains("self-signed")
            || lower.contains("self signed")
            || lower.contains("unable to get local issuer");
        return Some(if private_ca {
            TlsProblem::UntrustedIssuer
        } else {
            TlsProblem::Certificate
        });
    }
    if reads_as_plaintext(lower) {
        return Some(TlsProblem::Plaintext);
    }
    let refused = [
        "handshakefailure",
        "handshake failure",
        "protocolversion",
        "protocol version",
        "peer is incompatible",
        "peerincompatible",
        "corrupt message",
        "no shared cipher",
        "insufficientsecurity",
    ];
    refused.iter().any(|sign| lower.contains(sign)).then_some(TlsProblem::Handshake)
}

/// Whether an error chain (lowercased) is the server's alert that it wants a client
/// certificate: rustls names the alerts `CertificateRequired` and `BadCertificate`, OpenSSL
/// `tlsv13 alert certificate required` and `sslv3 alert bad certificate`.
fn asks_for_a_client_certificate(lower: &str) -> bool {
    ["certificaterequired", "certificate required", "badcertificate", "bad certificate"]
        .iter()
        .any(|alert| lower.contains(alert))
}

/// Whether an error chain (lowercased) is a certificate or trust failure.
fn is_trust_failure(lower: &str) -> bool {
    lower.contains("certificate")
        || lower.contains("invalid peer")
        || lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("self-signed")
        || lower.contains("self signed")
        || lower.contains("unable to get local issuer")
        || lower.contains("notvalidforname")
}

/// [`error_chain`] of a request's failure, with the URL reqwest quotes in it masked: it is one
/// the user or the server gave, and may carry credentials.
fn masked_chain(e: &reqwest::Error) -> String {
    let chain = error_chain(e);
    match e.url() {
        Some(url) => chain.replace(url.as_str(), &super::redact::url(url.as_str())),
        None => chain,
    }
}

/// Flatten a `source()` chain into one line, deduplicating the repetition that
/// reqwest/hyper/rustls layering produces.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Option<&dyn std::error::Error> = Some(e);
    while let Some(err) = cur {
        let s = err.to_string();
        if !parts.iter().any(|p| p == &s || p.contains(&s)) {
            parts.push(s);
        }
        cur = err.source();
    }
    parts.join(": ")
}

/// `host[:port]` as the host and the port, with `0` for no port or one that does not parse:
/// the error names the host either way, and `0` reads as "not given".
fn split_port(authority: &str) -> (String, u16) {
    match hosts::split_port(authority) {
        Ok((h, port)) => (h.to_owned(), port.unwrap_or(0)),
        Err(_) => (authority.to_owned(), 0),
    }
}

// ------------------------------------------------------------------------------------- fake

/// A canned response.
#[derive(Clone, Debug)]
pub struct Canned {
    pub status: StatusCode,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    lost: bool,
    cut_off: bool,
}

impl Canned {
    /// The connection closes with the request sent and no answer to it.
    pub fn lost() -> Self {
        Self { lost: true, ..Self::new(500) }
    }

    pub fn new(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("test used an invalid status code"),
            headers: Vec::new(),
            body: Bytes::new(),
            lost: false,
            cut_off: false,
        }
    }

    /// The connection closes after the body given, with more of it promised.
    pub fn cut_off(mut self) -> Self {
        self.cut_off = true;
        self
    }

    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .with_header("content-type", "application/json;charset=utf-8")
            .with_body(body.into())
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .with_header("content-type", "text/plain;charset=utf-8")
            .with_body(body.into())
    }

    pub fn html(status: u16, body: impl Into<String>) -> Self {
        Self::new(status).with_header("content-type", "text/html").with_body(body.into())
    }

    pub fn bytes(status: u16, mime: &str, body: impl Into<Bytes>) -> Self {
        Self::new(status).with_header("content-type", mime).with_body(body)
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

/// One request the fake saw, kept so tests can assert on what we *would* have sent.
#[derive(Clone, Debug)]
pub struct RecordedCall {
    pub method: Method,
    pub url: String,
    /// Path only, no query — the same key routes match on.
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    /// Present for buffered bodies; `None` for streamed ones, which the fake does not read.
    pub body: Option<Bytes>,
    /// Whether the real transport would have signed it: see [`HttpRequest::signer`].
    pub signed: bool,
    /// The time it was given, as [`HttpRequest::timeout`].
    pub timeout: Option<Duration>,
}

impl RecordedCall {
    /// A query parameter's value, or `None`. Repeated keys return the first.
    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query.split('&').find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then_some(v)
        })
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn body_str(&self) -> String {
        self.body.as_deref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default()
    }
}

type Handler = Box<dyn Fn(&RecordedCall) -> Canned + Send + Sync>;

struct Route {
    method: Method,
    path: String,
    handler: Handler,
}

/// In-memory transport for unit tests: match on `(method, path)`, return a canned response.
///
/// Routes match the **path only**, deliberately. Pagination varies only the query string, so a
/// query-sensitive match would force every pagination test to spell out three nearly identical
/// route keys; instead, [`FakeTransport::on_fn`] hands the whole call to a closure that can
/// branch on `?page=`.
pub struct FakeTransport {
    routes: Vec<Route>,
    fallback: Option<Handler>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl fmt::Debug for FakeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeTransport").field("routes", &self.routes.len()).finish()
    }
}

impl Default for FakeTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTransport {
    pub fn new() -> Self {
        Self { routes: Vec::new(), fallback: None, calls: Mutex::new(Vec::new()) }
    }

    /// Answer `(method, path)` with a fixed response, every time.
    pub fn on(self, method: Method, path: &str, canned: Canned) -> Self {
        self.on_fn(method, path, move |_| canned.clone())
    }

    /// Answer `(method, path)` from a closure that sees the whole request.
    pub fn on_fn<F>(mut self, method: Method, path: &str, f: F) -> Self
    where
        F: Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
    {
        self.routes.push(Route { method, path: path.to_owned(), handler: Box::new(f) });
        self
    }

    /// Answer `(method, path)` with each response in turn; the last repeats once exhausted.
    ///
    /// Repeating rather than erroring is deliberate: a pagination bug that requests one page
    /// too many should be caught by an assertion on the item count or the call count, with a
    /// message about pagination — not by an opaque "no canned response left".
    pub fn on_sequence(self, method: Method, path: &str, replies: Vec<Canned>) -> Self {
        assert!(!replies.is_empty(), "on_sequence needs at least one reply");
        let n = Mutex::new(0usize);
        self.on_fn(method, path, move |_| {
            let mut i = n.lock().expect("fake transport counter");
            let idx = (*i).min(replies.len() - 1);
            *i += 1;
            replies[idx].clone()
        })
    }

    /// Answer anything unmatched. Without this, an unmatched request is a loud error naming the
    /// registered routes.
    pub fn fallback(self, canned: Canned) -> Self {
        self.fallback_fn(move |_| canned.clone())
    }

    /// Answer anything unmatched from a closure that sees the whole request: a server that keeps
    /// what it is sent, where paths made up as it goes (`…/labels/7`) cannot be listed first.
    pub fn fallback_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
    {
        self.fallback = Some(Box::new(f));
        self
    }

    /// Everything that was requested, in order.
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("fake transport call log").clone()
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().expect("fake transport call log").len()
    }

    /// Calls matching a `(method, path)` pair, which is what most assertions want.
    pub fn calls_to(&self, method: &Method, path: &str) -> Vec<RecordedCall> {
        self.calls().into_iter().filter(|c| c.method == method && c.path == path).collect()
    }
}

/// Does this error chain (lowercased) look like TLS talking to a plain-HTTP server?
///
/// rustls reports it as `received corrupt message of type InvalidContentType`: it read the first
/// bytes of an HTTP response where a TLS record should have been. The distinction is worth
/// drawing because the usual remedy for a failed connect is to check the port, and here the port
/// is right — it is `https://` that is wrong.
fn reads_as_plaintext(lower: &str) -> bool {
    lower.contains("invalidcontenttype") || lower.contains("invalid content type")
}

impl Transport for FakeTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        let (path, query) = split_path_query(req.url.as_str());
        let call = RecordedCall {
            method: req.method.clone(),
            url: req.url.to_string(),
            path: path.clone(),
            query,
            headers: req
                .headers
                .iter()
                .map(|(n, v)| {
                    (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned())
                })
                .collect(),
            body: match &req.body {
                OutBody::Bytes { data, .. } => Some(data.clone()),
                _ => None,
            },
            signed: req.signer.is_some(),
            timeout: req.timeout,
        };
        self.calls.lock().expect("fake transport call log").push(call.clone());

        let reply = self
            .routes
            .iter()
            .find(|r| r.method == req.method && r.path == path)
            .map(|r| (r.handler)(&call))
            .or_else(|| self.fallback.as_ref().map(|f| f(&call)));

        Box::pin(async move {
            let Some(reply) = reply else {
                let known: Vec<String> =
                    self.routes.iter().map(|r| format!("{} {}", r.method, r.path)).collect();
                return Err(usage(format!(
                    "FakeTransport has no canned response for {} {path}; registered: [{}]",
                    req.method,
                    known.join(", ")
                )));
            };
            if reply.lost {
                let (scheme, rest) = req.url.as_str().split_once("://").unwrap_or_default();
                let (host, port) = split_port(rest.split('/').next().unwrap_or_default());
                let cause = "connection closed before message completed".to_owned();
                let scheme = scheme.to_owned();
                return Err(Error::new(ErrorKind::Connect { host, port, cause, scheme }));
            }
            let mut headers = HeaderMap::new();
            for (n, v) in &reply.headers {
                headers.append(
                    http::HeaderName::from_bytes(n.as_bytes()).expect("test header name"),
                    http::HeaderValue::from_str(v).expect("test header value"),
                );
            }
            if reply.cut_off {
                let rest = Err(Error::new(ErrorKind::BodyCut {
                    host: host_of(req.url.as_str()),
                    cause: "end of file before message length reached".to_owned(),
                }));
                let body = futures::stream::iter([Ok(reply.body), rest]).boxed();
                return Ok(Response::new(reply.status, headers, body));
            }
            Ok(Response::from_bytes(reply.status, headers, reply.body))
        })
    }

    fn name(&self) -> &'static str {
        "FakeTransport"
    }
}

/// Split an absolute URL into (path, query). Used only by the fake, so it stays simple.
fn split_path_query(url: &str) -> (String, String) {
    let after_scheme = url.split_once("://").map_or(url, |(_, r)| r);
    let from_path = after_scheme.find('/').map_or("/", |i| &after_scheme[i..]);
    let from_path = from_path.split('#').next().unwrap_or(from_path);
    match from_path.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (from_path.to_owned(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::connection::{InsecureSource, TlsPolicy};

    fn u(text: &str) -> Url {
        Url::parse(text).expect("a url")
    }

    /// Certificate checks off, as the flag has them.
    fn off() -> TlsPolicy {
        TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)
    }

    fn transport(tls: &TlsPolicy) -> Result<ReqwestTransport> {
        ReqwestTransport::with_connection("forgejo-core/test", &Connection::with_tls(tls.clone()))
    }

    /// A plain-HTTP server on `127.0.0.1` that redirects `/start` to `location` (with `{port}`
    /// filled in) and answers anything else `200 ok`. Plain HTTP is enough: the redirect policy
    /// is chosen by the TLS policy, not by the scheme of the request.
    fn redirecting_server(location: &'static str) -> u16 {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let reply = if first.contains("/start") {
                    let to = location.replace("{port}", &port.to_string());
                    // `Connection: close` on every reply: the server answers one request per
                    // connection, and without it the client may reuse a socket this thread has
                    // already dropped, which fails intermittently with "connection reset".
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_owned()
                };
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        port
    }

    /// A server whose every path redirects to the next one, `/0` → `/1` → …, on the same origin,
    /// counting the requests it served.
    fn endless_redirects() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/{n}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        (port, served)
    }

    /// Bug this prevents: one TLS policy stopping a hop earlier (or later) than the other, or
    /// than reqwest's default of ten, so the same redirect chain succeeds with the flag and
    /// fails without it.
    #[tokio::test]
    async fn both_policies_follow_the_same_number_of_redirects() {
        use std::sync::atomic::Ordering;
        let mut counts = Vec::new();
        for tls in [TlsPolicy::Verify, off()] {
            let (port, served) = endless_redirects();
            let t = transport(&tls).expect("transport");
            t.execute(get(&format!("http://127.0.0.1:{port}/0"))).await.expect_err("endless");
            counts.push(served.load(Ordering::SeqCst));
        }
        assert_eq!(counts[0], counts[1], "same hop count with the policy on and off");
        assert_eq!(counts[0], MAX_REDIRECTS + 1, "the original request plus MAX_REDIRECTS hops");
    }

    /// Bug this prevents: a redirect loop, or a redirect to a `file:` URL, reported as a refused
    /// connection to port 0 — network advice for a server's answer, and retried as though the
    /// network might clear it. Each is its own refusal, which names where it was pointed.
    #[tokio::test]
    async fn a_redirect_chain_fjo_will_not_follow_is_its_own_refusal() {
        let (port, _) = endless_redirects();
        let t = ReqwestTransport::new("forgejo-core/test").expect("t");
        let err = t.execute(get(&format!("http://127.0.0.1:{port}/0"))).await.expect_err("loop");
        let ErrorKind::RedirectRefused { reason, location } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(reason, &RedirectRefusal::TooMany { limit: MAX_REDIRECTS });
        assert_eq!(location, &format!("http://127.0.0.1:{port}/{}", MAX_REDIRECTS + 1));
        assert_eq!(err.exit_code(), 1);

        let (port, seen) = recording_server(302, "file:///etc/passwd?token=s3cret");
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let err = t.execute(req).await.expect_err("not http");
        let ErrorKind::RedirectRefused { reason, location } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(reason, &RedirectRefusal::NotHttp { scheme: "file".to_owned() });
        assert_eq!(location, "file:///etc/passwd?token=<redacted>");
        assert_eq!(seen.lock().expect("log").len(), 1);
    }

    async fn fetch(tls: &TlsPolicy, port: u16) -> Result<Response> {
        let t = transport(tls).expect("transport");
        t.execute(get(&format!("http://127.0.0.1:{port}/start"))).await
    }

    /// Bug this prevents: a TLS failure other than an untrusted certificate (a handshake the
    /// server cut short, a protocol error, an alert such as `InternalError`) classified as `Tls`,
    /// which is never retried, so one blip failed an idempotent read a second attempt would have
    /// answered. Only a certificate or trust failure, the same on every attempt, is `Tls`.
    ///
    /// And the other way: a handshake the two ends can never agree on (no common protocol
    /// version, a handshake-failure alert, a reply that is not TLS, plain HTTP on a TLS port)
    /// was a retried `Connect`, so every attempt met the same refusal and the advice was about
    /// the network. Those are `Tls`, never retried, with advice about TLS.
    #[test]
    fn only_an_interrupted_handshake_is_retried() {
        use TlsProblem::*;
        let classes = [
            ("invalid peer certificate: unknownissuer", Some(UntrustedIssuer)),
            (
                "error:0a000086:ssl routines::certificate verify failed: self-signed certificate",
                Some(UntrustedIssuer),
            ),
            ("invalid peer certificate: expired", Some(Certificate)),
            // The server's alerts about the certificate this end did not present.
            ("received fatal alert: certificaterequired", Some(ClientCertificate)),
            ("received fatal alert: badcertificate", Some(ClientCertificate)),
            ("error:0a000412:ssl routines::sslv3 alert bad certificate", Some(ClientCertificate)),
            (
                "error:0a00045c:ssl routines::tlsv13 alert certificate required",
                Some(ClientCertificate),
            ),
            ("tls handshake eof: invalid peer certificate: notvalidforname", Some(Certificate)),
            ("received corrupt message of type invalidcontenttype", Some(Plaintext)),
            ("received fatal alert: handshakefailure", Some(Handshake)),
            ("received fatal alert: protocolversion", Some(Handshake)),
            ("tls: peer is incompatible: protocol version", Some(Handshake)),
            ("peer is incompatible: nocipherSuitesInCommon", Some(Handshake)),
            ("received corrupt message of type messagetoolarge", Some(Handshake)),
            ("tls handshake eof", None),
            (
                "client error (connect): tls handshake: connection reset by peer (os error 104)",
                None,
            ),
            ("tls: unexpected eof while reading", None),
            ("connection closed before message completed", None),
            ("received fatal alert: internalerror", None),
            ("connection refused (os error 111)", None),
        ];
        for (chain, want) in classes {
            assert_eq!(tls_problem(&chain.to_ascii_lowercase()), want, "{chain}");
        }
    }

    /// End to end: a server that answers the ClientHello in plain HTTP is a `Tls` failure that
    /// says so, and the retry policy does not repeat it.
    #[tokio::test]
    async fn a_plain_http_server_on_a_tls_port_is_tls_and_not_retried() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut hello = [0u8; 512];
                let _ = stream.read(&mut hello);
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let t = ReqwestTransport::new("forgejo-core/test").expect("transport");
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("plain");
        let ErrorKind::Tls { problem, host, .. } = err.kind() else { panic!("{:?}", err.kind()) };
        assert_eq!(
            (*problem, host.as_str()),
            (TlsProblem::Plaintext, &*format!("127.0.0.1:{port}"))
        );
        let policy = crate::http::retry::RetryPolicy::default();
        let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
        assert!(!decision.is_retry(), "{decision:?}");
    }

    /// A refused connection sent nothing, and one that closes once the request is in may have
    /// been sent anything: what decides whether a repeated `DELETE`'s 404 means it worked.
    #[tokio::test]
    async fn only_a_connection_that_never_opened_sent_nothing() {
        use std::io::Read;
        let t = ReqwestTransport::new("forgejo-core/test").expect("transport");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a connection");
            let _ = stream.read(&mut [0u8; 512]);
        });
        let url = format!("http://127.0.0.1:{port}/");
        let lost = t.execute(get(&url)).await.expect_err("no answer");
        assert!(!lost.never_sent(), "{lost:?}");
        // The listener is gone with its thread, so nothing answers there now.
        server.join().expect("the server");
        let refused = t.execute(get(&url)).await.expect_err("refused");
        assert!(refused.never_sent(), "{refused:?}");
    }

    /// Bug this prevents: a download whose connection broke reported as a failed local file
    /// operation (exit 1), with advice to look for disk space.
    #[tokio::test]
    async fn a_body_that_stops_partway_is_a_network_failure() {
        use std::io::{Read, Write};
        let t = ReqwestTransport::new("forgejo-core/test").expect("transport");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for (length, body) in
                [("Content-Length: 100", "half"), ("Transfer-Encoding: chunked", "64\r\nhalf")]
            {
                let (mut stream, _) = listener.accept().expect("a connection");
                let _ = stream.read(&mut [0u8; 512]);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\n{length}\r\n\r\n{body}");
            }
        });
        for _ in 0..2 {
            let head = t.execute(get(&format!("http://127.0.0.1:{port}/"))).await.expect("a head");
            let cut = head.bytes().await.expect_err("a part of a body");
            assert!(matches!(cut.kind(), ErrorKind::BodyCut { .. }), "{cut:?}");
            assert_eq!(cut.exit_code(), 6);
        }
    }

    /// Bug this prevents: a connection that never finished opening reported as a timeout waiting
    /// for a response, whose advice says the request was sent and a write may have completed,
    /// when nothing was sent at all.
    #[tokio::test]
    async fn a_timeout_opening_the_connection_is_a_connect_phase_timeout() {
        // Accepts, then never answers the ClientHello: the TLS handshake, part of opening the
        // connection, runs into the connect timeout.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(4).flatten().collect();
            std::thread::sleep(Duration::from_secs(5));
            drop(held);
        });
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(200))
            .build()
            .expect("client");
        let t = ReqwestTransport::from_client(client);
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("timeout");
        match err.kind() {
            ErrorKind::Timeout { phase, .. } => assert_eq!(*phase, Phase::Connect),
            other => panic!("{other:?}"),
        }
        let rendered = crate::error::render::render(&err, crate::error::render::Color::Never);
        assert!(rendered.contains("nothing was sent"), "{rendered}");
    }

    /// The same, end to end: a listener that closes every connection before answering the
    /// ClientHello is a `Connect` failure, which the retry policy repeats for an idempotent read.
    #[tokio::test]
    async fn a_server_closing_during_the_handshake_is_a_retryable_connect_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(stream);
            }
        });
        let t = ReqwestTransport::new("forgejo-core/test").expect("transport");
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("closed");
        assert!(matches!(err.kind(), ErrorKind::Connect { .. }), "{:?}", err.kind());
        let policy = crate::http::retry::RetryPolicy::default();
        let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
        assert!(decision.is_retry(), "{decision:?}");
    }

    /// Bug this prevents: the request URL, which reqwest's own message carries, steering the
    /// classification. A repository named `certificate-manager` whose connection was reset was
    /// read as a certificate failure, never retried, with advice about the trust store; one named
    /// like a proxy was read as a proxy failure. Only the error's causes are read.
    #[tokio::test]
    async fn the_request_url_never_decides_what_a_transport_failure_was() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(stream);
            }
        });
        let t = ReqwestTransport::new("forgejo-core/test").expect("transport");
        for path in [
            "api/v1/repos/o/certificate-manager",
            "api/v1/repos/o/unknownissuer-self-signed",
            "api/v1/repos/o/proxy",
        ] {
            let url = format!("https://127.0.0.1:{port}/{path}");
            let err = t.execute(get(&url)).await.expect_err("closed");
            assert!(matches!(err.kind(), ErrorKind::Connect { .. }), "{path}: {:?}", err.kind());
            let policy = crate::http::retry::RetryPolicy::default();
            let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
            assert!(decision.is_retry(), "{path}: {decision:?}");
        }
    }

    #[test]
    fn only_the_same_origin_or_an_https_upgrade_of_the_host_is_followed() {
        assert!(may_follow(&u("https://git.example.org/a"), &u("https://git.example.org:443/b")));
        assert!(may_follow(&u("http://git.example.org/a"), &u("https://git.example.org/b")));
        assert!(!may_follow(&u("http://git.example.org:8080/a"), &u("https://git.example.org/b")));
        assert!(may_follow(
            &u("http://git.example.org:8080/a"),
            &u("https://git.example.org:8080/")
        ));
        assert!(!may_follow(&u("http://git.example.org/a"), &u("https://git.example.org:8443/b")));
        assert!(!may_follow(&u("http://git.example.org:8080/a"), &u("https://git.example.org:9/")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("http://git.example.org/b")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("https://git.example.org:8443/")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("https://cdn.example.net/x")));
    }

    /// Bug this prevents: `--insecure-skip-tls-verify` following a redirect to another host with
    /// certificate checks still off, extending the relaxation — and the token — to a host the
    /// user never named. `localhost` and `127.0.0.1` are different origins, which is the point.
    #[tokio::test]
    async fn with_verification_off_a_redirect_to_another_origin_is_refused() {
        let port = redirecting_server("http://localhost:{port}/next");
        let err = fetch(&off(), port).await.expect_err("refused");
        let ErrorKind::InsecureRedirectRefused { from, to } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(from, &format!("http://127.0.0.1:{port}"));
        assert_eq!(to, &format!("http://localhost:{port}"));

        // With verification on, the same redirect is followed as before.
        let ok = fetch(&TlsPolicy::Verify, port).await.expect("followed");
        assert_eq!(ok.status, 200);
    }

    #[tokio::test]
    async fn with_verification_off_a_redirect_within_the_instance_is_followed() {
        let port = redirecting_server("http://127.0.0.1:{port}/next");
        let ok = fetch(&off(), port).await.expect("same origin");
        assert_eq!(ok.status, 200);
    }

    /// One request as a [`recording_server`] read it.
    #[derive(Debug, Clone)]
    struct Seen {
        /// `GET /next?x=1`: the method and the request target.
        line: String,
        /// Header names lowercased.
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }
    }

    /// A plain-HTTP server on `127.0.0.1` that answers `/start` with `status` and `Location:
    /// location` (`{port}` filled in) and anything else with `200` and a `payload` body,
    /// recording every request it reads. `localhost:{port}` reaches the same server under
    /// another origin, which is how a test redirects "to another host" without a second one.
    fn recording_server(
        status: u16,
        location: &'static str,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut headers = Vec::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    if let Some((n, v)) = line.trim_end().split_once(':') {
                        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                    line.clear();
                }
                let len = headers
                    .iter()
                    .find(|(n, _)| n == "content-length")
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let target = first.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
                let start = target.contains("/start");
                log.lock().expect("log").push(Seen {
                    line: target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                });
                let reply = if start {
                    let to = location.replace("{port}", &port.to_string());
                    format!(
                        "HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload"
                        .to_owned()
                };
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    /// The request fjo sends to an instance: a token, a one-time code, `Sudo` as a header and as
    /// a query parameter, a configured or `-H` header, and the standard headers a download needs.
    fn credentialed(method: Method, port: u16, body: OutBody) -> HttpRequest {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "token s3cret"),
            ("x-forgejo-otp", "123456"),
            ("sudo", "bob"),
            ("x-configured", "from-config"),
            ("accept", "application/octet-stream"),
            ("range", "bytes=0-"),
        ] {
            headers.insert(name, value.parse().expect("header value"));
        }
        HttpRequest {
            method,
            url: u(&format!("http://127.0.0.1:{port}/start?sudo=bob&page=2")),
            headers,
            body,
            timeout: None,
            instance: None,
            signer: None,
            redirects: Redirects::Anywhere,
        }
    }

    async fn follow(
        tls: &TlsPolicy,
        req: HttpRequest,
        seen: &std::sync::Mutex<Vec<Seen>>,
    ) -> (Response, Seen) {
        let t = transport(tls).expect("transport");
        let resp = t.execute(req).await.expect("followed");
        let last = seen.lock().expect("log").last().cloned().expect("a request reached it");
        (resp, last)
    }

    /// Bug this prevents: a redirect to another host (an S3 or CDN release download) carrying
    /// `X-Forgejo-OTP`, `Sudo`, a configured header and a query-style `sudo` with it. reqwest
    /// drops only `Authorization` and `Cookie`; every other credential fjo added went along.
    /// The download itself must still arrive.
    #[tokio::test]
    async fn a_redirect_to_another_origin_carries_no_credential_and_still_delivers() {
        let (port, seen) =
            recording_server(302, "http://localhost:{port}/next?sudo=bob&X-Amz-Signature=abc");
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let (resp, seen) = send_in("", req, port, &seen).await;
        let hop = seen.last().expect("followed");

        let resp = resp.expect("followed");
        assert_eq!(resp.status, 200);
        assert_eq!(&resp.bytes().await.expect("body")[..], b"payload");
        assert_eq!(hop.header("host"), Some(format!("localhost:{port}").as_str()));
        for credential in ["authorization", "x-forgejo-otp", "sudo", "x-configured", "cookie"] {
            assert_eq!(hop.header(credential), None, "{credential} reached another origin");
        }
        assert_eq!(hop.header("accept"), Some("application/octet-stream"));
        assert_eq!(hop.header("range"), Some("bytes=0-"));
        assert!(hop.header("referer").is_none(), "the instance URL named to another origin");
        assert_eq!(hop.line, "GET /next?X-Amz-Signature=abc", "sudo= dropped, the CDN's kept");
    }

    /// The instance at `base` on a [`recording_server`]'s port.
    fn root(port: u16, base: &str) -> Option<InstanceRoot> {
        Some(InstanceRoot::parse(&format!("http://127.0.0.1:{port}{base}")).expect("a base"))
    }

    /// `req` sent for the instance at `base`, and every request the server read.
    async fn send_in(
        base: &str,
        mut req: HttpRequest,
        port: u16,
        seen: &std::sync::Mutex<Vec<Seen>>,
    ) -> (Result<Response>, Vec<Seen>) {
        req.instance = root(port, base);
        let t = ReqwestTransport::new("forgejo-core/test").expect("t");
        let resp = t.execute(req).await;
        (resp, seen.lock().expect("log").clone())
    }

    /// Bug this prevents: "off the instance" read as "off the origin", so on a subpath install
    /// (`example.org/forgejo`) a redirect to another application on the same host
    /// (`example.org/other-app`) went with the token.
    #[tokio::test]
    async fn a_redirect_out_of_a_subpath_install_is_off_the_instance() {
        for (location, kept) in [
            ("/other-app/next?sudo=bob", false),
            ("/forgejo-admin/next?sudo=bob", false),
            ("/forgejo/next?sudo=bob", true),
        ] {
            let (port, seen) = recording_server(302, location);
            let mut req = credentialed(Method::GET, port, OutBody::Empty);
            req.url = u(&format!("http://127.0.0.1:{port}/forgejo/start?sudo=bob"));
            let (resp, seen) = send_in("/forgejo", req, port, &seen).await;
            let hop = seen.last().expect("followed");

            assert_eq!(resp.expect("followed").status, 200, "{location}");
            for credential in ["authorization", "x-forgejo-otp", "sudo", "x-configured"] {
                assert_eq!(hop.header(credential).is_some(), kept, "{location}: {credential}");
            }
            let sent = if kept { location } else { location.trim_end_matches("?sudo=bob") };
            assert_eq!(hop.line, format!("GET {sent}"), "{location}");
        }
    }

    /// Bug this prevents: every pair of the original URL stripped from a redirect off the
    /// instance, so a signed CDN URL that happened to share one (`page=2`) arrived without it
    /// and its signature no longer matched. Only the credential's own pairs are fjo's to keep back.
    #[tokio::test]
    async fn off_the_instance_only_the_credential_query_is_stripped() {
        let location = "http://localhost:{port}/next?page=2&sudo=bob&sudo=eve&X-Amz-Signature=abc";
        let (port, seen) = recording_server(302, location);
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let (_, seen) = send_in("", req, port, &seen).await;
        assert_eq!(seen[1].line, "GET /next?page=2&X-Amz-Signature=abc");
    }

    /// The same redirect within the instance keeps everything, under both TLS policies.
    #[tokio::test]
    async fn a_redirect_within_the_origin_keeps_every_credential() {
        for tls in [TlsPolicy::Verify, off()] {
            let (port, seen) = recording_server(302, "/next?sudo=bob&page=2");
            let req = credentialed(Method::GET, port, OutBody::Empty);
            let (resp, hop) = follow(&tls, req, &seen).await;

            assert_eq!(resp.status, 200, "{tls:?}");
            for (name, value) in [
                ("authorization", "token s3cret"),
                ("x-forgejo-otp", "123456"),
                ("sudo", "bob"),
                ("x-configured", "from-config"),
            ] {
                assert_eq!(hop.header(name), Some(value), "{tls:?}: {name}");
            }
            assert_eq!(hop.line, "GET /next?sudo=bob&page=2", "{tls:?}");
        }
    }

    /// Method and body across a redirect: `303` becomes a `GET` without the body, and any other
    /// repeats the method and the body.
    #[tokio::test]
    async fn a_redirect_keeps_or_drops_the_method_and_body_by_status() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"a":1}"#),
        };
        for (status, location, line, body, content_type) in [
            (303, "/next", "GET /next", "", None),
            (307, "/next", "POST /next", r#"{"a":1}"#, Some("application/json")),
        ] {
            let (port, seen) = recording_server(status, location);
            let req = credentialed(Method::POST, port, json());
            let (resp, hop) = follow(&TlsPolicy::Verify, req, &seen).await;

            assert_eq!(resp.status, 200, "{status} {location}");
            assert_eq!(hop.line, line, "{status} {location}");
            assert_eq!(hop.body, body, "{status} {location}");
            if let Some(mime) = content_type {
                assert_eq!(hop.header("content-type"), Some(mime), "{status} {location}");
            }
        }
    }

    /// The request of a login that signs, to the API of the instance at `base`.
    fn signing(method: Method, port: u16, base: &str, body: OutBody) -> HttpRequest {
        let mut req = credentialed(method, port, body);
        req.headers.remove("authorization");
        req.url = u(&format!("http://127.0.0.1:{port}{base}/api/v1/start?page=2"));
        req.signer = Some(Arc::new(sign::tests::test_signer()));
        req
    }

    /// Bug this prevents: a signature sent on to wherever a redirect leads. It goes to the
    /// instance's API and nowhere else: not another host, not another application or instance on
    /// the same address.
    #[tokio::test]
    async fn a_redirect_off_the_instance_goes_on_unsigned() {
        for location in
            ["/forgejo2/api/v1/next", "/api/v1/next", "http://localhost:{port}/forgejo/api/v1/next"]
        {
            let (port, seen) = recording_server(302, location);
            let req = signing(Method::GET, port, "/forgejo", OutBody::Empty);
            let (resp, seen) = send_in("/forgejo", req, port, &seen).await;

            assert_eq!(resp.expect("followed").status, 200, "{location}");
            assert_eq!(seen.len(), 2, "{location}");
            sign::tests::verify("get /api/v1/start?page=2", |n| seen[0].header(n));
            assert_eq!(seen[1].header("signature"), None, "{location}");
            assert_eq!(seen[1].header("digest"), None, "{location}");
        }
    }

    /// Bug this prevents: a server choosing, with a redirect, what the user's key signs. It can
    /// pass a signature on to another Forgejo that has the same key, which reads the same path,
    /// query and `Host` from it.
    #[tokio::test]
    async fn a_signed_request_is_never_signed_again_for_what_the_server_chose() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(b"{}"),
        };
        for (method, status, location) in [
            (Method::GET, 302, "/api/v1/user/emails"),
            (Method::GET, 302, "/api/v1/start?page=3"),
            (Method::GET, 302, "/api/v1/start"),
            (Method::GET, 302, "/attachments/next"),
            (Method::POST, 303, "/api/v1/next"),
            (Method::POST, 307, "/api/v1/next"),
            (Method::POST, 307, "/api/v1/start/?page=2"),
            (Method::DELETE, 307, "/api/v1/start/?page=2"),
        ] {
            let (port, seen) = recording_server(status, location);
            let body = if method == Method::POST { json() } else { OutBody::Empty };
            let req = signing(method.clone(), port, "", body);
            let (resp, seen) = send_in("", req, port, &seen).await;

            let e = resp.expect_err(location);
            let ErrorKind::RedirectRefused { reason, location: to } = e.kind() else {
                panic!("{location}: {e:?}")
            };
            assert_eq!(reason, &RedirectRefusal::Signed { renamed: None }, "{location}");
            assert!(to.ends_with(location), "{to}");
            assert_eq!(seen.len(), 1, "{method} {location}");
        }
    }

    /// The two redirects that ask for the same thing again are still followed, and signed for
    /// where they lead.
    #[tokio::test]
    async fn a_signed_read_follows_a_slash_and_an_upgrade_to_https() {
        let (port, seen) = recording_server(301, "/api/v1/start?page=2");
        let mut req = signing(Method::GET, port, "", OutBody::Empty);
        req.url = u(&format!("http://127.0.0.1:{port}/api/v1/start/?page=2"));
        let e = send_in("", req, port, &seen).await.0.expect_err("the server never stops");
        assert!(matches!(
            e.kind(),
            ErrorKind::RedirectRefused { reason: RedirectRefusal::Signed { .. }, .. }
        ));
        let log = seen.lock().expect("log").clone();
        assert_eq!(log.len(), 2, "{log:?}");
        sign::tests::verify("get /api/v1/start/?page=2", |n| log[0].header(n));
        sign::tests::verify("get /api/v1/start?page=2", |n| log[1].header(n));

        let req = signing(Method::GET, 1, "", OutBody::Empty);
        for (from, to, same) in [
            ("http://h/api/v1/a?x=1", "https://h/api/v1/a?x=1", true),
            ("http://h/api/v1/a?x=1", "https://h/api/v1/b?x=1", false),
            ("http://h/api/v1/a?x=1", "https://h/api/v1/a?x=2", false),
            ("https://h/api/v1/a", "https://h/api/v1/a/", true),
            ("https://h/api/v1/a", "https://h/api/v1/a//", false),
            ("https://h/api/v1/a", "https://h/api/v1/a", false),
        ] {
            assert_eq!(same_request(&req, &u(from), &u(to)), same, "{from} {to}");
        }
    }

    /// A renamed repository is told from any other redirect, and by its new name alone.
    #[test]
    fn a_renamed_repository_is_known_by_its_new_name() {
        let on = InstanceRoot::parse("https://h/f").expect("a root");
        let new = |from: &str, to: &str| {
            let at = |p: &str| u(&format!("https://h/f/api/v1{p}"));
            renamed(&on, &at(from), &at(to)).map(|slug| slug.to_string())
        };
        assert_eq!(new("/repos/o/r", "/repos/o/new").as_deref(), Some("o/new"));
        assert_eq!(new("/repos/o/r?a=1", "/repos/p/new?a=1").as_deref(), Some("p/new"));
        assert_eq!(new("/repos/o/r/pulls/3?a=1", "/repos/p/r/pulls/3?a=1").as_deref(), Some("p/r"));
        for (from, to) in [
            ("/repos/o/r/pulls/3", "/repos/o/new/issues/3"),
            ("/repos/o/r?a=1", "/repos/o/new"),
            ("/repos/o/r", "/repos/o/r/keys"),
            ("/users/o", "/users/p"),
        ] {
            assert_eq!(new(from, to), None, "{from} {to}");
        }
    }

    /// Bug this prevents: a request that takes a redirect as its answer sent on all the same,
    /// signed again or stripped, because the instance has settings of its own.
    #[tokio::test]
    async fn a_request_that_follows_no_redirect_is_signed_and_sent_once() {
        for location in ["/api/v1/next", "http://localhost:{port}/next"] {
            let (port, seen) = recording_server(303, location);
            let mut req = signing(Method::PUT, port, "", OutBody::Empty);
            req.redirects = Redirects::Never;
            let (resp, seen) = send_in("", req, port, &seen).await;

            assert_eq!(resp.expect("the redirect").status, 303, "{location}");
            assert_eq!(seen.len(), 1, "{location}");
            sign::tests::verify("put /api/v1/start?page=2", |n| seen[0].header(n));
        }
    }

    /// Bug this prevents: the answer to a signed request used although the server's clock shows
    /// that the signature did not count, a write's as much as a read's. An unsigned request has
    /// nothing to do with the clock.
    #[tokio::test]
    async fn an_answer_from_another_time_is_no_answer_to_a_signed_request() {
        for (method, signed) in [(Method::GET, true), (Method::POST, true), (Method::GET, false)] {
            // The answer's headers follow the location: a date in them is one the server gave.
            let (port, seen) = recording_server(200, "x\r\nDate: Wed, 21 Oct 2015 07:28:00 GMT");
            let mut req = signing(method.clone(), port, "", OutBody::Empty);
            if !signed {
                req.signer = None;
            }
            let (resp, seen) = send_in("", req, port, &seen).await;
            assert_eq!(seen.len(), 1, "{method}");
            match resp {
                Ok(_) => assert!(!signed, "{method}"),
                Err(e) => {
                    assert!(signed, "{method}: {e:?}");
                    let ErrorKind::SignatureClock { ahead_secs, .. } = e.kind() else {
                        panic!("{e:?}")
                    };
                    assert!(*ahead_secs < -300_000_000, "{ahead_secs}");
                }
            }
        }
    }

    /// Bug this prevents: `Sudo` or a one-time code added to a signed request without the
    /// signature covering it, and a file name with a space signed as it is written in the URL,
    /// not as Forgejo routes it.
    #[tokio::test]
    async fn a_signature_covers_who_the_request_acts_as_and_the_decoded_path() {
        let (port, seen) = recording_server(302, "/unused");
        let mut req = signing(Method::GET, port, "", OutBody::Empty);
        req.url =
            u(&format!("http://127.0.0.1:{port}/api/v1/repos/o/r/contents/a%20b%2Fc?ref=x%20y"));
        let (resp, seen) = send_in("", req, port, &seen).await;

        assert_eq!(resp.expect("answered").status, 200);
        let value = seen[0].header("signature").expect("signed");
        assert!(value.contains("host sudo x-forgejo-otp\""), "{value}");
        sign::tests::verify("get /api/v1/repos/o/r/contents/a b/c?ref=x%20y", |n| {
            seen[0].header(n)
        });
    }

    /// Bug this prevents: a write answered with a redirect to another host repeating its body
    /// there. The headers stayed behind, but the body is the request — `secret set` sends the
    /// secret's value in it. A redirect that would carry a body off the instance is refused.
    #[tokio::test]
    async fn a_body_is_never_repeated_off_the_instance() {
        let secret = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"data":"hunter2"}"#),
        };
        for (status, method) in
            [(307, Method::PUT), (308, Method::POST), (301, Method::PUT), (302, Method::DELETE)]
        {
            let (port, seen) = recording_server(status, "http://localhost:{port}/next");
            let req = credentialed(method.clone(), port, secret());
            let (resp, seen) = send_in("", req, port, &seen).await;

            let e = resp.expect_err("refused");
            assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { .. }), "{e:?}");
            assert_eq!(seen.len(), 1, "{status} {method}: followed to {:?}", seen.last());
            assert!(seen[0].body.contains("hunter2"), "the instance got the body");
        }
    }

    fn get(url: &str) -> HttpRequest {
        HttpRequest {
            method: Method::GET,
            url: u(url),
            headers: HeaderMap::new(),
            body: OutBody::Empty,
            timeout: None,
            instance: None,
            signer: None,
            redirects: Redirects::Anywhere,
        }
    }

    #[tokio::test]
    async fn fake_matches_on_method_and_path_ignoring_query() {
        let t =
            FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::json(200, r#"{"id":1}"#));
        let r = t.execute(get("https://h/api/v1/user?page=2")).await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(&r.bytes().await.unwrap()[..], br#"{"id":1}"#);
        assert_eq!(t.calls()[0].query_param("page"), Some("2"));
    }

    /// An unmatched route must say what *was* registered. The alternative — a bare 404 — sends
    /// you hunting through client code for a bug that is a typo in the test.
    #[tokio::test]
    async fn unmatched_route_names_the_registered_routes() {
        let t = FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::new(200));
        let e = t.execute(get("https://h/api/v1/orgs")).await.unwrap_err();
        let msg = format!("{:?}", e.kind());
        assert!(msg.contains("/api/v1/orgs"), "{msg}");
        assert!(msg.contains("GET /api/v1/user"), "{msg}");
    }

    #[tokio::test]
    async fn sequences_advance_then_repeat_the_last() {
        let t = FakeTransport::new().on_sequence(
            Method::GET,
            "/p",
            vec![Canned::text(200, "a"), Canned::text(200, "b")],
        );
        for expect in ["a", "b", "b"] {
            let r = t.execute(get("https://h/p")).await.unwrap();
            assert_eq!(String::from_utf8(r.bytes().await.unwrap().to_vec()).unwrap(), expect);
        }
    }

    /// A stdin body cannot be replayed; the retry loop keys off exactly this, and getting it
    /// wrong sends a truncated body on attempt two.
    #[test]
    fn stdin_bodies_are_not_replayable() {
        let stream = |src| OutBody::Stream {
            mime: "application/octet-stream".into(),
            src,
            progress: Progress::default(),
        };
        assert!(OutBody::Empty.is_replayable());
        assert!(stream(Source::Path("/tmp/x".into())).is_replayable());
        assert!(stream(Source::Bytes(vec![1, 2, 3])).is_replayable());
        assert!(!stream(Source::Stdin).is_replayable());
    }

    #[test]
    fn debug_of_a_request_redacts_the_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::AUTHORIZATION, "token s3cret-value-here".parse().unwrap());
        let req = HttpRequest {
            method: Method::GET,
            url: u("https://h/api/v1/user?token=s3cret-value-here"),
            headers,
            body: OutBody::Bytes {
                mime: "application/json".into(),
                data: Bytes::from_static(b"{}"),
            },
            timeout: None,
            instance: None,
            signer: None,
            redirects: Redirects::Anywhere,
        };
        let d = format!("{req:?}");
        assert!(!d.contains("s3cret"), "{d}");
    }

    #[test]
    fn host_extraction_handles_ports_credentials_and_subpaths() {
        assert_eq!(host_of("https://git.example.org/api/v1/user"), "git.example.org");
        assert_eq!(host_of("http://localhost:3000/api/v1"), "localhost:3000");
        assert_eq!(host_of("https://a:b@git.example.org/x"), "git.example.org");
        // Bug this prevents: the part of a password after an `@` named as the host.
        assert_eq!(host_of("https://u:P@ssW0rdQ@git.example.org/x"), "git.example.org");
        assert_eq!(split_port("localhost:3000"), ("localhost".to_owned(), 3000));
        assert_eq!(split_port("git.example.org"), ("git.example.org".to_owned(), 0));
        assert_eq!(split_port("[::1]:3000"), ("[::1]".to_owned(), 3000));
        assert_eq!(split_port("host:junk"), ("host:junk".to_owned(), 0));
    }
}
