//! What every watch or follow loop shares: how often it polls, how long it may wait, the clock
//! that sleeps between polls, how it rides out a short outage, and how it says what changed.
//!
//! A loop is written once, in this shape:
//!
//! ```text
//! let mut ticker = Ticker::start(args.interval, args.timeout)?;
//! let mut outage = Outage::every(args.interval);
//! loop {
//!     if let Some(now) = outage.record(observe(api).await)? {
//!         // say what changed, and return once it has settled
//!     }
//!     match ticker.next(outage.asked_to_wait()).await {
//!         Tick::Poll => continue,
//!         Tick::TimedOut => return Err(still_pending(ticker.waited())),
//!     }
//! }
//! ```
//!
//! # The rules, and why each one
//!
//! * **It never spins.** [`Interval`] refuses anything under a second, so the worst case is one
//!   poll a second rather than a loop hammering the instance.
//! * **It is interruptible, with no handler.** No `SIGINT` handler is installed: Ctrl-C keeps its
//!   default disposition and ends the process at once, in a sleep or in a request, and the shell
//!   reports 130. A handler (tokio's `ctrl_c`) cannot be removed once installed, so every
//!   Ctrl-C after the loop — in a final report, a later prompt — would be swallowed or delayed
//!   until something polled for it.
//! * **Time is `tokio::time`**, so a test pauses the clock (`#[tokio::test(start_paused = true)]`)
//!   and the loop runs through hours of intervals at once, with no real sleep.
//! * **What a timeout means is the caller's.** [`Tick::TimedOut`] says only that the deadline
//!   came. A loop waiting for something to finish answers [`ErrorKind::StillPending`] (exit 8)
//!   with the command that resumes it; a loop that streams what happens (a notification watch)
//!   ends successfully.
//! * **A dry run of a write cannot wait.** The write the loop would wait on is withheld, so
//!   nothing it watches would ever change. A watch or follow *flag* is refused before the command
//!   runs by `cmd::policy`'s refused-flag table (`--follow` is there; a flag with another id, such
//!   as `--watch`, adds its own entry); [`Ticker::start`] refuses as well, as the backstop for a
//!   loop nothing in that table names. A leaf that only reads watches as usual under `--dry-run`: its dry run is just
//!   the read.
//!
//! [`ErrorKind::StillPending`]: forgejo_core::error::ErrorKind::StillPending

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use forgejo_core::error::{Error, ErrorKind, NotFound, Result, usage};
use tokio::time::Instant;

use crate::args::Refusal;
use crate::args::duration;

/// The shortest interval: one poll a second.
const MIN_INTERVAL: Duration = Duration::from_secs(1);
/// The longest interval: a loop that polls less than hourly is not watching.
const MAX_INTERVAL: Duration = Duration::from_secs(3_600);

/// Time between polls, `-i/--interval`: whole seconds from 1s to 1h.
///
/// Takes a bare number of seconds (`5`, as every `--interval` flag always has) or the duration
/// grammar (`5s`, `1m`, `1m30s`), rounded to the second. Displays as the duration grammar, which
/// parses back to the same value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval(Duration);

impl Interval {
    /// The time between polls.
    pub fn get(self) -> Duration {
        self.0
    }
}

impl FromStr for Interval {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let interval = seconds(s)?;
        if interval < MIN_INTERVAL {
            return Err(Refusal::new(format!(
                "an interval of {s:?} would poll in a tight loop; it must be at least 1s"
            )));
        }
        if interval > MAX_INTERVAL {
            return Err(Refusal::new(format!("an interval of {s:?} is too long; at most 1h")));
        }
        Ok(Self(interval))
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&span(self.0))
    }
}

/// How long to keep waiting, `--timeout`: `0` means until it finishes or is interrupted.
///
/// Takes a bare number of seconds (`600`, as a `--timeout SECONDS` flag does) or the duration
/// grammar (`10m`, `1h30m`), rounded to the second. Only a literal zero is no deadline: a
/// timeout under a second (`400ms`) is raised to one second, and [`Timeout::note`] says so,
/// rather than rounding to the zero that means waiting forever. Displays as `0` or the duration
/// grammar, either of which parses back to the same deadline, so a "resume" command can repeat
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeout {
    deadline: Option<Duration>,
    /// Whether a timeout under a second was raised to one.
    raised: bool,
}

