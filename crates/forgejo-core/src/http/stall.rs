//! The stall timeout (`http_timeout`): how long a request may go without moving in either
//! direction.
//!
//! Not `reqwest::ClientBuilder::read_timeout`, although it sounds like it: that clock starts with
//! the request and runs until the response head, a body being sent included, so a large upload
//! over a slow line was cut off in the middle, moving all the while. Here every piece of the body
//! the connection takes starts the clock again, and so does the end of it, from which the server
//! has the whole time for its answer. While the body's own source has nothing to give (a slow
//! program writing to fjo's standard input), nothing is waited for on the connection, and the
//! clock stands still.
//!
//! What the connection has taken may still be on its way. The operating system buffers it, up to a
//! few megabytes on a fast line, and takes more only once a good part of that is out, so a limit
//! of a few seconds can still be too short for a very slow one.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::time::Instant;

use crate::error::Phase;

/// The most of a body handed over at once: a body in memory is one large piece, whose sending
/// would otherwise count as a single step.
const PIECE: usize = 16 * 1024;

/// What a request is doing, and since when nothing has moved.
#[derive(Clone)]
struct Clock(Arc<Mutex<State>>);

#[derive(Clone, Copy)]
struct State {
    /// When something last moved. `None` while the body's source is being waited for.
    since: Option<Instant>,
    /// Still sending the body.
    sending: bool,
}

impl Clock {
    fn set(&self, since: Option<Instant>, sending: bool) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = State { since, sending };
    }

    fn get(&self) -> State {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

tokio::task_local! {
    /// Whether the request of this task is waiting for its connection to open, which decides
    /// whether anything of it can have been sent. Kept by [`Announced`].
    static OPENING: Arc<AtomicBool>;
}

/// `builder`, whose clients tell [`execute`] when a connection is open.
pub(crate) fn telling(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder.connector_layer(Announce)
}

#[derive(Clone)]
struct Announce;

impl<S> tower_layer::Layer<S> for Announce {
    type Service = Announced<S>;

    fn layer(&self, inner: S) -> Announced<S> {
        Announced(inner)
    }
}

/// A connector that keeps [`OPENING`] true from its call until the connection is open: resolved,
/// connected, through the proxy, the TLS handshake done.
#[derive(Clone)]
struct Announced<S>(S);

impl<R, S> tower_service::Service<R> for Announced<S>
where
    S: tower_service::Service<R>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, to: R) -> Self::Future {
        let mut opening = Box::pin(self.0.call(to));
        let mut waiting: Option<Arc<AtomicBool>> = None;
        Box::pin(poll_fn(move |cx| {
            // The request may get another connection, one that has become free, while this one is
            // opening. This goes on in a task of its own then, and says nothing of the request.
            let here = OPENING.try_with(Arc::clone).ok();
            let still = here.is_some();
            waiting = waiting.take().or(here);
            let answer = opening.as_mut().poll(cx);
            if let Some(waiting) = &waiting {
                waiting.store(still && !matches!(answer, Poll::Ready(Ok(_))), Ordering::Relaxed);
            }
            answer
        }))
    }
}

/// `request`, sent with `client`: `Err` with the phase it was in once nothing has moved for
/// `limit`.
pub(super) async fn execute(
    client: &reqwest::Client,
    mut request: reqwest::Request,
    limit: Duration,
) -> Result<reqwest::Result<reqwest::Response>, Phase> {
    let clock = Clock(Arc::new(Mutex::new(State { since: Some(Instant::now()), sending: false })));
    if let Some(body) = request.body_mut() {
        // A small body in memory is sent in one step, and stays one reqwest can send again over a
        // connection that turned out to be closed.
        if body.as_bytes().is_none_or(|b| b.len() > PIECE) {
            clock.set(Some(Instant::now()), true);
            let inner = std::mem::take(body);
            *body =
                reqwest::Body::wrap(Watched { inner, rest: Bytes::new(), clock: clock.clone() });
        }
    }
    let opening = Arc::new(AtomicBool::new(false));
    let answer = OPENING.scope(Arc::clone(&opening), client.execute(request));
    tokio::pin!(answer);
    loop {
        let state = clock.get();
        let due = state.since.unwrap_or_else(Instant::now) + limit;
        tokio::select! {
            biased;
            answer = &mut answer => return Ok(answer),
            () = tokio::time::sleep_until(due) => {
                let now = clock.get();
                if now.since.is_some_and(|since| since.elapsed() >= limit) {
                    return Err(match (opening.load(Ordering::Relaxed), now.sending) {
                        (true, _) => Phase::Connect,
                        (false, true) => Phase::Send,
                        (false, false) => Phase::Headers,
                    });
                }
            }
        }
    }
}

/// A body that says when the connection takes a piece of it.
struct Watched {
    inner: reqwest::Body,
    /// What is left of the piece `inner` gave last.
    rest: Bytes,
    clock: Clock,
}

impl Body for Watched {
    type Data = Bytes;
    type Error = reqwest::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, reqwest::Error>>> {
        if self.rest.is_empty() {
            self.clock.set(None, true);
            match ready!(Pin::new(&mut self.inner).poll_frame(cx)) {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => self.rest = data,
                    Err(trailers) => {
                        self.clock.set(Some(Instant::now()), false);
                        return Poll::Ready(Some(Ok(trailers)));
                    }
                },
                other => {
                    self.clock.set(Some(Instant::now()), false);
                    return Poll::Ready(other);
                }
            }
        }
        let take = self.rest.len().min(PIECE);
        let piece = self.rest.split_to(take);
        // The end may never be asked for once every byte is out.
        self.clock.set(Some(Instant::now()), !self.is_end_stream());
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
            && (self.inner.is_end_stream() || self.inner.size_hint().exact() == Some(0))
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.len() as u64;
        let inner = self.inner.size_hint();
        let mut hint = SizeHint::new();
        hint.set_lower(inner.lower().saturating_add(rest));
        if let Some(upper) = inner.upper().and_then(|u| u.checked_add(rest)) {
            hint.set_upper(upper);
        }
        hint
    }
}
