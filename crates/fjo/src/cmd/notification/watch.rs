//! `fjo notification watch`: the inbox as a stream.
//!
//! The first poll prints the threads that match now, so a script sees the state before the
//! changes; every later poll prints a thread that is new or has moved since (keyed by id and
//! `updated_at`), each once. Polls ask only for what moved since the last one, less an overlap
//! ([`OVERLAP`]) that the key de-duplicates.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::{Command, error_line};
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::types::Timestamp;
use forgejo_model::NotificationThread;
use futures::{Stream, TryStreamExt};
use tokio::time::Instant;

use super::Filters;
use super::list::row;
use crate::args::{EndBound, TimeBound};
use crate::cmd::support;
use crate::cmd::support::{Emit, Interval, Outage, Reach, Tick, Ticker, Timeout, Window};
use crate::global::GlobalOpts;
use crate::output::Term;

/// How long a watch whose output is not a terminal runs when `--timeout` is not given.
const PIPED_TIMEOUT: Duration = Duration::from_secs(60);

/// The least time each request of a check is given; see [`request_bound`].
const MIN_REQUEST_TIME: Duration = Duration::from_secs(30);

/// How far past `--timeout` a check that has started may run before its requests give up.
const DEADLINE_GRACE: Duration = Duration::from_secs(10);

/// How far back each check looks again. Forgejo stamps a thread before the change is committed, and
/// to the second, so one can appear with a time that the last check had already read past.
const OVERLAP: jiff::SignedDuration = jiff::SignedDuration::from_secs(30);

#[derive(Debug, ClapArgs)]
#[command(after_long_help = WATCH_HELP)]
pub struct WatchArgs {
    #[command(flatten)]
    pub filters: Filters,
    /// Seconds between checks (at least 1; `30s` and `1m` work too)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "5")]
    pub interval: Interval,
    /// Stop after this long; 0 means until interrupted. Default: until interrupted on a
    /// terminal, 1m otherwise
    #[arg(long, value_name = "SECONDS")]
    pub timeout: Option<Timeout>,
}

const WATCH_HELP: &str = "\
Prints the threads that match now, then each thread that arrives or changes, once, until Ctrl-C
or --timeout. Under --json each thread is one compact JSON object per line. The first check
shows at most --limit threads (30 by default; --paginate shows all) and says how many it left
out; every later check prints everything that moved.

