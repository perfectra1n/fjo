//! A bound on how long each request may take, for a loop that must end on time.
//!
//! The transport sets no whole-request timeout by default (a release-asset download or a large
//! clone can legitimately take minutes), so a server that accepts a connection and never answers
//! would hang a caller forever. A loop with a deadline of its own (`fjo notification watch`)
//! holds a [`Bounded`] guard while it runs. Each request this thread sends meanwhile, counted
//! from its first attempt and with its retries included, ends within `each` and never past
//! `until`: every attempt carries what is left of that time as its timeout
//! ([`HttpRequest::timeout`](super::transport::HttpRequest)), and the retry layer makes a retry
//! only when its wait and [`MIN_ATTEMPT`] still fit ([`may_retry`]).
//!
//! Per thread, as [`crate::error::render::spell_host_as`] is: a command runs on one thread, and
//! the generated operations build their requests where no caller can reach them, so the bound
//! is held for the time it applies rather than passed to every call.

use std::cell::Cell;
use std::marker::PhantomData;
use std::time::Duration;

use tokio::time::Instant;

/// One bound: each request at most `each`, and none past `until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bound {
    each: Duration,
    until: Option<Instant>,
}

thread_local! {
    static BOUND: Cell<Option<Bound>> = const { Cell::new(None) };
}

/// Bounds every request this thread prepares while it lives (see the module docs); dropping it
/// restores whatever bound was held before.
#[derive(Debug)]
#[must_use = "the bound lasts only while the guard is held"]
pub struct Bounded {
    previous: Option<Bound>,
    /// Not `Send`: the bound lives in this thread's slot, so a guard moved to another thread
    /// (a spawned task on a multi-threaded runtime) would restore that thread's slot instead,
    /// leaving this one bound for good and the other's overwritten.
    _this_thread: PhantomData<*const ()>,
}

/// Bound each request this thread prepares to `each`, and to end by `until` when given.
pub fn bound_requests(each: Duration, until: Option<Instant>) -> Bounded {
    let previous = BOUND.with(|b| b.replace(Some(Bound { each, until })));
    Bounded { previous, _this_thread: PhantomData }
}

impl Drop for Bounded {
    fn drop(&mut self) {
        BOUND.with(|b| b.set(self.previous));
    }
}

/// The least time an attempt is worth making with: a retry that would leave less than this
/// before the bound ends is not made, and the last real answer (a 429, a 503) is returned
/// instead of a timeout of a few milliseconds.
pub(crate) const MIN_ATTEMPT: Duration = Duration::from_secs(2);

/// When a request whose first attempt began at `started` must be done under the bound held:
/// `started + each`, or `until` when that is sooner. `None` without a bound.
fn end_of(started: Instant) -> Option<Instant> {
    let b = BOUND.with(Cell::get)?;
    // An instant the clock cannot count is never reached.
    let own = started.checked_add(b.each);
    match (own, b.until) {
        (Some(own), Some(until)) => Some(own.min(until)),
        (own, until) => own.or(until),
    }
}

/// Whether a retry of the request begun at `started`, waiting `after` first, may be made under
/// the bound held: only when at least [`MIN_ATTEMPT`] is left of the request's time
/// ([`end_of`]) once the wait is over. So one request, retries included, ends within `each` and
/// by `until`; a timeout that used up the bound is never retried, while a short one (the
/// connection not opening) is when there is time. Without a bound, the retry policy decides.
pub(crate) fn may_retry(started: Instant, after: Duration) -> bool {
    match end_of(started) {
        None => true,
        Some(end) => Instant::now()
            .checked_add(after)
            .and_then(|resumed| resumed.checked_add(MIN_ATTEMPT))
            .is_some_and(|needed| needed <= end),
    }
}

/// The timeout for an attempt, prepared now, of the request begun at `started`: the shorter of
/// the one the request asked for and what is left of its time under the bound held, if any
/// (zero once that has run out, so the attempt fails at once).
pub(crate) fn timeout_for(started: Instant, asked: Option<Duration>) -> Option<Duration> {
    let bound = end_of(started).map(|end| end.saturating_duration_since(Instant::now()));
    match (asked, bound) {
        (Some(asked), Some(bound)) => Some(asked.min(bound)),
        (asked, bound) => asked.or(bound),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[tokio::test(start_paused = true)]
    async fn each_request_has_its_own_time_and_none_runs_past_until() {
        let t0 = Instant::now();
        assert_eq!(timeout_for(t0, None), None, "no bound, no timeout");
        assert_eq!(timeout_for(t0, Some(S(5))), Some(S(5)));
        {
            let _outer = bound_requests(S(30), Some(t0 + S(40)));
            assert_eq!(timeout_for(t0, None), Some(S(30)));
            assert_eq!(timeout_for(t0, Some(S(5))), Some(S(5)), "a shorter asked timeout wins");
            tokio::time::advance(S(10)).await;
            // A retry of the request begun at t0 gets what is left of its 30s, not 30s more.
            assert_eq!(timeout_for(t0, None), Some(S(20)));
            // A request begun now has its own 30s, capped by `until`.
            assert_eq!(timeout_for(Instant::now(), None), Some(S(30)));
            tokio::time::advance(S(15)).await;
            assert_eq!(timeout_for(Instant::now(), None), Some(S(15)), "capped by until");
            {
                let _inner = bound_requests(S(2), None);
                assert_eq!(timeout_for(Instant::now(), None), Some(S(2)));
            }
            assert_eq!(timeout_for(Instant::now(), None), Some(S(15)), "the outer bound is back");
            tokio::time::advance(S(20)).await;
            assert_eq!(timeout_for(Instant::now(), None), Some(Duration::ZERO), "past until");
        }
        assert_eq!(timeout_for(t0, None), None, "dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_needs_its_wait_and_a_minimum_attempt_to_fit() {
        let t0 = Instant::now();
        assert!(may_retry(t0, S(120)), "no bound: the retry policy decides");
        // No deadline: each request still ends within its 30s, retries included.
        let _each = bound_requests(S(30), None);
        assert!(!may_retry(t0, S(120)), "a Retry-After of two minutes");
        assert!(may_retry(t0, S(28)), "28s of waiting leaves the 2s an attempt needs");
        assert!(!may_retry(t0, S(29)), "29s would leave 1s, too little to be worth it");
        // A connect timeout after 10s used a third of the bound: a retry still fits.
        tokio::time::advance(S(10)).await;
        assert!(may_retry(t0, S(1)));
        // A timeout that used the whole bound is not retried.
        tokio::time::advance(S(20)).await;
        assert!(!may_retry(t0, Duration::ZERO));
        // `until` caps it too.
        let now = Instant::now();
        let _until = bound_requests(S(30), Some(now + S(10)));
        assert!(may_retry(now, S(8)));
        assert!(!may_retry(now, S(9)), "would leave 1s before until");
    }
}