impl Timeout {
    /// No deadline: wait until it finishes, or Ctrl-C.
    pub const NEVER: Self = Self { deadline: None, raised: false };

    /// A deadline `d` from the start, for a default no flag spelled. `Duration::ZERO` is
    /// [`Timeout::NEVER`], as `--timeout 0` is.
    pub fn after(d: Duration) -> Self {
        Self { deadline: (!d.is_zero()).then_some(d), raised: false }
    }

    /// The deadline's distance, or `None` for [`Timeout::NEVER`].
    pub fn get(self) -> Option<Duration> {
        self.deadline
    }

    /// What to say on stderr when the wait starts: that a timeout under a second was raised to
    /// one. [`Ticker::start`] says it.
    pub fn note(self) -> Option<&'static str> {
        self.raised.then_some("a --timeout under a second waits 1s; only 0 waits with no deadline")
    }
}

impl FromStr for Timeout {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let (timeout, positive) = seconds_and_sign(s)?;
        Ok(match (timeout.is_zero(), positive) {
            (false, _) => Self { deadline: Some(timeout), raised: false },
            (true, true) => Self { deadline: Some(MIN_TIMEOUT), raised: true },
            (true, false) => Self::NEVER,
        })
    }
}

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.deadline {
            None => f.write_str("0"),
            Some(d) => f.write_str(&span(d)),
        }
    }
}

/// The shortest timeout that has a deadline.
const MIN_TIMEOUT: Duration = Duration::from_secs(1);

/// `s` as whole seconds: a bare number of seconds, or the duration grammar rounded to the second.
fn seconds(s: &str) -> std::result::Result<Duration, Refusal> {
    seconds_and_sign(s).map(|(d, _)| d)
}

/// [`seconds`], and whether `s` was more than zero before rounding (`400ms` rounds to 0 and is).
fn seconds_and_sign(s: &str) -> std::result::Result<(Duration, bool), Refusal> {
    let text = s.trim();
    if text.starts_with('-') {
        return Err(Refusal::new(format!("{s:?} is negative; a wait cannot be")));
    }
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse()
            .map(|n| (Duration::from_secs(n), n > 0))
            .map_err(|_| Refusal::new(format!("{s:?} is too many seconds")));
    }
    const NANOS: i128 = 1_000_000_000;
    let nanos = duration::parse_nanos(s)?;
    let too_long = || Refusal::new(format!("{s:?} is too long"));
    let rounded = nanos.checked_add(NANOS / 2).ok_or_else(too_long)? / NANOS;
    u64::try_from(rounded).map(|n| (Duration::from_secs(n), nanos > 0)).map_err(|_| too_long())
}

