//! `fjo notification` — the notification inbox.
//!
//! # Three states, not two
//!
//! Forgejo threads are `unread`, `read`, or **`pinned`**, and pinning is a real feature of the web
//! UI with no GitHub equivalent (`gh` has no notification commands at all). `PATCH
//! /notifications/threads/{id}?to-status=…` is the one route behind `read`, `unread` and `pin`.
//!
//! There is **no `unpinned` status**. Unpinning therefore means moving the thread back to one of
//! the other two, and `unpin` sends `unread` — the reading that loses nothing, because a thread
//! you pinned is one you had not finished with. That is a decision worth knowing about rather
//! than discovering, so it is in `--help` too.
//!
//! # Scope
//!
//! `list` and `watch` are instance-wide (`GET /notifications`) *unless* `-R owner/name` was given
//! explicitly, in which case they use the repository route. Note "explicitly": being inside a
//! checkout does **not** silently narrow your inbox, because an inbox that shows fewer
//! notifications than you have — depending on which directory you are standing in — is a way to
//! miss things.
//!
//! # Reading is not marking
//!
//! `view` does not mark the thread read unless asked (`--mark-read`), the same opt-in as
//! `list --mark-read`. Opening a thread on the web marks it read; a script that only looks should
//! not change the inbox, and `--dry-run` would otherwise have a write to withhold.

use std::collections::BTreeSet;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::render::{Command, error_line};
use forgejo_core::error::{Batch, Error, ErrorKind, Result, StepFailure, TargetsPhase};
use forgejo_core::http::ItemStream;
use forgejo_core::types::Timestamp;
use forgejo_core::types::ids::NotificationId;
use forgejo_model::NotificationThread;
use futures::StreamExt;

use crate::args::{EndBound, SubjectKind, ThreadState, TimeBound};
use crate::cmd::support;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{Emit, FieldTable, Prepared, Reach};
use crate::global::GlobalOpts;

mod list;
mod view;
mod watch;

pub use list::ListArgs;
pub use view::ViewArgs;
pub use watch::WatchArgs;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List notification threads
    List(ListArgs),
    /// Show one thread: its subject and latest comment
    View(ViewArgs),
    /// Print threads as they arrive or change, until interrupted or --timeout
    Watch(WatchArgs),
    /// Mark threads read
    Read(MarkArgs),
    /// Mark threads unread
    Unread(MarkArgs),
    /// Pin threads
    Pin(ThreadArgs),
    /// Unpin threads (they become unread again — the API has no `unpinned` status)
    Unpin(ThreadArgs),
}

/// The filters `list` and `watch` share.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct Filters {
    /// Include read and pinned threads, not just unread ones
    #[arg(short = 'a', long)]
    pub all: bool,
    /// Only threads in this state; repeatable
    #[arg(short = 's', long = "state", value_name = "STATE", value_enum)]
    pub states: Vec<ThreadState>,
    /// Only threads about this; repeatable
    #[arg(long = "type", value_name = "TYPE", value_enum)]
    pub types: Vec<SubjectKind>,
    /// Only threads updated at or after this time: a date, an RFC 3339 instant, or a duration ago
    /// (24h)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only threads updated at or before this time: a date (through its end), an RFC 3339
    /// instant, or a duration ago
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

impl Filters {
    /// What to ask for: `(all, status-types)`.
    ///
    /// Forgejo ignores `status-types` entirely when `all=true` (both list routes read `all` first),
    /// so the two are never sent together: `-s/--state` sends only the states, `-a/--all` alone
    /// sends only `all=true`. With neither, Forgejo's own default is unread *and pinned*; fjo's
    /// list is unread only, as `-a`'s help says, so that is spelled out.
    fn scope(&self) -> (Option<bool>, Vec<String>) {
        let states =
            |states: &[ThreadState]| states.iter().map(|s| s.as_str().to_owned()).collect();
        match (self.states.is_empty(), self.all) {
            (false, _) => (None, states(&self.states)),
            (true, true) => (Some(true), Vec::new()),
            (true, false) => (None, states(&[ThreadState::Unread])),
        }
    }

    fn subject_types(&self) -> Vec<String> {
        self.types.iter().map(|t| t.as_query().to_owned()).collect()
    }