When the output is not a terminal (a pipe, or --output's file) and --timeout is not given, the
watch stops after a minute, so a script that forgot --timeout does not hang a CI job.

--timeout never cuts a check short: one that has started reads to its end and is printed, and no
new check starts after the deadline. Each request a check sends gives up after twice --interval
(at least 30s), retries included, and no later than 10s past --timeout; one that gives up fails
its check, with the last answer it had (a 429, a 503) when it had one. The watch then exits 0 if
its last check answered. If the latest checks were failing (an outage still under way), it exits
with that failure's code (6 network, 7 server error, ...). If no check answered at all, it exits
8 (still pending) and names the same watch to start over.

Once a check has answered, a 404 or a page that is not JSON counts as such an outage too: a proxy
answers so while its server restarts. An outage ends the watch after 5 minutes, or three intervals
when those are longer; a refused token ends it at once. A server that says when to come back
(Retry-After) is not asked again before that, and the first hour of such waits does not count as
an outage.

  fjo notification watch
  fjo notification watch --type pull -R owner/repo
  fjo notification watch --type pull --json id,subject --timeout 0 | ./notify.sh";

/// Takes the API rather than the runtime, so a test drives it on a paused clock.
pub(super) async fn watch(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &WatchArgs,
) -> Result<()> {
    let timeout = args.timeout.unwrap_or_else(|| default_timeout(emit));
    let mut ticker = Ticker::start(args.interval, timeout)?;
    // The transport has no whole-request timeout, so a server that never answers would hang the
    // watch past any deadline. Each request is bounded instead; one that gives up fails its
    // check, which the outage rules below then judge.
    let until = ticker.deadline().and_then(|d| d.checked_add(DEADLINE_GRACE));
    let _bounded = forgejo_core::http::bound_requests(request_bound(args.interval), until);
    if !emit.machine() {
        emit.done("Watching notifications; press Ctrl-C to stop");
    }
    // Only the first poll is capped: it is the state now, newest first, and `--limit` says how
    // much of it to show. Every later poll asks only for what moved and is walked and printed
    // whole, or `since` would move past threads that were never printed.
    let mut first = Some(Window::new(globals).cap());
    let mut outage = Outage::every(args.interval);
    let mut seen = Seen::default();
    loop {
        let cap = first;
        let started = Instant::now();
        // Never cut short by the deadline: a check that has started is walked to its end (each
        // request has its own timeout) and printed, and the deadline then stops the watch before
        // the next one. Cutting it would leave the threads on the pages it never reached unseen.
        let walked = walk(args.filters.threads(api, globals, seen.next_since()), cap).await;
        if let Some(batch) = outage.record(walked)? {
            // Only a poll that answered uses up the cap: after a failed first poll, the next one
            // is still the first look at the inbox and must stay capped.
            first = None;
            seen.answered(&batch, started);
            print(emit, &mut seen, batch, cap)?;
        }
        match ticker.next(outage.asked_to_wait()).await {
            Tick::Poll => {}
            Tick::TimedOut => {
                let waited = timeout.get().unwrap_or_default().max(ticker.waited());
                let unfinished = |failed| unfinished(globals, args, waited, failed);
                at_deadline(first.is_some(), &mut outage, unfinished)?;
                // A watch that printed nothing still leaves `--output`'s file holding this run's
                // (empty) answer.
                return emit.end_of_stream();
            }
        }
    }
}

/// The threads of one poll, one copy of each (at one `updated_at`): a same-second tie Forgejo
/// repeats across a page boundary must not fill the cap.
///
/// With a `cap`, one more than that, to know whether any were left out, and every one the next
/// poll will read again ([`OVERLAP`]): it has to know those from what arrives.
async fn walk(
    mut threads: impl Stream<Item = Result<NotificationThread>> + Unpin,
    cap: Option<usize>,
) -> Result<Vec<NotificationThread>> {
    let mut copies = BTreeSet::new();
    let mut walked: Vec<NotificationThread> = Vec::new();
    while let Some(thread) = threads.try_next().await? {
        if !copies.insert((thread.id, thread.updated_at)) {
            continue;
        }
        let newest = walked.first().unwrap_or(&thread).updated_at;
        let read_again = thread.updated_at >= newest.and_then(overlapping);
        walked.push(thread);
        if cap.is_some_and(|cap| walked.len() > cap) && !read_again {
            break;
        }
    }
    Ok(walked)
}

/// [`OVERLAP`] before `at`.
fn overlapping(at: Timestamp) -> Option<Timestamp> {
    at.as_jiff().checked_sub(OVERLAP).ok().map(Timestamp::from_jiff)
}

/// Print the threads of `batch` not seen yet, oldest first (the newest `cap` of them on the first
/// poll), and remember them all: one that `cap` left out has not arrived since.
fn print(
    emit: &mut Emit,
    seen: &mut Seen,
    batch: Vec<NotificationThread>,
    cap: Option<usize>,
) -> Result<()> {
    let fresh = seen.fresh(batch);
    let left_out = left_out(fresh.len(), cap);
    for (n, thread) in fresh.iter().enumerate() {
        if n >= left_out {
            emit.record(thread, |term| watch_line(thread, term))?;
        }
        seen.note(thread);
    }
    Ok(())
}

/// Refuse `--until` on a watch, before the window check (whose "swap them" would mislead): a
/// watch is about what arrives from now on, and nothing arriving can be before a bound fixed when
/// the command started, so every later poll would match nothing, silently.
///
/// This runs before the runtime, so the hint carries the instance, identity and repository as
/// typed ([`Reach`]), which keeps the pasted listing on the same inbox.
pub(super) fn refuse_until(filters: &Filters, globals: &GlobalOpts) -> Result<()> {
    let Some(EndBound(until)) = filters.until else { return Ok(()) };
    let list =
        Reach::of(globals).typed("notification list").flag_value("--until", &until.to_string());
    Err(support::usage(format!(
        "--until bounds a listing, not a watch, which shows what arrives from now on; use \
         `{list}`, or drop --until"
    )))
}

/// How a watch ends at its deadline. Every check that started was finished, so a stream of
/// events has nothing pending when it stops, and a watch whose last check answered succeeds. One
/// that may have missed threads does not:
///
/// * no check ever answered (the first failed, and every one after it, inside the outage
///   grace): `unfinished` (still pending, exit 8), since nothing was printed and exiting 0
///   would read as an empty inbox. It says why the latest one failed;
/// * the latest checks failed (an outage still under way): that failure, with its own exit
///   code, since threads that arrived meanwhile were never printed.
fn at_deadline(
    first_pending: bool,
    outage: &mut Outage,
    unfinished: impl FnOnce(Option<Error>) -> Error,
) -> Result<()> {
    match outage.take_failure() {
        failed if first_pending => Err(unfinished(failed)),
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// No check answered by `--timeout`, after `waited` (the time the watch ran, which a check's
/// last request can stretch past `--timeout`): still pending, resumed by the same watch started
/// over, with twice that time. `failed` is why the last check got none.
fn unfinished(
    globals: &GlobalOpts,
    args: &WatchArgs,
    waited: Duration,
    failed: Option<Error>,
) -> Error {
    let doubled = Timeout::after(waited.saturating_mul(2));
    Error::new(ErrorKind::StillPending {
        what: "a first look at the notifications".to_owned(),
        waited,
        failed: failed.as_ref().map(error_line),
        resume: resume(globals, args, doubled),
    })
}

/// How long each request of a check may take: twice the interval, and at least
/// [`MIN_REQUEST_TIME`], so a slow instance still answers a watch that polls often.
fn request_bound(interval: Interval) -> Duration {
    interval.get().saturating_mul(2).max(MIN_REQUEST_TIME)
}

/// The same watch, to run again with `timeout`: its instance and repository, filters, first-check
/// limit, interval and output flags, so what it prints reads as this one's would have.
///
/// Not `--output`: run again, it would replace the file this run wrote to, and what is in it
/// would be lost. The pasted command prints where it is run, and the user redirects it.
fn resume(globals: &GlobalOpts, args: &WatchArgs, timeout: Timeout) -> Command {
    let f = &args.filters;
    let mut cmd = Reach::of(globals).typed("notification watch");
    if f.all {
        cmd = cmd.flag("-a");
    }
    for state in &f.states {
        cmd = cmd.flag(&format!("-s {}", state.as_str()));
    }
    for kind in &f.types {
        cmd = cmd.flag(&format!("--type {}", kind.as_query()));
    }
    if let Some(TimeBound(since)) = f.since {
        cmd = cmd.flag_value("--since", &since.to_string());
    }
    if let Some(limit) = globals.limit {
        cmd = cmd.flag(&format!("-L {limit}"));
    }
    if globals.paginate {
        cmd = cmd.flag("--paginate");
    }
    cmd = cmd.flag(&format!("-i {}", args.interval)).flag(&format!("--timeout {timeout}"));
    if let Some(fields) = &globals.json {
        cmd = cmd.flag_value(globals.fields_flag(), fields);
    }
    if let Some(jq) = &globals.jq {
        cmd = cmd.flag_value("--jq", jq);
    }
    if let Some(template) = &globals.template {
        cmd = cmd.flag_value("--template", template);
    }
    cmd
}

/// How many of `fresh` threads, the oldest, a cap leaves out, saying so on stderr.
fn left_out(fresh: usize, cap: Option<usize>) -> usize {
    let Some(cap) = cap.filter(|cap| fresh > *cap) else { return 0 };
    support::warn(&format!(
        "showing the newest {cap} threads that match now, and more match; raise --limit to see \
         more"
    ));
    fresh - cap
}

/// Until interrupted when the output goes to a terminal; a minute when nobody is watching it (a
/// pipe, or `--output`'s file, even from a terminal).
fn default_timeout(emit: &Emit) -> Timeout {
    if emit.term().tty { Timeout::NEVER } else { Timeout::after(PIPED_TIMEOUT) }
}

/// What a watch has already seen.
#[derive(Debug, Default)]
struct Seen {
    /// Thread id → the `updated_at` it was seen at.
    threads: BTreeMap<i64, Option<Timestamp>>,
    /// The newest `updated_at` of any answer, and when that answer was in: the server's clock had
    /// reached the one by the other.
    newest: Option<(Timestamp, Instant)>,
    /// When the last poll that answered began.
    polled: Option<Instant>,
}

impl Seen {
    /// The threads of `batch` not yet seen at their current `updated_at`, oldest first.
    fn fresh(&self, mut batch: Vec<NotificationThread>) -> Vec<NotificationThread> {
        batch.retain(|t| self.threads.get(&t.id) != Some(&t.updated_at));
        batch.sort_by_key(|t| (t.updated_at, t.id));
        batch
    }

    /// Record `thread` at its current `updated_at`.
    fn note(&mut self, thread: &NotificationThread) {
        self.threads.insert(thread.id, thread.updated_at);
    }

    /// Record that a poll begun at `started` answered with `batch`, just now.
    fn answered(&mut self, batch: &[NotificationThread], started: Instant) {
        self.polled = Some(started);
        let newest = batch.iter().filter_map(|t| t.updated_at).max();
        if let Some(at) = newest.filter(|at| self.newest.is_none_or(|(known, _)| *at > known)) {
            self.newest = Some((at, Instant::now()));
        }
    }

    /// `since` for the next poll: the time on the server when the last one began, as far as its
    /// answers tell, less [`OVERLAP`]. It moves on while nothing arrives, so the threads that a
    /// "mark all as read" left with one time are not read again for as long as the watch runs.
    fn next_since(&self) -> Option<Timestamp> {
        let (newest, answered) = self.newest?;
        let since_then = self.polled?.saturating_duration_since(answered).as_secs();
        let passed = jiff::SignedDuration::from_secs(i64::try_from(since_then).ok()?);
        overlapping(Timestamp::from_jiff(newest.as_jiff().checked_add(passed).ok()?))
    }
}

/// One thread, with `list`'s columns.
fn watch_line(thread: &NotificationThread, term: &Term) -> String {
    let mut table = crate::output::Table::new(term);
    table.row(row(thread));
    table.render_to_string().trim_end_matches('\n').to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use super::*;
    use crate::args::ThreadState;
    use crate::cmd::support::FieldTable;
    use crate::cmd::support::testing as t;

    const T1: &str = "2026-01-01T10:00:00Z";
    const T2: &str = "2026-01-01T10:05:00Z";

    fn thread(id: i64, updated: &str) -> Value {
        json!({
            "id": id,
            "unread": true,
            "updated_at": updated,
            "repository": { "id": 1, "full_name": "o/r" },
            "subject": { "title": format!("thread {id}"), "type": "Issue" },
        })
    }

    fn typed(id: i64, updated: &str) -> NotificationThread {
        serde_json::from_value(thread(id, updated)).expect("a thread")
    }

    #[test]
    fn seen_prints_new_and_changed_threads_once() {
        let mut seen = Seen::default();
        let ids = |v: &[NotificationThread]| v.iter().map(|t| t.id).collect::<Vec<_>>();
        // Oldest first, whatever order the server sent.
        let fresh = seen.fresh(vec![typed(2, T2), typed(1, T1)]);
        assert_eq!(ids(&fresh), [1, 2]);
        fresh.iter().for_each(|t| seen.note(t));
        assert!(seen.fresh(vec![typed(2, T2), typed(1, T1)]).is_empty(), "nothing moved");
        assert_eq!(ids(&seen.fresh(vec![typed(1, "2026-01-01T11:00:00Z")])), [1], "1 changed");
    }

    /// Bug this prevents: a walk whose same-second ties move between pages returning a thread
    /// twice with others between the copies, and the watch printing it twice.
    #[tokio::test]
    async fn a_thread_two_pages_returned_is_printed_once() {
        let batch = [typed(1, T1), typed(2, T1), typed(1, T1), typed(3, T1)];
        let threads = futures::stream::iter(batch.map(Ok));
        let ids: Vec<i64> = walk(threads, None).await.unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ids, [1, 2, 3]);
    }

    /// Each poll looks 30 seconds back from the server's time at the last one, which its answers
    /// give: that of the newest thread, and however long it has been the newest since.
    #[tokio::test(start_paused = true)]
    async fn next_since_overlaps_and_moves_on() {
        let since = |seen: &Seen| seen.next_since().map(|t| t.to_string()).unwrap_or_default();
        let after = |secs| tokio::time::advance(Duration::from_secs(secs));
        let mut seen = Seen::default();
        assert_eq!(seen.next_since(), None);
        seen.answered(&[], Instant::now());
        assert_eq!(seen.next_since(), None, "an empty inbox says nothing of the time");
        // The walk took 5s: when it began, the server may not have been at T2 yet.
        let started = Instant::now();
        after(5).await;
        seen.answered(&[typed(2, T2), typed(1, T1)], started);
        assert_eq!(since(&seen), "2026-01-01T10:04:30Z");
        after(60).await;
        assert_eq!(since(&seen), "2026-01-01T10:04:30Z", "only an answer moves it");
        seen.answered(&[], Instant::now());
        assert_eq!(since(&seen), "2026-01-01T10:05:30Z");
        seen.answered(&[typed(1, "2026-01-01T10:07:00Z")], Instant::now());
        assert_eq!(since(&seen), "2026-01-01T10:06:30Z");
    }

    /// An inbox of `threads`, newest first in pages of `per_page`, which answers `since`.
    fn paging(threads: Vec<(i64, &'static str)>, per_page: usize) -> Arc<FakeTransport> {
        let settings = Canned::json(200, r#"{"max_response_items":50}"#);
        let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
        Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| {
            let since = c.query_param("since").map(|s| s.replace("%3A", ":")).unwrap_or_default();
            let page: usize = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let rows: Vec<Value> = threads
                .iter()
                .filter(|(_, at)| since.as_str() <= *at)
                .skip((page - 1) * per_page)
                .take(per_page)
                .map(|(id, at)| thread(*id, at))
                .collect();
            Canned::json(200, Value::Array(rows).to_string())
        }))
    }

    fn printed(out: &str) -> Vec<&str> {
        out.lines().filter_map(|l| l.split('\t').next()).collect()
    }

    /// Bug this prevents: a thread that `--limit` left out of the first check, close to the
    /// newest, printed by the second as one that just arrived.
    #[tokio::test(start_paused = true)]
    async fn what_the_limit_left_out_does_not_arrive_later() {
        let near = "2026-01-01T10:04:45Z";
        let fake = paging(vec![(6, T2), (5, T2), (4, T2), (3, near), (2, near), (1, T1)], 2);
        let globals = GlobalOpts { limit: Some(1), ..GlobalOpts::default() };
        let said = crate::output::capture::install_stderr();
        let (result, out) = run_watch(fake, &globals, &args("12")).await;
        crate::output::capture::release_stderr();
        result.unwrap();
        assert_eq!(printed(&out), ["6"], "{out}");
        let said = said.text();
        assert_eq!(said.matches("showing the newest 1 threads").count(), 1, "{said}");
        assert!(said.contains("raise --limit"), "{said}");
    }

    /// Bug this prevents: every check of a quiet inbox reading each thread that a "mark all as
    /// read" had left with the newest time, page after page, for as long as the watch ran.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_inbox_is_not_read_again_for_ever() {
        let fake = paging((1..=40).map(|id| (id, T2)).collect(), 10);
        let (result, out) = run_watch(Arc::clone(&fake), &GlobalOpts::default(), &args("5m")).await;
        result.unwrap();
        assert_eq!(out.lines().count(), 30, "the first check's --limit");
        let per_check = |n: usize| {
            t::calls(&fake, "GET", "/api/v1/notifications")
                .iter()
                .rev()
                .take(n)
                .filter(|c| c.query_param("page").is_none_or(|p| p == "1"))
                .count()
        };
        assert_eq!(per_check(20), 20, "one request a check, once the overlap has passed");
    }

    /// Answers from the request: no `since` is the first poll (thread 1); a later poll, asking
    /// since thread 1, also sees thread 2, which arrived meanwhile.
    fn inbox() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", |c| {
            let body = match c.query_param("since") {
                None => json!([thread(1, T1)]),
                Some(_) => json!([thread(2, T2), thread(1, T1)]),
            };
            t::paged(c, &body.to_string())
        }))
    }

    fn args(timeout: &str) -> WatchArgs {
        WatchArgs {
            filters: Filters::default(),
            interval: "5".parse().expect("an interval"),
            timeout: Some(timeout.parse().expect("a timeout")),
        }
    }

    async fn run_watch(
        fake: Arc<FakeTransport>,
        globals: &GlobalOpts,
        args: &WatchArgs,
    ) -> (Result<()>, String) {
        let table = FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD);
        let (mut emit, buf) = t::buffered(globals, table, &Term::piped());
        let result = watch(&mut emit, globals, &t::api(fake), args).await;
        (result, buf.text())
    }

    #[tokio::test(start_paused = true)]
    async fn watch_prints_current_then_arrivals_and_stops_at_the_timeout() {
        let fake = inbox();
        let started = tokio::time::Instant::now();
        let (result, out) = run_watch(Arc::clone(&fake), &GlobalOpts::default(), &args("12")).await;
        result.expect("a timeout is success");
        assert_eq!(started.elapsed(), Duration::from_secs(12));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].starts_with("1\tunread\to/r\tIssue\tthread 1"), "{out}");
        assert!(lines[1].starts_with("2\tunread\to/r\tIssue\tthread 2"), "{out}");
        // Polls at 0s, 5s and 10s; every one after the first asks only for what moved.
        // Each poll is a walk whose second page is empty; the first page carries the query.
        let sinces: Vec<Option<String>> = t::calls(&fake, "GET", "/api/v1/notifications")
            .iter()
            .filter(|c| c.query_param("page").is_none_or(|p| p == "1"))
            .map(|c| c.query_param("since").map(|s| s.replace("%3A", ":")))
            .collect();
        assert_eq!(
            sinces,
            [None, Some("2026-01-01T09:59:30Z".into()), Some("2026-01-01T10:04:30Z".into())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_json_is_one_object_per_line() {
        let globals = t::json_globals("id,unread");
        let (result, out) = run_watch(inbox(), &globals, &args("6")).await;
        result.unwrap();
        assert_eq!(out, "{\"id\":1,\"unread\":true}\n{\"id\":2,\"unread\":true}\n");
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_of_an_empty_inbox_writes_the_csv_header() {
        let encoding = crate::output::Encoding::Csv;
        let globals = GlobalOpts { encoding, ..t::json_globals("id,unread") };
        let (result, out) = run_watch(paging(Vec::new(), 10), &globals, &args("6")).await;
        result.unwrap();
        assert_eq!(out, "id,unread\n");
    }

    /// 45 threads: the first poll shows the newest `--limit` of them and says so; 45 that move
    /// between polls are all printed, whatever `--limit` says, because `since` moves past them.
    #[tokio::test(start_paused = true)]
    async fn a_poll_is_never_capped_after_the_first() {
        let at = |minute: i64| format!("2026-01-01T{:02}:{:02}:00Z", 10 + minute / 60, minute % 60);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| {
            // Pages of 10, newest first, so a walk that stopped early would lose the oldest.
            let page: usize = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let threads: Vec<Value> = match c.query_param("since") {
                None => (1..=45).rev().map(|i| thread(i, &at(i))).collect(),
                Some(_) => (1..=45).rev().map(|i| thread(i, &at(100 + i))).collect(),
            };
            let rows: Vec<Value> = threads.into_iter().skip((page - 1) * 10).take(10).collect();
            Canned::json(200, Value::Array(rows).to_string())
        }));
        let globals = GlobalOpts { limit: Some(30), ..GlobalOpts::default() };
        let (result, out) = run_watch(Arc::clone(&fake), &globals, &args("6")).await;
        result.unwrap();
        let ids: Vec<i64> =
            out.lines().map(|l| l.split('\t').next().unwrap().parse().unwrap()).collect();
        // First poll: the newest 30 (16..=45), oldest first. Second poll: all 45 moved.
        let want: Vec<i64> = (16..=45).chain(1..=45).collect();
        assert_eq!(ids, want);
        // The first poll stopped once it had 31 (one past the cap): four pages of ten, not all
        // five. The second walked every page that holds a thread.
        let pages = |with_since: bool| {
            t::calls(&fake, "GET", "/api/v1/notifications")
                .iter()
                .filter(|c| c.query_param("since").is_some() == with_since)
                .count()
        };
        assert_eq!(pages(false), 4);
        assert_eq!(pages(true), 5);
    }

    /// A script that forgot `--timeout` must not hang a CI job, and nor must a watch saving to
    /// `--output` from a terminal: nobody reads that file as it fills.
    #[test]
    fn watch_defaults_to_a_minute_when_the_output_is_not_a_terminal() {
        let minute = Timeout::after(Duration::from_secs(60));
        let on =
            |globals: &GlobalOpts, term: &Term| default_timeout(&Emit::plain(globals).bind(term));
        let stdout = GlobalOpts::default();
        assert_eq!(on(&stdout, &Term::piped()), minute);
        assert_eq!(on(&stdout, &Term::tty(80)), Timeout::NEVER);
        // Bug this prevents: the console being a terminal keeping a watch into a file running
        // until Ctrl-C.
        let to_file = GlobalOpts { output: Some("threads.jsonl".into()), ..GlobalOpts::default() };
        assert_eq!(on(&to_file, &Term::tty(80)), minute);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_survives_a_transient_failure() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&polls);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| match counter
            .fetch_add(1, Ordering::SeqCst)
        {
            0 => Canned::json(502, r#"{"message":"bad gateway"}"#),
            _ => t::paged(c, &json!([thread(3, T2), thread(2, T1), thread(1, T1)]).to_string()),
        }));
        // Bug this prevents: the failed first poll using up the cap, so the next one printed the
        // whole inbox rather than the newest --limit threads.
        let globals = GlobalOpts { limit: Some(2), ..GlobalOpts::default() };
        let (result, out) = run_watch(fake, &globals, &args("6")).await;
        result.expect("one failed poll is ridden out");
        let ids: Vec<&str> = out.lines().filter_map(|l| l.split('\t').next()).collect();
        assert_eq!(ids, ["2", "3"], "{out}");
    }

    /// Bug this prevents: a watch whose every poll failed (inside the outage grace) exiting 0
    /// with nothing printed, which a script reads as an empty inbox.
    #[tokio::test(start_paused = true)]
    async fn a_watch_that_never_saw_an_answer_is_still_pending() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/notifications",
            Canned::json(503, r#"{"message":"down"}"#),
        ));
        let mut a = args("12");
        a.filters.since = Some("2026-01-01T00:00:00Z".parse().expect("a time"));
        let (result, out) = run_watch(fake, &GlobalOpts::default(), &a).await;
        let e = result.expect_err("an outage is not an empty inbox");
        assert_eq!(e.exit_code(), 8, "still pending, not the outage's own code: {e}");
        let ErrorKind::StillPending { resume, waited, .. } = e.kind() else { panic!("{e:?}") };
        // The same watch, started over: its own `--since` and nothing from the failed checks.
        assert_eq!(
            resume.to_string(),
            "fjo notification watch --since 2026-01-01T00:00:00Z -i 5s --timeout 24s"
        );
        assert_eq!(*waited, Duration::from_secs(12));
        assert_eq!(out, "");
        // A script reads why from the JSON report, a person from the first line.
        let report = crate::exit::error_json(&e)["error"]["message"].to_string();
        assert!(report.contains("server error (HTTP 503)"), "{report}");
    }

    /// Bug this prevents: a watch whose server went down after the first check exiting 0 at its
    /// timeout, though threads that arrived during the outage were never printed.
    #[tokio::test(start_paused = true)]
    async fn a_watch_that_ends_inside_an_outage_fails_with_it() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&polls);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| {
            match c.query_param("since") {
                // The first check answers (both of its pages); every later one fails.
                None => t::paged(c, &json!([thread(1, T1)]).to_string()),
                Some(_) => {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Canned::json(502, r#"{"message":"bad gateway"}"#)
                }
            }
        }));
        let (result, out) = run_watch(fake, &GlobalOpts::default(), &args("12")).await;
        let e = result.expect_err("threads may have been missed");
        assert_eq!(e.exit_code(), 7, "the failure's own code: {e}");
        assert!(polls.load(Ordering::SeqCst) >= 1);
        assert!(out.starts_with("1\t"), "the first check was printed: {out}");
    }

    /// Bug this prevents: one 404 or HTML page from a proxy whose server is restarting ending a
    /// watch that had answered. As the first answer it is a wrong address, and ends the watch.
    #[tokio::test(start_paused = true)]
    async fn a_proxys_page_is_an_outage_once_the_inbox_has_answered() {
        let restarting = [
            Canned::html(404, "<html>no such route</html>"),
            Canned::html(200, "<html>back soon</html>"),
            Canned::json(404, r#"{"message":"not found"}"#),
        ];
        for (n, page) in restarting.into_iter().enumerate() {
            for fails_at in [0, 1] {
                let polls = Arc::new(AtomicUsize::new(0));
                let page = page.clone();
                let settings = Canned::json(200, r#"{"max_response_items":50}"#);
                let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
                let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| {
                    let first_page = c.query_param("page").is_none_or(|p| p == "1");
                    if first_page && polls.fetch_add(1, Ordering::SeqCst) == fails_at {
                        return page.clone();
                    }
                    match c.query_param("since") {
                        None => t::paged(c, &json!([thread(1, T1)]).to_string()),
                        Some(_) => t::paged(c, &json!([thread(2, T2)]).to_string()),
                    }
                }));
                let (result, out) = run_watch(fake, &GlobalOpts::default(), &args("12")).await;
                match fails_at {
                    0 => assert_eq!((result.is_err(), out.as_str()), (true, ""), "{n}"),
                    _ => {
                        result.unwrap_or_else(|e| panic!("{n}: {e}"));
                        assert_eq!(out.lines().count(), 2, "{n}: {out}");
                    }
                }
            }
        }
    }

    /// A failure that recovered before the timeout costs nothing: the last check answered.
    #[tokio::test(start_paused = true)]
    async fn a_watch_whose_last_check_answered_succeeds() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&polls);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        // Checks at 0s, 5s and 10s: the 5s one fails, the 10s one answers.
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |c| {
            match (c.query_param("since"), c.query_param("page").is_none_or(|p| p == "1")) {
                (Some(_), true) if counter.fetch_add(1, Ordering::SeqCst) == 0 => {
                    Canned::json(502, r#"{"message":"bad gateway"}"#)
                }
                _ => t::paged(c, &json!([thread(1, T1)]).to_string()),
            }
        }));
        let (result, _) = run_watch(fake, &GlobalOpts::default(), &args("12")).await;
        result.expect("the last check answered");
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    /// Which way a deadline ends a watch: no check answered is still pending, even inside an
    /// outage; otherwise the outage still under way, or a clean end.
    #[test]
    fn the_deadline_ends_a_watch_by_what_its_checks_saw() {
        let mut a = args("3");
        a.filters.types = vec![crate::args::SubjectKind::Pull];
        let globals = GlobalOpts { limit: Some(5), ..GlobalOpts::default() };
        let pending = |failed| unfinished(&globals, &a, Duration::from_secs(3), failed);
        let mut outage = Outage::every(a.interval);
        let failed: Result<Option<()>> = outage.record(Err(Error::new(ErrorKind::ServerError {
            status: 502,
            server_message: String::new(),
        })));
        assert!(failed.expect("ridden out").is_none());
        let e = at_deadline(true, &mut outage, pending).expect_err("nothing was seen");
        assert_eq!(e.exit_code(), 8, "{e}");
        let ErrorKind::StillPending { resume, waited, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(
            resume.to_string(),
            "fjo notification watch --type pull -L 5 -i 5s --timeout 6s"
        );
        assert_eq!(*waited, Duration::from_secs(3));
        // After a check that answered, the deadline is a clean end.
        at_deadline(false, &mut Outage::every(a.interval), pending)
            .expect("the last check answered");
    }

    /// The values the global `id` has in `m`.
    fn raw(m: &clap::ArgMatches, id: &str) -> Vec<String> {
        m.get_raw(id)
            .map(|v| v.map(|s| s.to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    }

    /// Bug this prevents: a resume command the command line refuses (`-L` on a leaf without it),
    /// or one that runs a different watch: other filters, interval, or output.
    #[test]
    fn the_resume_command_parses_back_to_the_same_watch() {
        let mut a = args("90s");
        a.filters = Filters {
            all: true,
            states: vec![ThreadState::Pinned],
            types: vec![crate::args::SubjectKind::Pull, crate::args::SubjectKind::Issue],
            since: Some("2026-01-01T10:00:00Z".parse().expect("a time")),
            until: None,
        };
        a.interval = "1m".parse().expect("an interval");
        let globals = GlobalOpts {
            limit: Some(7),
            login: Some("ops".into()),
            json: Some("id,subject".into()),
            jq: Some(".id | tostring".into()),
            template: None,
            ..GlobalOpts::default()
        };
        let line = resume(&globals, &a, "3m".parse().expect("a timeout")).to_string();
        let m = t::parse_back(&line).unwrap_or_else(|e| panic!("{line}: {e}"));
        let leaf = |id: &str| t::leaf_values(&m, &["notification", "watch"], id);
        assert_eq!(leaf("types"), ["pull", "issue"], "{line}");
        assert_eq!(leaf("states"), ["pinned"], "{line}");
        assert_eq!(leaf("since"), ["2026-01-01T10:00:00Z"], "{line}");
        assert_eq!(leaf("interval"), ["1m"], "{line}");
        assert_eq!(leaf("timeout"), ["3m"], "{line}");
        assert!(
            m.subcommand_matches("notification")
                .and_then(|n| n.subcommand_matches("watch"))
                .is_some_and(|w| w.get_flag("all")),
            "{line}"
        );
        let global = |id: &str| raw(&m, id);
        assert_eq!(global(crate::global::LIMIT), ["7"], "{line}");
        assert_eq!(global(crate::global::JSON), ["id,subject"], "{line}");
        // The same identity, so the resumed watch reads the same inbox.
        assert_eq!(global(crate::global::LOGIN), ["ops"], "{line}");
        assert_eq!(global(crate::global::JQ), [".id | tostring"], "{line}");
        // `--csv` is repeated as `--csv`, `--template` as itself.
        let globals = GlobalOpts {
            json: Some("id".into()),
            encoding: crate::output::Encoding::Csv,
            template: Some("{{.id}}".into()),
            ..GlobalOpts::default()
        };
        let line = resume(&globals, &a, "3m".parse().expect("a timeout")).to_string();
        let m = t::parse_back(&line).unwrap_or_else(|e| panic!("{line}: {e}"));
        let global = |id: &str| raw(&m, id);
        assert_eq!(global(crate::global::CSV), ["id"], "{line}");
        assert_eq!(global(crate::global::TEMPLATE), ["{{.id}}"], "{line}");
    }

    /// A transport that answers every later check's second page after 10 seconds: a check still
    /// walking when the deadline comes.
    struct Slow(Arc<FakeTransport>);

    impl forgejo_core::http::Transport for Slow {
        fn execute(
            &self,
            req: forgejo_core::http::HttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<forgejo_core::http::Response>> {
            let slow = req.url.as_str().contains("since=") && req.url.as_str().contains("page=2");
            let answer = self.0.execute(req);
            Box::pin(async move {
                if slow {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
                answer.await
            })
        }
    }

    /// Bug this prevents: the deadline cutting a check halfway through its pages, which either
    /// lost the threads it had read or ended a watch that saw everything with exit 8. A check that
    /// has started finishes, is printed, and the watch then stops, successfully.
    #[tokio::test(start_paused = true)]
    async fn a_check_running_past_the_deadline_finishes_and_the_watch_succeeds() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", |c| {
            match c.query_param("since") {
                None => t::paged(c, &json!([thread(1, T1)]).to_string()),
                Some(_) => t::paged(c, &json!([thread(3, T2), thread(2, T2)]).to_string()),
            }
        }));
        let client =
            forgejo_core::http::Client::builder(t::BASE, forgejo_core::http::Auth::token("t"))
                .transport(Arc::new(Slow(Arc::clone(&fake))))
                .retry(forgejo_core::http::RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("a client");
        let globals = GlobalOpts::default();
        let table = FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD);
        let (mut emit, buf) = t::buffered(&globals, table, &Term::piped());
        let started = Instant::now();
        // Checks at 0s and 5s; the second walks until 15s, past the 8s deadline.
        let result = watch(&mut emit, &globals, &Api::new(client), &args("8")).await;
        result.expect("the last check finished");
        assert_eq!(started.elapsed(), Duration::from_secs(15), "the check was not cut");
        let out = buf.text();
        let ids: Vec<&str> = out.lines().filter_map(|l| l.split('\t').next()).collect();
        assert_eq!(ids, ["1", "2", "3"], "{out}");
        // No check starts after the deadline.
        let checks = t::calls(&fake, "GET", "/api/v1/notifications")
            .iter()
            .filter(|c| c.query_param("page").is_none_or(|p| p == "1"))
            .count();
        assert_eq!(checks, 2);
    }

    /// A transport whose notification requests never answer, except by giving up when their
    /// timeout runs out, as the real transport does. One sent with no timeout fails the test
    /// rather than hanging it.
    struct Silent(Arc<FakeTransport>);

    impl forgejo_core::http::Transport for Silent {
        fn execute(
            &self,
            req: forgejo_core::http::HttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<forgejo_core::http::Response>> {
            if !req.url.as_str().contains("/notifications") {
                return self.0.execute(req);
            }
            Box::pin(async move {
                let Some(after) = req.timeout else {
                    panic!("a watch request with no timeout would hang: {}", req.url)
                };
                tokio::time::sleep(after).await;
                Err(Error::new(ErrorKind::Timeout {
                    host: "h".into(),
                    after,
                    phase: forgejo_core::error::Phase::Headers,
                    stalled: false,
                }))
            })
        }
    }

    /// Bug this prevents: a server that accepts the request and never answers hanging the watch
    /// forever, the piped one-minute default included, because the transport has no
    /// whole-request timeout. Each request is bounded, and the watch ends by the deadline plus
    /// the grace, still pending since no check answered.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_never_answers_cannot_hang_the_watch() {
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        ));
        let client =
            forgejo_core::http::Client::builder(t::BASE, forgejo_core::http::Auth::token("t"))
                .transport(Arc::new(Silent(fake)))
                .retry(forgejo_core::http::RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("a client");
        let globals = GlobalOpts::default();
        let table = FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD);
        let (mut emit, buf) = t::buffered(&globals, table, &Term::piped());
        let started = Instant::now();
        let result = watch(&mut emit, &globals, &Api::new(client), &args("8")).await;
        let took = started.elapsed();
        assert!(took <= Duration::from_secs(8) + DEADLINE_GRACE, "{took:?}");
        let e = result.expect_err("no check answered");
        assert_eq!(e.exit_code(), 8, "{e}");
        let ErrorKind::StillPending { resume, waited, .. } = e.kind() else { panic!("{e:?}") };
        // What the watch really waited, and twice that to resume.
        assert_eq!(*waited, took);
        assert_eq!(
            resume.to_string(),
            format!("fjo notification watch -i 5s --timeout {}", Timeout::after(took * 2))
        );
        assert_eq!(buf.text(), "");
        assert_eq!(request_bound("5".parse().expect("an interval")), MIN_REQUEST_TIME);
        assert_eq!(request_bound("1m".parse().expect("an interval")), Duration::from_secs(120));
    }

    /// Bug this prevents: the retry layer waiting out a `Retry-After: 120` (or backing off) past
    /// the deadline, so a watch with the default retry policy ran minutes over `--timeout`. A
    /// retry whose wait would end past the bound is not made; the check fails, and the watch ends
    /// by the deadline plus the grace.
    #[tokio::test(start_paused = true)]
    async fn a_retry_wait_cannot_carry_the_watch_past_its_deadline() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", |c| {
            match c.query_param("since") {
                None => t::paged(c, &json!([thread(1, T1)]).to_string()),
                // The check at 5s is rate limited, with two minutes to wait.
                Some(_) => Canned::json(429, r#"{"message":"slow down"}"#)
                    .with_header("retry-after", "120"),
            }
        }));
        let client =
            forgejo_core::http::Client::builder(t::BASE, forgejo_core::http::Auth::token("t"))
                .transport(fake)
                .retry(forgejo_core::http::RetryPolicy::default())
                .probe_404(false)
                .build()
                .expect("a client");
        let globals = GlobalOpts::default();
        let table = FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD);
        let (mut emit, buf) = t::buffered(&globals, table, &Term::piped());
        let started = Instant::now();
        let result = watch(&mut emit, &globals, &Api::new(client), &args("8")).await;
        let took = started.elapsed();
        assert!(took <= Duration::from_secs(8) + DEADLINE_GRACE, "{took:?}");
        let e = result.expect_err("the latest check failed");
        assert!(matches!(e.kind(), ErrorKind::RateLimited { .. }), "{e:?}");
        assert!(buf.text().starts_with("1\t"), "the first check was printed");
    }

    /// Bug this prevents: with no deadline (`--timeout 0`), nothing bounded a request's retries,
    /// so one `Retry-After: 120` held a check for two minutes though the help says each request
    /// gives up after its bound, retries included. The rate-limited check fails at once, and it is
    /// the next check that waits as long as the server asked (here a 503, whose `Retry-After`
    /// counts as a 429's does); it ends the watch with its own (non-transient) answer.
    #[tokio::test(start_paused = true)]
    async fn a_retry_wait_cannot_stretch_a_request_past_its_bound_without_a_deadline() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        // The capability probe answered, so the default policy has no reason to wait on it.
        let nodeinfo = r#"{"software":{"name":"forgejo","version":"17.0.4+gitea-1.22.0"}}"#;
        let fake = t::on(fake, "GET", "/api/v1/nodeinfo", Canned::json(200, nodeinfo));
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", move |_| match counter
            .fetch_add(1, Ordering::SeqCst)
        {
            0 => Canned::json(503, r#"{"message":"slow down"}"#).with_header("retry-after", "120"),
            _ => Canned::json(404, r#"{"message":"gone"}"#),
        }));
        let client =
            forgejo_core::http::Client::builder(t::BASE, forgejo_core::http::Auth::token("t"))
                .transport(fake)
                .retry(forgejo_core::http::RetryPolicy::default())
                .probe_404(false)
                .build()
                .expect("a client");
        let globals = GlobalOpts::default();
        let table = FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD);
        let (mut emit, _buf) = t::buffered(&globals, table, &Term::piped());
        let started = Instant::now();
        let said = crate::output::capture::install_stderr();
        let result = watch(&mut emit, &globals, &Api::new(client), &args("0")).await;
        crate::output::capture::release_stderr();
        let took = started.elapsed();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the 503 was not retried: {result:?}");
        assert_eq!(result.expect_err("the second check is refused").exit_code(), 5);
        assert_eq!(took, Duration::from_secs(120), "as long as the server asked");
        assert!(said.text().contains("could not poll"), "the check itself ended: {}", said.text());
        assert!(said.text().contains("not asking again for 2m"), "{}", said.text());
    }

    /// A check is due an interval after the last one, and none is started once that is past the
    /// deadline: the watch waits out the deadline instead.
    #[tokio::test(start_paused = true)]
    async fn no_check_is_started_past_the_deadline() {
        let fake = inbox();
        let started = Instant::now();
        // Checks at 0s, 5s and 10s; the next would be due at 15s, past the 12s deadline.
        let (result, _) = run_watch(Arc::clone(&fake), &GlobalOpts::default(), &args("12")).await;
        result.expect("the last check answered");
        assert_eq!(started.elapsed(), Duration::from_secs(12));
        let checks = t::calls(&fake, "GET", "/api/v1/notifications")
            .iter()
            .filter(|c| c.query_param("page").is_none_or(|p| p == "1"))
            .count();
        assert_eq!(checks, 3, "0s, 5s and 10s");
    }

    /// `--page` picks a page of a list; a watch is a stream with no pages, so it is refused.
    #[test]
    fn page_is_refused_on_a_watch() {
        let fake = inbox();
        let e = t::run_captured(
            &["notification", "watch", "--page", "2"],
            Arc::clone(&fake),
            t::checkout,
        )
        .0
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(t::calls(&fake, "GET", "/api/v1/notifications").is_empty());
    }

    /// Bug this prevents: a watch with `--until` (fixed at start) matching nothing that arrives,
    /// silently, forever.
    #[test]
    fn until_is_refused_on_a_watch() {
        let fake = inbox();
        // Refused as such, not as a backwards window whose "swap them" leads to this refusal.
        let run = ["notification", "watch", "--since", "2026-02-01", "--until", "2026-01-01"];
        let e = t::run_captured(&run, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not a watch"), "{e}");
        assert!(t::calls(&fake, "GET", "/api/v1/notifications").is_empty());
        // The suggested listing stays on the inbox the watch named: its `-R`, and that `-R`'s host.
        let run = ["notification", "watch", "-R", "h.example/o/r", "--until", "2026-01-01"];
        let e = t::run_captured(&run, Arc::clone(&fake), t::checkout).0.unwrap_err();
        let text = e.to_string();
        assert!(text.contains("--host h.example -R o/r --until 20"), "{text}");
        t::assert_pasteable(&text);
    }

    /// Bug this prevents: a thread a capped walk returned twice filling the cap's `+ 1`, so the
    /// watch said nothing was left out when more threads matched.
    #[tokio::test(start_paused = true)]
    async fn a_repeated_thread_does_not_hide_that_the_first_poll_was_capped() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = Arc::new(t::on_fn(fake, "GET", "/api/v1/notifications", |c| {
            // Page 1 ends with 2 and page 2 starts with it again; 1 is past the cap of 2.
            let rows = match c.query_param("page").unwrap_or("1") {
                "1" => json!([thread(3, T2), thread(2, T1)]),
                "2" => json!([thread(2, T1), thread(1, T1)]),
                _ => json!([]),
            };
            Canned::json(200, rows.to_string())
        }));
        let globals = GlobalOpts { limit: Some(2), ..GlobalOpts::default() };
        let (result, out) = run_watch(Arc::clone(&fake), &globals, &args("1")).await;
        result.unwrap();
        let ids: Vec<&str> = out.lines().filter_map(|l| l.split('\t').next()).collect();
        assert_eq!(ids, ["2", "3"], "{out}");
        // The walk read past the repeat to the third distinct thread, which is how it knows.
        let pages = t::calls(&fake, "GET", "/api/v1/notifications");
        assert!(pages.iter().any(|c| c.query_param("page") == Some("2")), "{pages:?}");
    }
}