/// Whole seconds in the duration grammar, compact: `5s`, `1m30s`, `2h`.
fn span(d: Duration) -> String {
    duration::format_compact(i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// What a [`Ticker`] says after a wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// An interval has passed: poll again.
    Poll,
    /// The deadline has come: stop, and answer what a timeout means to this loop.
    TimedOut,
}

/// The least time each request of a poll is given; see [`request_bound`].
pub const MIN_REQUEST_TIME: Duration = Duration::from_secs(30);

/// How far past the deadline a poll that has started may run before its requests give up.
pub const DEADLINE_GRACE: Duration = Duration::from_secs(10);

/// How long each request of a poll may take: twice the interval, and at least
/// [`MIN_REQUEST_TIME`], so a slow instance still answers a watch that polls often.
pub fn request_bound(interval: Duration) -> Duration {
    interval.saturating_mul(2).max(MIN_REQUEST_TIME)
}

/// A watch loop's clock: it sleeps between polls and says when time is up.
#[derive(Debug)]
pub struct Ticker {
    interval: Duration,
    started: Instant,
    /// `None` without a timeout, or when the timeout is further away than the clock can count.
    deadline: Option<Instant>,
}

impl Ticker {
    /// Start the clock: the deadline is `timeout` from now, saying [`Timeout::note`] if it has
    /// one.
    ///
    /// A usage error under a dry run of a write, whose withheld write means nothing the loop
    /// watches would change (see the module docs).
    pub fn start(interval: Interval, timeout: Timeout) -> Result<Self> {
        if crate::session::previews_writes() {
            return Err(usage(
                "--dry-run cannot preview a wait: the write it waits on is withheld, so it would \
                 never finish. Run it without --dry-run.",
            ));
        }
        if let Some(note) = timeout.note() {
            super::warn(note);
        }
        let started = Instant::now();
        let deadline = timeout.get().and_then(|t| started.checked_add(t));
        Ok(Self { interval: interval.get(), started, deadline })
    }

    /// Sleep one interval, or `least` when that is longer ([`Outage::asked_to_wait`]), cut short
    /// by the deadline, then say whether to poll again.
    pub async fn next(&mut self, least: Option<Duration>) -> Tick {
        // Checked, as the deadline is: an instant the clock cannot count is never reached.
        let wake = Instant::now().checked_add(self.interval.max(least.unwrap_or_default()));
        match (self.deadline, wake) {
            (Some(deadline), Some(wake)) if wake < deadline => {
                tokio::time::sleep_until(wake).await;
                Tick::Poll
            }
            (Some(deadline), _) => {
                tokio::time::sleep_until(deadline).await;
                Tick::TimedOut
            }
            (None, Some(wake)) => {
                tokio::time::sleep_until(wake).await;
                Tick::Poll
            }
            (None, None) => std::future::pending().await,
        }
    }

    /// When the timeout runs out, if it does: for a loop that bounds its requests by it otherwise
    /// than [`Ticker::bound_requests`] does.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Bounds the requests of every poll while the answer is held.
    ///
    /// The transport has no whole-request timeout, so a server that never answers would hang the
    /// watch past any deadline. A request that gives up fails its poll, which [`Outage`] judges.
    pub fn bound_requests(&self) -> forgejo_core::http::Bounded {
        let until = self.deadline.and_then(|d| d.checked_add(DEADLINE_GRACE));
        forgejo_core::http::bound_requests(request_bound(self.interval), until)
    }

    /// How long since [`Ticker::start`]: what a "still pending after …" reports.
    pub fn waited(&self) -> Duration {
        self.started.elapsed()
    }
}

/// The least time a watch loop rides out failures in a row before it gives up with the last one.
pub const OUTAGE_GRACE: Duration = Duration::from_secs(300);

/// How many intervals an outage lasts at least, for a loop that polls so rarely that
/// [`OUTAGE_GRACE`] would be over by its second failure.
const OUTAGE_INTERVALS: u32 = 3;

/// How much of an outage a server can have asked for (`Retry-After`) before it counts as one: a
/// proxy that sends the header with every refusal would otherwise keep a loop going forever.
const MAX_EXCUSED: Duration = Duration::from_secs(3_600);

/// The text of a 404 from Go's own router, which Traefik answers with too.
const NO_ROUTE: &str = "404 page not found";

/// Consecutive failures of a watch loop's polls.
///
/// A watch left running for an hour will see a server restart or a dropped connection; ending
/// it then would lose the wait for a blip. Only failures that waiting can cure count (a network
/// error, a timeout, a 5xx, a rate limit): anything else (a refused token, a withheld dry-run
/// write) is returned at once, because polling again would get the same answer.
///
/// A 404, or an answer that is not JSON, is both: what a wrong name or address gets from the first
/// poll on, and what a proxy says while the server behind it restarts. So it counts once a poll
/// has answered, and ends a loop whose first poll it is. A 404 of Forgejo itself for the thing
/// watched, in a repository that is there, is neither: the thing is gone, and ends the loop.
#[derive(Debug)]
pub struct Outage {
    /// How often the loop polls.
    interval: Duration,
    /// How long failures in a row may last.
    grace: Duration,
    /// Whether any poll has succeeded.
    answered: bool,
    since: Option<Instant>,
    /// How much of the outage the server asked for (`Retry-After`), at most [`MAX_EXCUSED`]: a
    /// server that says when to come back is not down.
    asked: Duration,
    /// The latest failure of the outage under way, for a loop that ends inside it.
    last: Option<Error>,
}

impl Outage {
    /// For a loop that polls every `interval`: it gives up after [`OUTAGE_GRACE`] of failures, or
    /// three intervals of them when those are longer.
    pub fn every(interval: Interval) -> Self {
        let interval = interval.get();
        let grace = interval.saturating_mul(OUTAGE_INTERVALS).max(OUTAGE_GRACE);
        Self { interval, grace, answered: false, since: None, asked: Duration::ZERO, last: None }
    }

    /// For a loop that begins after what it polls was read once, so that even its first poll may
    /// fail as one in the middle of it.
    #[must_use]
    pub fn answered(self) -> Self {
        Self { answered: true, ..self }
    }

    /// `Some(value)` after a success. After a failure that may pass, `None` (warning once on
    /// stderr, on the first failure of an outage) until the failures have lasted the grace, then
    /// the error.
    pub fn record<T>(&mut self, result: Result<T>) -> Result<Option<T>> {
        let (interval, grace) = (self.interval, self.grace);
        self.record_with(result, |e| super::warn(&riding_out(e, interval, grace)))
    }

    /// Whether waiting may cure `e` (see the type's docs).
    fn may_pass(&self, e: &Error) -> bool {
        let unanswerable = || match e.not_found() {
            // What a router says, Forgejo's or a proxy's, and no handler of Forgejo does.
            Some(NotFound::Object) => {
                e.kind().server_message().is_some_and(|said| said.trim() == NO_ROUTE)
            }
            Some(_) => true,
            None => matches!(e.kind(), ErrorKind::Decode { .. }),
        };
        e.kind().is_transient() || (self.answered && unanswerable())
    }

    /// [`Outage::record`], with the warning a parameter for tests.
    fn record_with<T>(
        &mut self,
        result: Result<T>,
        warn: impl FnOnce(&Error),
    ) -> Result<Option<T>> {
        match result {
            Ok(value) => {
                self.answered = true;
                self.since = None;
                self.asked = Duration::ZERO;
                self.last = None;
                Ok(Some(value))
            }
            Err(e) if !self.may_pass(&e) => Err(e),
            Err(e) => {
                let now = Instant::now();
                let since = *self.since.get_or_insert_with(|| {
                    warn(&e);
                    now
                });
                if now.duration_since(since).saturating_sub(self.asked) >= self.grace {
                    return Err(e);
                }
                self.last = Some(e);
                let asked = self.asked_to_wait().unwrap_or_default();
                self.asked = self.asked.saturating_add(asked).min(MAX_EXCUSED);
                Ok(None)
            }
        }
    }

    /// How long the server asked to be left alone when it refused the last poll (`Retry-After`),
    /// at most [`MAX_INTERVAL`]: for [`Ticker::next`]. That time does not count as an outage, up to
    /// [`MAX_EXCUSED`] of it.
    pub fn asked_to_wait(&self) -> Option<Duration> {
        self.last.as_ref().and_then(asked_by)
    }

    /// The latest failure, when the last poll failed and was ridden out: what a loop that stops
    /// (on its timeout) inside an outage reports, rather than success it never saw.
    pub fn take_failure(&mut self) -> Option<Error> {
        self.last.take()
    }
}

/// How long `e` asks to be left alone, at most [`MAX_INTERVAL`].
fn asked_by(e: &Error) -> Option<Duration> {
    e.retry_after().map(|asked| asked.min(MAX_INTERVAL))
}

/// What a loop that polls every `interval` says when `e` begins an outage: how long until it polls
/// again, when the server named a time, and otherwise how long it goes on failing.
fn riding_out(e: &Error, interval: Duration, grace: Duration) -> String {
    match asked_by(e).filter(|asked| !asked.is_zero()) {
        Some(asked) => format!(
            "could not poll ({e}); still watching, and not asking again for {}, as the server asked",
            span(asked.max(interval))
        ),
        None => {
            format!("could not poll ({e}); still watching, for up to {} of failures", span(grace))
        }
    }
}

/// One watched thing as of one poll: what a loop compares across polls with [`changes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation<K> {
    /// What it is, stable across polls: a run's `(path, event)`, a check's context. Never the
    /// display name, which can change when a same-named sibling appears.
    pub key: K,
    /// What the line calls it in this poll.
    pub name: String,
    /// Its state word: `queued`, `in_progress`, `failure`, `pending`, ….
    pub outcome: String,
}