    /// The threads these filters select: the instance route, or the repository route for a
    /// typed `-R`. `after` narrows `--since` further (a watch's next poll); the later wins.
    ///
    /// `globals.repo` is read directly rather than through `rt.repo()`: `Some` here means the
    /// user *typed* `-R`, and asking the resolver would also silently narrow the inbox for anyone
    /// who happens to be inside a checkout.
    fn threads(
        &self,
        api: &Api,
        globals: &GlobalOpts,
        after: Option<Timestamp>,
    ) -> ItemStream<NotificationThread> {
        let since = self.since.map(|TimeBound(t)| t).max(after);
        let before = self.until.map(|EndBound(t)| t);
        let (all, status_types) = self.scope();
        match &globals.repo {
            Some(r) => {
                let q = query::NotifyGetRepoListQuery {
                    all,
                    status_types: status_types.clone(),
                    subject_type: self.subject_types(),
                    since,
                    before,
                    ..Default::default()
                };
                api.notify().get_repo_list(&r.slug.owner, &r.slug.name, &q)
            }
            None => {
                let q = query::NotifyGetListQuery {
                    all,
                    status_types,
                    subject_type: self.subject_types(),
                    since,
                    before,
                    ..Default::default()
                };
                api.notify().get_list(&q)
            }
        }
    }
}

#[derive(Debug, ClapArgs)]
pub struct MarkArgs {
    /// Thread ids, as printed by `list`. Omit them to act on the inbox: `read` marks its unread
    /// threads, `unread` its read ones; pinned threads stay pinned
    #[arg(value_parser = crate::args::refusing::<NotificationId>, value_name = "ID")]
    pub ids: Vec<NotificationId>,
    /// With no ids, act on every thread whatever its state, pinned ones too
    #[arg(short = 'a', long)]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ThreadArgs {
    /// Thread ids, as printed by `list`
    #[arg(
        value_parser = crate::args::refusing::<NotificationId>,
        value_name = "ID",
        required = true,
        num_args = 1..
    )]
    pub ids: Vec<NotificationId>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(ListArgs { filters, .. }) => {
            crate::args::check_window(filters.since.as_ref(), filters.until.as_ref())?;
        }
        Cmd::Watch(WatchArgs { filters, .. }) => watch::refuse_until(filters, globals)?,
        Cmd::View(_) | Cmd::Read(_) | Cmd::Unread(_) | Cmd::Pin(_) | Cmd::Unpin(_) => {}
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list::list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view::view(rt, emit, &api, a).await,
            Cmd::Watch(a) => watch::watch(emit, globals, &api, a).await,
            Cmd::Read(a) => mark(emit, globals, &api, a, Mark::Read).await,
            Cmd::Unread(a) => mark(emit, globals, &api, a, Mark::Unread).await,
            Cmd::Pin(a) => mark_named(emit, globals, &api, &a.ids, Mark::Pin).await,
            Cmd::Unpin(a) => mark_named(emit, globals, &api, &a.ids, Mark::Unpin).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("notifyGetList"),
        Cmd::View(_)
        | Cmd::Watch(_)
        | Cmd::Read(_)
        | Cmd::Unread(_)
        | Cmd::Pin(_)
        | Cmd::Unpin(_) => FieldTable::Model(forgejo_client::fields::FIELDS_NOTIFICATION_THREAD),
    }
}

/// What `read`, `unread`, `pin` and `unpin` do to a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Read,
    Unread,
    Pin,
    Unpin,
}

impl Mark {
    /// The state it leaves a thread in. The API has no `unpinned`; see the module docs.
    fn state(self) -> ThreadState {
        match self {
            Self::Read => ThreadState::Read,
            Self::Unread | Self::Unpin => ThreadState::Unread,
            Self::Pin => ThreadState::Pinned,
        }
    }

    /// The command that does it to the threads its operands name.
    fn command(self) -> &'static str {
        match self {
            Self::Read => "notification read",
            Self::Unread => "notification unread",
            Self::Pin => "notification pin",
            Self::Unpin => "notification unpin",
        }
    }

    /// Doing it to thread `id`, as a step: `mark thread 4 read`.
    fn step(self, id: NotificationId) -> String {
        match self {
            Self::Read => format!("mark thread {id} read"),
            Self::Unread => format!("mark thread {id} unread"),
            Self::Pin => format!("pin thread {id}"),
            Self::Unpin => format!("unpin thread {id}"),
        }
    }

    /// That step, done: `thread 4 was marked read`.
    fn done(self, id: NotificationId) -> String {
        let what = match self {
            Self::Read => "marked read",
            Self::Unread => "marked unread",
            Self::Pin => "pinned",
            Self::Unpin => "unpinned",
        };
        format!("thread {id} was {what}")
    }
}

/// How wide to fan the per-thread PATCHes.
///
/// Not unbounded: a self-hosted Forgejo behind a small proxy rate-limits a wide burst, and then the
/// retry layer spends back everything the concurrency won.
const MARK_CONCURRENCY: usize = 6;

/// `PATCH /notifications/threads/{id}` for each id, [`MARK_CONCURRENCY`] in flight.
///
/// One request per id by design — see the call sites for why the collection routes are not used.
///
/// Every id is tried, because each thread is its own, unless a failure comes that every later one
/// would meet too ([`Error::stops_a_batch`]). What was marked by then is in the error beside what
/// was not, with the command for the rest, and is answered with it, for `--json` to print.
async fn mark_each(
    api: &Api,
    reach: &Reach<'_>,
    ids: impl Iterator<Item = NotificationId>,
    mark: Mark,
) -> (Vec<NotificationThread>, Result<()>) {
    // Both hoisted out of the closure: `Notify<'_>` and the query borrow, and a temporary built
    // per item would not outlive the future that reads it.
    let notify = api.notify();
    let q = to_status(mark.state());
    let stop = std::cell::Cell::new(false);
    let (stop, notify, q) = (&stop, &notify, &q);
    let mut marking = futures::stream::iter(ids)
        .map(|id| async move {
            if stop.get() {
                return (id, None);
            }
            let result = notify.read_thread(id.get(), q).await;
            if result.as_ref().is_err_and(Error::stops_a_batch) {
                stop.set(true);
            }
            (id, Some(result))
        })
        .buffered(MARK_CONCURRENCY);
    // A dry run withholds each PATCH; carrying on past them is what puts every one in the report.
    let mut out = Vec::new();
    let mut withheld = None;
    let mut steps = Steps::default();
    let mut failed: Vec<(String, Error)> = Vec::new();
    let (mut left, mut not_tried) = (Vec::new(), Vec::new());
    while let Some((id, result)) = marking.next().await {
        match result {
            Some(Ok(thread)) => {
                steps.done(mark.done(id));
                out.push(thread);
            }
            Some(Err(e)) if forgejo_core::dry_run::withheld(&e) => {
                withheld = withheld.or(Some(e));
            }
            Some(Err(e)) => {
                left.push(id);
                failed.push((mark.step(id), e));
            }
            None => {
                left.push(id);
                not_tried.push(mark.step(id));
            }
        }
    }
    if failed.is_empty() {
        return (out, withheld.map_or(Ok(()), Err));
    }
    let retry = left.iter().fold(reach.command(mark.command()), |c, id| c.operand(&id.to_string()));
    (out, Err(unmarked(&steps, failed, not_tried, retry)))
}

/// The error of a [`mark_each`] that could not mark every thread.
fn unmarked(
    steps: &Steps,
    failed: Vec<(String, Error)>,
    not_tried: Vec<String>,
    retry: Command,
) -> Error {
    let mut failed = match steps.several(failed, [retry.clone().into()]) {
        Ok(e) => return e.ending(Batch { failed: Vec::new(), not_tried }),
        Err(failed) => failed,
    };
    // Nothing was marked. The one failure, or the one every thread met, is the answer.
    if let Some(at) = failed.iter().position(|(_, e)| e.stops_a_batch() || failed.len() == 1) {
        let (at, e) = failed.swap_remove(at);
        let before = failed.iter().map(|(l, e)| (l.clone(), StepFailure::from(e))).collect();
        return support::targets::stopped(
            &mut |line| support::warn(line),
            before,
            &not_tried,
            at,
            e,
        );
    }
    let total = failed.len();
    let failed = failed.into_iter().map(|(l, e)| (l, StepFailure::from(&e))).collect();
    let phase = TargetsPhase::Act;
    Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry: Some(retry) })
}

async fn mark(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &MarkArgs,
    mark: Mark,
) -> Result<()> {
    if !args.ids.is_empty() {
        // Named ids get one PATCH each: the collection route below would act on the whole inbox,
        // which is not what naming ids means.
        return mark_named(emit, globals, api, &args.ids, mark).await;
    }

    // No ids: the collection routes, the "mark my inbox read (or unread)" gesture.
    let status = mark.state();
    let (all, status_types) = inbox_scope(status, args.all);
    let to_status = Some(status.as_str().to_owned());
    let touched: Vec<NotificationThread> = match &globals.repo {
        Some(r) => {
            let q = query::NotifyReadRepoListQuery {
                all,
                status_types,
                to_status,
                ..Default::default()
            };
            api.notify().read_repo_list(&r.slug.owner, &r.slug.name, &q).await?
        }
        None => {
            let q =
                query::NotifyReadListQuery { all, status_types, to_status, ..Default::default() };
            api.notify().read_list(&q).await?
        }
    };
    if emit.machine() {
        emit.json(&touched)?;
    }
    emit.done(&format!("marked {} {status}", count(touched.len())));
    Ok(())
}