/// One line per observation whose state moved since the last poll: `ci.yml: in_progress →
/// failure`, or `ci.yml: queued` for one that was not there before. Matched by
/// [`Observation::key`], never by name.
pub fn changes<K: PartialEq>(before: &[Observation<K>], now: &[Observation<K>]) -> Vec<String> {
    now.iter()
        .filter_map(|s| match before.iter().find(|b| b.key == s.key) {
            Some(b) if b.outcome == s.outcome => None,
            Some(b) => Some(format!("{}: {} → {}", s.name, b.outcome, s.outcome)),
            None => Some(format!("{}: {}", s.name, s.outcome)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(s: &str) -> Interval {
        s.parse().unwrap()
    }

    fn timeout(s: &str) -> Timeout {
        s.parse().unwrap()
    }

    #[test]
    fn an_interval_is_bare_seconds_or_a_duration() {
        assert_eq!(interval("5").get(), Duration::from_secs(5));
        assert_eq!(interval("5s").get(), Duration::from_secs(5));
        assert_eq!(interval("1m30s").get(), Duration::from_secs(90));
        assert_eq!(interval("1h").get(), Duration::from_secs(3_600));
        assert_eq!(interval("1500ms").get(), Duration::from_secs(2));
    }

    /// Bug this prevents: a zero interval, which polls in a tight loop and looks like a
    /// client-side denial of service to the instance.
    #[test]
    fn interval_below_one_second_is_refused() {
        for bad in ["0", "0s", "400ms", "-5", "-1m", "61m", "3601", "", "5x"]
            .map(str::to_owned)
            .into_iter()
            .chain([format!("{}w", "9".repeat(400)), "9".repeat(20)])
        {
            let e = bad.parse::<Interval>().expect_err(&bad);
            assert_eq!(Error::from(e).exit_code(), 2, "{bad}");
        }
        let e = "0".parse::<Interval>().unwrap_err();
        assert!(e.to_string().contains("at least 1s"), "{e}");
    }

    #[test]
    fn timeout_zero_is_forever() {
        assert_eq!(timeout("0"), Timeout::NEVER);
        assert_eq!(timeout("0s"), Timeout::NEVER);
        assert_eq!(timeout("600").get(), Some(Duration::from_secs(600)));
        assert_eq!(timeout("10m").get(), Some(Duration::from_secs(600)));
        assert!("-1".parse::<Timeout>().is_err());
        assert!("ten".parse::<Timeout>().is_err());
        assert_eq!(Timeout::after(Duration::ZERO), Timeout::NEVER);
        assert_eq!(Timeout::after(Duration::from_secs(60)), timeout("1m"));
    }

    /// Bug this prevents: a wait too long to count panicking in the arithmetic instead of
    /// being refused, or, for a timeout the clock cannot reach, waiting with no deadline.
    #[tokio::test(start_paused = true)]
    async fn a_wait_too_long_to_count_is_refused_or_never_comes() {
        let nines = "9".repeat(400);
        for bad in
            [format!("{nines}w"), format!("{nines}w {nines}w"), "99999999999999999999".into()]
        {
            let e = bad.parse::<Timeout>().expect_err(&bad);
            assert_eq!(Error::from(e).exit_code(), 2, "{bad}");
            assert!(bad.parse::<Interval>().is_err(), "{bad}");
        }
        // The longest timeout that parses is further than the clock counts: no deadline, and
        // the ticker polls as usual rather than panicking.
        let far = timeout(&u64::MAX.to_string());
        assert_eq!(far.get(), Some(Duration::from_secs(u64::MAX)));
        let mut ticker = Ticker::start(interval("5"), far).unwrap();
        assert_eq!(ticker.next(None).await, Tick::Poll);
    }

    /// Bug this prevents: `--timeout 400ms` rounding to 0, which means no deadline, so a wait
    /// meant to give up at once waited forever. Only a literal zero is no deadline; any other
    /// timeout under a second is a second, said once when the wait starts.
    #[test]
    fn a_timeout_under_a_second_is_a_second_not_forever() {
        for short in ["400ms", "1ms", "1ns", "0.4s"] {
            let t = timeout(short);
            assert_eq!(t.get(), Some(Duration::from_secs(1)), "{short}");
            assert!(t.note().is_some_and(|n| n.contains("1s")), "{short}");
        }
        for exact in ["0", "0s", "0ms"] {
            assert_eq!(timeout(exact), Timeout::NEVER, "{exact}");
        }
        assert_eq!(timeout("1400ms").get(), Some(Duration::from_secs(1)));
        assert_eq!(timeout("1400ms").note(), None, "a second or more is rounded as it always was");
        assert_eq!(timeout("600").note(), None);
    }

    /// A "resume" command repeats the flags it was given, so each prints as it parses.
    #[test]
    fn interval_and_timeout_display_round_trips() {
        for s in ["5", "90", "1m", "1h", "59m59s"] {
            let i = interval(s);
            assert_eq!(interval(&i.to_string()), i, "{s} -> {i}");
        }
        assert_eq!(interval("90").to_string(), "1m30s");
        for s in ["0", "600", "1h30m", "2d"] {
            let t = timeout(s);
            assert_eq!(timeout(&t.to_string()), t, "{s} -> {t}");
        }
        assert_eq!(Timeout::NEVER.to_string(), "0");
        assert_eq!(timeout("600").to_string(), "10m");
    }

    #[tokio::test(start_paused = true)]
    async fn ticker_polls_every_interval() {
        let mut ticker = Ticker::start(interval("5"), Timeout::NEVER).unwrap();
        for n in 1..=1_000 {
            assert_eq!(ticker.next(None).await, Tick::Poll);
            assert_eq!(ticker.waited(), Duration::from_secs(5 * n));
        }
    }

    /// The last wait is cut short by the deadline rather than overshooting it by an interval.
    #[tokio::test(start_paused = true)]
    async fn ticker_times_out_at_the_deadline() {
        let mut ticker = Ticker::start(interval("4"), timeout("10")).unwrap();
        assert_eq!(ticker.next(None).await, Tick::Poll);
        assert_eq!(ticker.next(None).await, Tick::Poll);
        assert_eq!(ticker.next(None).await, Tick::TimedOut);
        assert_eq!(ticker.waited(), Duration::from_secs(10));
        // A deadline on an interval boundary is a timeout, not one more poll at the deadline.
        let mut ticker = Ticker::start(interval("5"), timeout("10")).unwrap();
        assert_eq!(ticker.next(None).await, Tick::Poll);
        assert_eq!(ticker.next(None).await, Tick::TimedOut);
        assert_eq!(ticker.waited(), Duration::from_secs(10));
    }

    /// Bug this prevents: `workflow run --follow --dry-run` waiting for a run the dry run never
    /// started. A dry run of a read watches as usual.
    #[test]
    fn a_dry_run_of_a_write_cannot_wait() {
        use crate::global::{Effect, GlobalOpts};
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        let e = Ticker::start(interval("5"), Timeout::NEVER).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--dry-run"), "{e}");
        let read = GlobalOpts { dry_run: true, effect: Effect::ReadOnly, ..GlobalOpts::default() };
        crate::session::begin(&read);
        assert!(Ticker::start(interval("5"), Timeout::NEVER).is_ok());
        crate::session::begin(&GlobalOpts::default());
    }

    fn down() -> Error {
        Error::new(ErrorKind::ServerError { status: 502, server_message: String::new() })
    }

    #[tokio::test(start_paused = true)]
    async fn outage_tolerates_errors_within_the_grace_and_warns_once() {
        let mut outage = Outage::every(interval("5"));
        let mut warnings = 0;
        for _ in 0..10 {
            let r: Result<Option<()>> = outage.record_with(Err(down()), |_| warnings += 1);
            assert!(r.unwrap().is_none());
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        assert_eq!(warnings, 1);
        // A success ends the outage: the next failure starts a new one, with its own warning.
        assert_eq!(outage.record_with(Ok(7), |_| warnings += 1).unwrap(), Some(7));
        assert!(outage.record_with(Err::<(), _>(down()), |_| warnings += 1).unwrap().is_none());
        assert_eq!(warnings, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn outage_gives_up_after_the_grace_with_the_last_error() {
        let mut outage = Outage::every(interval("5"));
        assert!(outage.record_with(Err::<(), _>(down()), |_| ()).unwrap().is_none());
        tokio::time::advance(OUTAGE_GRACE).await;
        let e = outage.record_with(Err::<(), _>(down()), |_| ()).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { status: 502, .. }), "{e:?}");
    }

    fn limited(after: Option<u64>) -> Error {
        let retry_after = after.map(Duration::from_secs);
        Error::new(ErrorKind::RateLimited { host: "h".into(), retry_after })
    }

    /// Bug this prevents: polling every few seconds a server that said when to come back, and
    /// giving up on it as if it were down.
    #[tokio::test(start_paused = true)]
    async fn a_poll_waits_as_long_as_the_server_asked() {
        let mut ticker = Ticker::start(interval("5"), timeout("20m")).unwrap();
        let mut outage = Outage::every(interval("5"));
        assert_eq!(outage.asked_to_wait(), None);
        for n in 1..=9 {
            outage.record_with(Err::<(), _>(limited(Some(120))), |_| ()).unwrap();
            assert_eq!(ticker.next(outage.asked_to_wait()).await, Tick::Poll);
            assert_eq!(ticker.waited(), Duration::from_secs(120 * n));
        }
        // The deadline cuts it short, and a shorter wait than the interval changes nothing.
        outage.record_with(Err::<(), _>(limited(Some(3_000))), |_| ()).unwrap();
        assert_eq!(ticker.next(outage.asked_to_wait()).await, Tick::TimedOut);
        assert_eq!(ticker.waited(), Duration::from_secs(1_200));
        let mut ticker = Ticker::start(interval("5"), Timeout::NEVER).unwrap();
        outage.record_with(Err::<(), _>(limited(Some(1))), |_| ()).unwrap();
        assert_eq!(ticker.next(outage.asked_to_wait()).await, Tick::Poll);
        assert_eq!(ticker.waited(), Duration::from_secs(5));
        // No server is waited for longer than the longest interval.
        outage.record_with(Err::<(), _>(limited(Some(1_000_000))), |_| ()).unwrap();
        assert_eq!(outage.asked_to_wait(), Some(MAX_INTERVAL));
        // An answer clears it; one that does not say when is an outage like any other.
        outage.record_with(Ok(()), |_| ()).unwrap();
        assert_eq!(outage.asked_to_wait(), None);
        outage.record_with(Err::<(), _>(limited(None)), |_| ()).unwrap();
        tokio::time::advance(OUTAGE_GRACE).await;
        outage.record_with(Err::<(), _>(limited(None)), |_| ()).expect_err("an outage");
    }

    /// Bug this prevents: a proxy that sends `Retry-After` with every 503 keeping a watch going
    /// forever, because no part of the outage ever counted as one.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_always_asks_for_more_time_is_given_up_on() {
        for (every, asked, gives_up_after) in
            [("5", 120, 3_960), ("5", 30, 3_900), ("5", 3_600, 7_200), ("1h", 3_600, 14_400)]
        {
            let mut ticker = Ticker::start(interval(every), Timeout::NEVER).unwrap();
            let mut outage = Outage::every(interval(every));
            let mut polls = 0;
            while outage.record_with(Err::<(), _>(limited(Some(asked))), |_| ()).is_ok() {
                polls += 1;
                assert!(polls < 1_000, "{every} {asked}: never gave up");
                assert_eq!(ticker.next(outage.asked_to_wait()).await, Tick::Poll);
            }
            assert_eq!(ticker.waited().as_secs(), gives_up_after, "{every} {asked}");
        }
        // An answer in between starts the count again.
        let mut ticker = Ticker::start(interval("5"), Timeout::NEVER).unwrap();
        let mut outage = Outage::every(interval("5"));
        for n in 0..100 {
            let answer = if n % 20 == 0 { Ok(()) } else { Err(limited(Some(120))) };
            outage.record_with(answer, |_| ()).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert_eq!(ticker.next(outage.asked_to_wait()).await, Tick::Poll);
        }
    }

    /// Bug this prevents: "for up to 5m of failures" said of a server that asked for longer.
    #[test]
    fn the_outage_warning_names_the_time_the_server_asked_for() {
        let says = |e: Error| riding_out(&e, Duration::from_secs(5), OUTAGE_GRACE);
        for (asked, span) in [(120, "2m"), (1, "5s"), (1_000_000, "1h")] {
            let text = says(limited(Some(asked)));
            assert!(text.contains(&format!("not asking again for {span}, ")), "{asked}: {text}");
            assert!(!text.contains("5m"), "{asked}: {text}");
        }
        for none_named in [limited(None), limited(Some(0)), down()] {
            let text = says(none_named);
            assert!(text.contains("for up to 5m of failures"), "{text}");
        }
    }

    /// Bug this prevents: a watch every 10 minutes given up at its second failure, because the
    /// first was already longer ago than the grace.
    #[tokio::test(start_paused = true)]
    async fn an_outage_lasts_at_least_three_intervals() {
        for (every, grace) in [("5", 300), ("100", 300), ("10m", 1_800), ("1h", 10_800)] {
            let mut outage = Outage::every(interval(every));
            assert!(outage.record_with(Err::<(), _>(down()), |_| ()).unwrap().is_none());
            tokio::time::advance(Duration::from_secs(grace - 1)).await;
            assert!(outage.record_with(Err::<(), _>(down()), |_| ()).unwrap().is_none(), "{every}");
            tokio::time::advance(Duration::from_secs(1)).await;
            outage.record_with(Err::<(), _>(down()), |_| ()).expect_err(every);
        }
    }

    /// Bug this prevents: a proxy's 404 or maintenance page during a restart ending a watch that
    /// had been running for an hour. From the first poll it is a wrong name, and a refused login
    /// never passes.
    #[test]
    fn a_404_or_a_page_is_an_outage_only_after_an_answer() {
        let missing = || {
            Error::new(ErrorKind::RouteNotFound {
                method: "GET".into(),
                path: "/x".into(),
                instance: None,
            })
        };
        let page = || {
            Error::new(ErrorKind::Decode {
                pointer: String::new(),
                expected: "JSON".into(),
                body_excerpt: String::new(),
            })
        };
        let object = |said: &str| {
            Error::new(ErrorKind::ResourceNotFound {
                kind: forgejo_core::error::Resource::WorkflowRun,
                id: "7".into(),
                slug: None,
                org: None,
                server_message: Some(said.into()),
            })
        };
        let gone = || object("run does not exist");
        let unrouted = || object("404 page not found\n");
        let refused = || Error::new(ErrorKind::Forbidden { server_message: String::new() });
        for (failure, passes) in [
            (&missing as &dyn Fn() -> Error, true),
            (&page, true),
            (&unrouted, true),
            (&gone, false),
            (&refused, false),
        ] {
            let mut outage = Outage::every(interval("5"));
            outage.record_with(Err::<(), _>(failure()), |_| ()).expect_err("the first poll");
            outage.record_with(Ok(()), |_| ()).unwrap();
            let later = outage.record_with(Err::<(), _>(failure()), |_| ());
            assert_eq!(matches!(later, Ok(None)), passes, "{later:?}");
        }
    }

    /// Waiting does not cure a refused token or a withheld write: they end the loop at once, with
    /// no warning about an outage.
    #[test]
    fn an_error_waiting_cannot_cure_ends_the_loop_at_once() {
        let mut outage = Outage::every(interval("5"));
        let missing = forgejo_core::error::usage("no such run");
        let e = outage.record_with(Err::<(), _>(missing), |_| panic!("no warning")).unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }

    /// Matched by key across polls, so a renamed or newly appeared entry reads correctly.
    #[test]
    fn changes_name_each_move_once() {
        let seen = |key: u8, name: &str, outcome: &str| Observation {
            key,
            name: name.to_owned(),
            outcome: outcome.to_owned(),
        };
        let before = [seen(1, "ci.yml", "queued")];
        let now = [seen(1, "ci.yml (push)", "in_progress"), seen(2, "lint.yml", "queued")];
        assert_eq!(
            changes(&before, &now),
            ["ci.yml (push): queued → in_progress", "lint.yml: queued"]
        );
        assert!(changes(&now, &now).is_empty());
    }
}