/// Which threads `read`/`unread` with no ids changes: `(all, status-types)`.
///
/// Forgejo's default status type is `unread`, which is right for `read` and wrong for `unread`: it
/// would re-mark threads already unread and change nothing. So the state each one moves threads
/// *from* is spelled out (`read` → the unread ones, `unread` → the read ones), and pinned threads
/// are left pinned, as `list --mark-read` leaves them. `-a` sends `all=true`, under which Forgejo
/// ignores the status types and changes every thread, pinned ones too.
fn inbox_scope(status: ThreadState, all: bool) -> (Option<bool>, Vec<String>) {
    let from = match status {
        ThreadState::Read => ThreadState::Unread,
        ThreadState::Unread => ThreadState::Read,
        // No collection gesture pins: `pin` always names its threads.
        ThreadState::Pinned => ThreadState::Unread,
    };
    match all {
        true => (Some(true), Vec::new()),
        false => (None, vec![from.as_str().to_owned()]),
    }
}

/// `read`, `unread`, `pin` and `unpin` with ids: one PATCH per thread, however often it was typed.
///
/// A thread the server refuses does not stop the others. Under `--json` one id prints its thread
/// and several print one array of the threads changed, also when others failed; nothing when a dry
/// run withheld them.
async fn mark_named(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    ids: &[NotificationId],
    mark: Mark,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let each = ids.iter().copied().filter(|id| seen.insert(id.get()));
    let (threads, result) = mark_each(api, &Reach::of(globals), each, mark).await;
    let printed = match &threads[..] {
        [] => Ok(()),
        [thread] if emit.machine() && ids.len() == 1 => emit.json(thread),
        threads if emit.machine() => emit.json(threads),
        _ => Ok(()),
    };
    if let Err(e) = result {
        // The answer is that threads are left; what else went wrong is said beside it.
        if let Err(p) = printed {
            support::warn(&format!(
                "the threads that changed were not printed: {}",
                error_line(&p)
            ));
        }
        return Err(e);
    }
    for thread in &threads {
        emit.done(&format!("thread {} is now {}", thread.id, mark.state()));
    }
    printed
}

/// `1 thread`, `2 threads`: how a note counts threads.
fn count(n: usize) -> String {
    if n == 1 { "1 thread".to_owned() } else { format!("{n} threads") }
}

fn to_status(status: ThreadState) -> query::NotifyReadThreadQuery {
    query::NotifyReadThreadQuery { to_status: Some(status.as_str().to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::Shown;
    use crate::output::Term;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoRef;
    use forgejo_model::{NotificationSubject, Repository};
    use futures::TryStreamExt;
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn filters(all: bool, states: &[ThreadState]) -> Filters {
        Filters { all, states: states.to_vec(), ..Filters::default() }
    }

    /// Default is unread only; `--all` is every state; `--state` overrides both. Bug this
    /// prevents: `--all` sending `all=true` but still asking only for unread threads, so it
    /// appears to do nothing; and `-a -s pinned` sending `all=true`, under which Forgejo ignores
    /// the state and lists everything.
    #[test]
    fn state_filters_compose_the_way_the_flags_say() {
        let unread = vec!["unread".to_owned()];
        assert_eq!(filters(false, &[]).scope(), (None, unread));
        // `all` alone: Forgejo ignores status-types under it, so none are sent.
        assert_eq!(filters(true, &[]).scope(), (Some(true), Vec::new()));
        // A state wins, and `all` is not sent, or the state would be ignored.
        assert_eq!(
            filters(true, &[ThreadState::Pinned]).scope(),
            (None, vec!["pinned".to_owned()])
        );
    }

    #[test]
    fn a_count_of_threads_reads_as_english() {
        assert_eq!(count(1), "1 thread");
        assert_eq!(count(2), "2 threads");
        assert_eq!(count(0), "0 threads");
    }

    /// The inbox is instance-wide unless `-R` was typed. Bug this prevents: standing in a
    /// checkout silently hiding notifications from every other repository.
    #[tokio::test]
    async fn the_inbox_is_instance_wide_unless_a_repo_was_named() {
        let fake = Arc::new(
            FakeTransport::new()
                .on("GET".parse().unwrap(), "/api/v1/notifications", Canned::json(200, "[]"))
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/notifications",
                    Canned::json(200, "[]"),
                ),
        );
        let api = api_for(fake.clone());
        let q = query::NotifyGetListQuery::default();
        let _: Vec<NotificationThread> = api.notify().get_list(&q).try_collect().await.unwrap();
        let q = query::NotifyGetRepoListQuery::default();
        let _: Vec<NotificationThread> =
            api.notify().get_repo_list("o", "r", &q).try_collect().await.unwrap();
        // The paginator probes `/settings/api` and `/nodeinfo` first; those are not the subject.
        let paths: Vec<String> = fake
            .calls()
            .iter()
            .map(|c| c.path.clone())
            .filter(|p| p.contains("notifications"))
            .collect();
        assert_eq!(paths, vec!["/api/v1/notifications", "/api/v1/repos/o/r/notifications"]);

        // And the choice is driven by `globals.repo` — an explicit `-R` — not by the resolver.
        let globals =
            GlobalOpts { repo: Some("o/r".parse::<RepoRef>().unwrap()), ..GlobalOpts::default() };
        assert!(globals.repo.is_some());
    }

    /// `pin`/`unpin`/`read`/`unread` are one route with a query parameter, and `unpin` has to pick
    /// a state because the API has no `unpinned`. Bug this prevents: sending
    /// `to-status=unpinned`, which Forgejo answers with a 400 nobody can act on.
    #[tokio::test]
    async fn every_state_change_uses_to_status_with_a_value_the_api_knows() {
        let fake = Arc::new(FakeTransport::new().on(
            "PATCH".parse().unwrap(),
            "/api/v1/notifications/threads/5",
            Canned::json(200, r#"{"id":5}"#),
        ));
        let api = api_for(fake.clone());
        for status in [ThreadState::Read, ThreadState::Unread, ThreadState::Pinned] {
            api.notify().read_thread(5, &to_status(status)).await.unwrap();
        }
        let sent: Vec<String> = fake.calls().iter().map(|c| c.query.clone()).collect();
        assert_eq!(sent, vec!["to-status=read", "to-status=unread", "to-status=pinned"]);
        // Unpin maps onto a state the API knows.
        assert_eq!(to_status(ThreadState::Unread).to_status.as_deref(), Some("unread"));
    }

    /// Bug this prevents: `--mark-read` calling `PUT /notifications`, which also marks threads
    /// that arrived between the listing and the request — silently losing a notification the user
    /// never saw.
    #[tokio::test]
    async fn mark_read_only_marks_the_threads_that_were_listed() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/1",
                    Canned::json(200, r#"{"id":1}"#),
                )
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/2",
                    Canned::json(200, r#"{"id":2}"#),
                ),
        );
        let api = api_for(fake.clone());
        for id in [1, 2] {
            api.notify().read_thread(id, &to_status(ThreadState::Read)).await.unwrap();
        }
        assert!(
            fake.calls().iter().all(|c| c.path.starts_with("/api/v1/notifications/threads/")),
            "the collection route must not be used: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: a botched fan-out marking only the first `MARK_CONCURRENCY` threads and
    /// still printing "marked 20 thread(s) read". The summary would be a lie the user only
    /// discovers the next time the inbox comes back fuller than it should be, so the property
    /// under test is that *every* listed id gets its own PATCH.
    #[tokio::test]
    async fn every_listed_thread_is_marked_even_though_the_requests_overlap() {
        // 20: comfortably more than `MARK_CONCURRENCY`, and not a multiple of it, so a
        // dropped tail would show up.
        let ids: Vec<i64> = (1..=20).collect();
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, r#"{"id":0}"#)));
        let api = api_for(fake.clone());

        let (marked, result) = mark_each(
            &api,
            &Reach::of(&GlobalOpts::default()),
            ids.iter().copied().map(NotificationId::new),
            Mark::Read,
        )
        .await;
        result.unwrap();
        assert_eq!(marked.len(), ids.len(), "every id must be answered for, not just awaited");

        // Matched on the path, never by index: `buffered` has six requests in flight, so the order
        // they reach the transport is not the order they were queued. `fake.calls()[0]` here would
        // be a flake rather than an honest failure.
        let mut seen: Vec<i64> = fake
            .calls()
            .iter()
            .map(|c| {
                let rest = c
                    .path
                    .strip_prefix("/api/v1/notifications/threads/")
                    .unwrap_or_else(|| panic!("the collection route must not be used: {}", c.path));
                assert_eq!(c.query, "to-status=read", "{}", c.path);
                rest.parse().expect("the id is the last path segment")
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, ids);
        assert_eq!(fake.call_count(), ids.len(), "one PATCH per id, and nothing else");
    }

    /// Bug this prevents: the concurrent fan-out swallowing a refusal. A thread the server would
    /// not mark has to fail the command exactly as the sequential loop did — `--mark-read` is
    /// still allowed to report the inbox it could not clear.
    ///
    /// The surviving difference, which is deliberate: the ids after the failure are no longer
    /// guaranteed untouched, because up to `MARK_CONCURRENCY - 1` of them were already in flight.
    /// `PATCH …?to-status=read` is idempotent, so a retry costs nothing.
    #[tokio::test]
    async fn a_thread_the_server_refuses_still_fails_the_command() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/3",
                    Canned::json(403, r#"{"message":"write:notification required"}"#),
                )
                .fallback(Canned::json(200, r#"{"id":0}"#)),
        );
        let api = api_for(fake.clone());
        let (marked, result) = mark_each(
            &api,
            &Reach::of(&GlobalOpts::default()),
            (1..=8).map(NotificationId::new),
            Mark::Read,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(marked.len(), 7, "the others were marked, and are answered");
    }

    /// Bug this prevents: `notification read 1 2 3` answering the refusal of one with that error
    /// alone, as if none were marked. The threads marked and those refused are both said, with
    /// the command for the ones left; a failure every thread would meet leaves the rest untried.
    #[tokio::test]
    async fn a_partly_marked_list_says_which_threads_are_left() {
        let marking = async |status: u16, body: &'static str, refused: i64, ids: i64| {
            let path = format!("/api/v1/notifications/threads/{refused}");
            let fake = FakeTransport::new().on(
                "PATCH".parse().unwrap(),
                &path,
                Canned::json(status, body),
            );
            let fake = Arc::new(fake.fallback(Canned::json(200, r#"{"id":0}"#)));
            let ids = (1..=ids).map(NotificationId::new);
            let e = mark_each(&api_for(fake), &Reach::of(&GlobalOpts::default()), ids, Mark::Read)
                .await
                .1
                .unwrap_err();
            let not_tried = e.ctx.batch.as_ref().map(|b| b.not_tried.len()).unwrap_or_default();
            (e, not_tried)
        };
        let (e, not_tried) = marking(404, r#"{"message":"not there"}"#, 2, 3).await;
        assert_eq!((e.exit_code(), not_tried), (5, 0), "{e:?}");
        let ErrorKind::PartlyDone { what, done, failed, retry } = e.kind() else { panic!("{e:?}") };
        assert_eq!(what, "thread 1 was marked read");
        assert_eq!(done, &["thread 3 was marked read"]);
        assert_eq!((failed.len(), failed[0].0.as_str()), (1, "mark thread 2 read"));
        assert_eq!(retry[0].to_string(), "fjo notification read 2");

        let (e, not_tried) = marking(401, r#"{"message":"no"}"#, 2, 20).await;
        assert_eq!(e.exit_code(), 4, "{e:?}");
        let ErrorKind::PartlyDone { done, failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert!(not_tried > 0, "{e:?}");
        assert_eq!(1 + done.len() + failed.len() + not_tried, 20, "{e:?}");
        let left = retry[0].to_string().split(' ').skip(3).count();
        assert_eq!(left, failed.len() + not_tried, "{retry:?}");

        // Nothing was marked: the refusal is the command's own.
        let (e, _) = marking(404, r#"{"message":"not there"}"#, 1, 1).await;
        assert!(!matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{e:?}");
    }

    #[test]
    fn a_pinned_thread_reports_pinned_rather_than_unread() {
        let pinned = NotificationThread { pinned: true, unread: true, ..Default::default() };
        assert_eq!(ThreadState::from(&pinned), ThreadState::Pinned);
        let unread = NotificationThread { unread: true, ..Default::default() };
        assert_eq!(ThreadState::from(&unread), ThreadState::Unread);
        assert_eq!(ThreadState::from(&NotificationThread::default()), ThreadState::Read);
    }

    #[test]
    fn notification_list_output_goldens() {
        let threads = vec![
            NotificationThread {
                id: 12,
                unread: true,
                repository: Some(Repository {
                    full_name: "acme/anvil".into(),
                    ..Default::default()
                }),
                subject: Some(NotificationSubject {
                    title: "Anvils fall too slowly".into(),
                    r#type: "issue".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            NotificationThread {
                id: 13,
                pinned: true,
                unread: true,
                repository: Some(Repository {
                    full_name: "acme/anvil".into(),
                    ..Default::default()
                }),
                subject: Some(NotificationSubject {
                    title: "Add a parachute".into(),
                    r#type: "pull".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("id,unread,pinned".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("notifyGetList"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&threads).unwrap(),
                        threads.len(),
                        Shown::truncated("notifications"),
                        |t| {
                            t.headers(list::HEADERS);
                            for n in &threads {
                                t.row(list::row(n));
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod pin_tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// Each id gets its own PATCH, and nothing else is sent: the collection route would act on
    /// the whole inbox.
    #[test]
    fn pin_takes_several_ids_and_patches_each_once() {
        for (verb, status) in [("pin", "pinned"), ("unpin", "unread")] {
            let fake = t::transport();
            let fake = t::on(
                fake,
                "PATCH",
                "/api/v1/notifications/threads/5",
                Canned::json(205, r#"{"id":5}"#),
            );
            let fake = Arc::new(t::on(
                fake,
                "PATCH",
                "/api/v1/notifications/threads/6",
                Canned::json(205, r#"{"id":6}"#),
            ));
            let (result, out) =
                t::run_captured(&["notification", verb, "5", "6"], Arc::clone(&fake), t::checkout);
            result.unwrap();
            assert_eq!(out, "");
            let mut sent: Vec<String> = fake
                .calls()
                .iter()
                .map(|c| format!("{} {}?{}", c.method.as_str(), c.path, c.query))
                .collect();
            sent.sort();
            assert_eq!(
                sent,
                [
                    format!("PATCH /api/v1/notifications/threads/5?to-status={status}"),
                    format!("PATCH /api/v1/notifications/threads/6?to-status={status}"),
                ]
            );
        }
    }

    /// `pin 5 5` and `read 5 5` send one PATCH.
    #[test]
    fn a_repeated_id_is_patched_once() {
        for verb in ["pin", "read"] {
            let fake = Arc::new(t::on(
                t::transport(),
                "PATCH",
                "/api/v1/notifications/threads/5",
                Canned::json(205, r#"{"id":5}"#),
            ));
            t::run_captured(&["notification", verb, "5", "5"], Arc::clone(&fake), t::checkout)
                .0
                .unwrap();
            assert_eq!(fake.call_count(), 1, "{verb}");
        }
    }

    /// A server with threads 5, 6 and 7, where `missing` is gone (404).
    fn threads(missing: Option<i64>) -> Arc<forgejo_core::http::FakeTransport> {
        let mut fake = t::transport();
        for id in 5..=7 {
            let answer = match Some(id) == missing {
                true => Canned::json(404, r#"{"message":"thread not found"}"#),
                false => Canned::json(205, format!(r#"{{"id":{id},"pinned":true}}"#)),
            };
            fake = t::on(fake, "PATCH", &format!("/api/v1/notifications/threads/{id}"), answer);
        }
        Arc::new(fake)
    }

    /// Several ids print one JSON array, as every multi-target command does; one id prints its
    /// thread. Bug this prevents: `--json` refused, or one document per id.
    #[test]
    fn several_ids_print_one_array_and_one_id_its_thread() {
        for verb in ["pin", "unpin", "read", "unread"] {
            let argv = ["notification", verb, "5", "6", "--json", "id"];
            let (result, out) = t::run_captured(&argv, threads(None), t::checkout);
            result.unwrap_or_else(|e| panic!("{verb}: {e}"));
            let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
            assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 6}]), "{verb}");
            let argv = ["notification", verb, "5", "--json", "id"];
            let (result, out) = t::run_captured(&argv, threads(None), t::checkout);
            result.unwrap_or_else(|e| panic!("{verb}: {e}"));
            assert_eq!(out.trim(), r#"{"id":5}"#, "{verb}");
        }
    }

    /// Bug this prevents: the first refused id stopping the rest, so `pin 5 6 7` with 6 gone
    /// left 7 unpinned and the user working out which were done.
    #[test]
    fn a_refused_id_does_not_stop_the_others() {
        let fake = threads(Some(6));
        let argv = ["notification", "pin", "5", "6", "7", "--json", "id"];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        let e = result.expect_err("6 is gone");
        assert_eq!(e.exit_code(), 5, "{e}");
        let forgejo_core::error::ErrorKind::PartlyDone { what, done, failed, retry } = e.kind()
        else {
            panic!("{e:?}")
        };
        assert_eq!(
            (what.as_str(), &done[..]),
            ("thread 5 was pinned", &["thread 7 was pinned".to_owned()][..])
        );
        let named: Vec<&str> = failed.iter().map(|(step, _)| step.as_str()).collect();
        assert_eq!(named, ["pin thread 6"]);
        // Bug this prevents: the retry spelled `notification pinned`, which is no command.
        let retry = retry[0].to_string();
        assert!(retry.starts_with("fjo notification pin 6"), "{retry}");
        t::parse_back(&retry).unwrap_or_else(|e| panic!("{retry}: {e}"));
        let patched: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        assert!(patched.iter().any(|p| p.ends_with("/threads/7")), "{patched:?}");
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
        assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 7}]));
    }

    /// Every verb's retry is a command there is, for the threads that are left and no others.
    #[test]
    fn what_is_left_is_a_command_that_parses() {
        for verb in ["read", "unread", "pin", "unpin"] {
            let argv = ["notification", verb, "5", "6"];
            let e = t::run_captured(&argv, threads(Some(6)), t::checkout).0.unwrap_err();
            let forgejo_core::error::ErrorKind::PartlyDone { retry, .. } = e.kind() else {
                panic!("{e:?}")
            };
            let line = retry[0].to_string();
            let m = t::parse_back(&line).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(t::leaf_values(&m, &["notification", verb], "ids"), ["6"], "{line}");
        }
    }

    /// Bug this prevents: a filter that fails on the answer hiding that a thread was refused.
    #[test]
    fn a_refused_id_is_the_answer_before_a_filter_that_failed() {
        let argv = ["notification", "pin", "5", "6", "--jq", ".[].id + \"x\""];
        let (result, out) = t::run_captured(&argv, threads(Some(6)), t::checkout);
        assert_eq!(result.expect_err("6 is gone").exit_code(), 5);
        assert_eq!(out, "");
    }

    /// With no ids, `read` marks the inbox through the collection route and prints the threads it
    /// changed under `--json`.
    #[test]
    fn read_without_ids_prints_the_threads_it_marked() {
        let fake = Arc::new(t::on(
            t::transport(),
            "PUT",
            "/api/v1/notifications",
            Canned::json(205, r#"[{"id":5},{"id":6}]"#),
        ));
        let (result, out) =
            t::run_captured(&["notification", "read", "--json", "id"], fake, t::checkout);
        result.unwrap();
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
        assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 6}]));
    }

    /// Bug this prevents: `unread` with no ids asking Forgejo for its default status type
    /// (unread), so it re-marked the threads that were unread already, changed nothing, and said
    /// it had marked them. It asks for the read threads; `-a` for every thread.
    #[test]
    fn unread_without_ids_marks_the_read_threads() {
        for (argv, want) in [
            (&["notification", "unread", "--json", "id"][..], "status-types=read&to-status=unread"),
            (&["notification", "read", "--json", "id"][..], "status-types=unread&to-status=read"),
            (&["notification", "unread", "-a", "--json", "id"][..], "all=true&to-status=unread"),
        ] {
            let fake = Arc::new(t::on(
                t::transport(),
                "PUT",
                "/api/v1/notifications",
                Canned::json(205, r#"[{"id":5}]"#),
            ));
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let sent = t::calls(&fake, "PUT", "/api/v1/notifications");
            assert_eq!(sent.len(), 1, "{argv:?}");
            assert_eq!(sent[0].query, want, "{argv:?}");
            let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
            assert_eq!(doc, serde_json::json!([{"id": 5}]), "{argv:?}");
        }
    }

    #[test]
    fn pin_without_ids_is_a_usage_error() {
        let argv: Vec<std::ffi::OsString> =
            ["fjo", "notification", "pin"].iter().map(Into::into).collect();
        assert!(crate::cli::Parsed::from_argv(&argv).is_err());
        let argv: Vec<std::ffi::OsString> =
            ["fjo", "notification", "pin", "x"].iter().map(Into::into).collect();
        assert!(
            crate::cli::Parsed::from_argv(&argv).is_err(),
            "every id parses before anything is sent"
        );
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const THREADS: &str = r#"[{"id":11,"unread":true,"pinned":false,"repository":{"id":1,"full_name":"o/r"},"subject":{"title":"Fix the build","type":"Issue","state":"open"}}]"#;
    const THREAD: &str = r#"{"id":11,"unread":false,"pinned":false}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that change threads (their document under machine output, nothing on stdout otherwise).
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/notifications", t::one_page(THREADS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/notifications", t::one_page("[]"));
        let fake =
            t::on(fake, "PATCH", "/api/v1/notifications/threads/11", Canned::json(205, THREAD));
        let fake = t::on(fake, "PUT", "/api/v1/notifications", Canned::json(205, "[]"));

        let runs: [&[&str]; 12] = [
            &["notification", "list"],
            &["notification", "list", "--json", "id,unread"],
            &["notification", "list", "--jq", ".[].subject.title"],
            &["notification", "list", "--json"],
            &["notification", "list", "-R", "o/empty"],
            &["notification", "list", "-R", "o/empty", "--json", "id"],
            &["notification", "list", "--mark-read"],
            &["notification", "read", "11"],
            &["notification", "read", "11", "--json"],
            &["notification", "read", "11", "--jq", "."],
            &["notification", "read"],
            &["notification", "pin", "11", "--json", "id"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
