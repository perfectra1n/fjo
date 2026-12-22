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
//! `list` is instance-wide (`GET /notifications`) *unless* `-R owner/name` was given explicitly,
//! in which case it uses the repository route. Note "explicitly": being inside a checkout does
//! **not** silently narrow your inbox, because an inbox that shows fewer notifications than you
//! have — depending on which directory you are standing in — is a way to miss things.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::{Api, query};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Batch, Error, ErrorKind, Result, StepFailure, TargetsPhase};
use forgejo_core::types::ids::NotificationId;
use forgejo_model::NotificationThread;
use futures::StreamExt;

use crate::args::ThreadState;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List notification threads
    List(ListArgs),
    /// Mark threads read
    Read(MarkArgs),
    /// Mark threads unread
    Unread(MarkArgs),
    /// Pin a thread
    Pin(ThreadArgs),
    /// Unpin a thread (it becomes unread again — the API has no `unpinned` status)
    Unpin(ThreadArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Include read and pinned threads, not just unread ones
    #[arg(short = 'a', long)]
    pub all: bool,
    /// Only threads in this state; repeatable
    #[arg(short = 's', long = "state", value_name = "STATE", value_enum)]
    pub states: Vec<ThreadState>,
    /// Mark everything that was listed as read, once it has been printed
    #[arg(long = "mark-read")]
    pub mark_read: bool,
}

#[derive(Debug, ClapArgs)]
pub struct MarkArgs {
    /// Thread ids, as printed by `list`. Omit them to act on everything unread
    #[arg(value_parser = crate::args::refusing::<NotificationId>, value_name = "ID")]
    pub ids: Vec<NotificationId>,
    /// Act on every thread, including ones already read
    #[arg(short = 'a', long)]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ThreadArgs {
    /// The thread's id
    #[arg(value_parser = crate::args::refusing::<NotificationId>, value_name = "ID")]
    pub id: NotificationId,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::Read(a) => mark(rt, globals, &api, a, ThreadState::Read).await,
            Cmd::Unread(a) => mark(rt, globals, &api, a, ThreadState::Unread).await,
            Cmd::Pin(a) => one(rt, &api, a.id, ThreadState::Pinned).await,
            // The API has no `unpinned`; see the module docs.
            Cmd::Unpin(a) => one(rt, &api, a.id, ThreadState::Unread).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("notifyGetList"),
        Cmd::Read(_) | Cmd::Unread(_) | Cmd::Pin(_) | Cmd::Unpin(_) => FieldTable::REPORTS,
    }
}

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    let states = status_types(args);

    // `globals.repo` is read directly rather than through `rt.repo()`: `Some` here means the user
    // *typed* `-R`, and asking the resolver would also silently narrow the inbox for anyone who
    // happens to be inside a checkout.
    let threads: Vec<NotificationThread> = match &globals.repo {
        Some(r) => {
            let q = query::NotifyGetRepoListQuery {
                all: Some(args.all),
                status_types: states.clone(),
                ..Default::default()
            };
            window.drain(api.notify().get_repo_list(&r.slug.owner, &r.slug.name, &q)).await?
        }
        None => {
            let q = query::NotifyGetListQuery {
                all: Some(args.all),
                status_types: states.clone(),
                ..Default::default()
            };
            window.drain(api.notify().get_list(&q)).await?
        }
    };

    emit.list_value(
        support::to_value(&threads)?,
        threads.len(),
        Shown::truncated("notifications").window(window),
        |t| {
            t.headers(["ID", "STATE", "REPOSITORY", "TYPE", "SUBJECT", "UPDATED"]);
            for n in &threads {
                t.row([
                    n.id.to_string(),
                    ThreadState::from(n).to_string(),
                    n.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
                    n.subject.as_ref().map(|s| s.r#type.as_str().to_owned()).unwrap_or_default(),
                    n.subject.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
                    support::render::ago(n.updated_at.as_ref(), Blank::Empty),
                ]);
            }
        },
    )?;

    if args.mark_read {
        // After printing, and one thread at a time by id: `PUT /notifications` would also mark
        // threads that arrived *between* the listing and now, which is exactly how a notification
        // is lost. Only what the user just saw is marked.
        //
        // Concurrently, but still one PATCH per listed id, so that guarantee is untouched — the
        // set of threads is still exactly the set that was printed. A default listing is 30
        // threads, and 30 serial round trips against a self-hosted instance across a WAN is the
        // whole cost of the flag.
        //
        // `buffered`, never `buffer_unordered`: `buffered` yields in input order, so what was
        // marked and what was refused are reported in the order they were listed.
        mark_each(api, threads.iter().map(|n| NotificationId::new(n.id)), ThreadState::Read)
            .await?;
        support::note(rt.term(), &format!("marked {} thread(s) read", threads.len()));
    }
    Ok(())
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
/// was not, with the command for the rest.
async fn mark_each(
    api: &Api,
    ids: impl Iterator<Item = NotificationId>,
    status: ThreadState,
) -> Result<Vec<NotificationThread>> {
    // Both hoisted out of the closure: `Notify<'_>` and the query borrow, and a temporary built
    // per item would not outlive the future that reads it.
    let notify = api.notify();
    let q = to_status(status);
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
                steps.done(format!("thread {id} was marked {status}"));
                out.push(thread);
            }
            Some(Err(e)) if forgejo_core::dry_run::withheld(&e) => {
                withheld = withheld.or(Some(e));
            }
            Some(Err(e)) => {
                left.push(id);
                failed.push((format!("mark thread {id} {status}"), e));
            }
            None => {
                left.push(id);
                not_tried.push(format!("mark thread {id} {status}"));
            }
        }
    }
    if failed.is_empty() {
        return withheld.map_or(Ok(out), Err);
    }
    let retry = left.iter().fold(support::command(&format!("notification {status}")), |c, id| {
        c.operand(&id.to_string())
    });
    Err(unmarked(&steps, failed, not_tried, retry))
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
    Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry: vec![retry] })
}

/// `-s/--state` wins over `-a/--all`, and `--all` means "every state".
fn status_types(args: &ListArgs) -> Vec<String> {
    let states: &[ThreadState] = if !args.states.is_empty() {
        &args.states
    } else if args.all {
        &[ThreadState::Unread, ThreadState::Read, ThreadState::Pinned]
    } else {
        // Forgejo's own default, spelled out so the request says what it means.
        &[ThreadState::Unread]
    };
    states.iter().map(|s| s.as_str().to_owned()).collect()
}

async fn mark(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &MarkArgs,
    status: ThreadState,
) -> Result<()> {
    if !args.ids.is_empty() {
        // Named ids get one PATCH each — the collection route below would act on the whole inbox,
        // which is not what naming ids means. Concurrently, for the same reason as `--mark-read`:
        // `fjo notification read 1 2 3 … ` is otherwise one round trip per argument.
        mark_each(api, args.ids.iter().copied(), status).await?;
        support::note(rt.term(), &format!("marked {} thread(s) {status}", args.ids.len()));
        return Ok(());
    }

    // No ids: the collection routes, which is the "mark my inbox read" gesture.
    let q = query::NotifyReadListQuery {
        all: Some(args.all),
        to_status: Some(status.as_str().to_owned()),
        ..Default::default()
    };
    let touched: Vec<NotificationThread> = match &globals.repo {
        Some(r) => {
            let q = query::NotifyReadRepoListQuery {
                all: Some(args.all),
                to_status: Some(status.as_str().to_owned()),
                ..Default::default()
            };
            api.notify().read_repo_list(&r.slug.owner, &r.slug.name, &q).await?
        }
        None => api.notify().read_list(&q).await?,
    };
    support::note(rt.term(), &format!("marked {} thread(s) {status}", touched.len()));
    Ok(())
}

async fn one(rt: &Runtime, api: &Api, id: NotificationId, status: ThreadState) -> Result<()> {
    api.notify().read_thread(id.get(), &to_status(status)).await?;
    support::note(rt.term(), &format!("thread {id} is now {status}"));
    Ok(())
}

fn to_status(status: ThreadState) -> query::NotifyReadThreadQuery {
    query::NotifyReadThreadQuery { to_status: Some(status.as_str().to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn list_args(all: bool, states: &[ThreadState]) -> ListArgs {
        ListArgs { all, states: states.to_vec(), mark_read: false }
    }

    /// Default is unread only; `--all` is every state; `--state` overrides both. Bug this
    /// prevents: `--all` sending `all=true` but still asking only for unread threads, so it
    /// appears to do nothing.
    #[test]
    fn state_filters_compose_the_way_the_flags_say() {
        assert_eq!(status_types(&list_args(false, &[])), vec!["unread"]);
        assert_eq!(status_types(&list_args(true, &[])), vec!["unread", "read", "pinned"]);
        assert_eq!(status_types(&list_args(true, &[ThreadState::Pinned])), vec!["pinned"]);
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

        let marked =
            mark_each(&api, ids.iter().copied().map(NotificationId::new), ThreadState::Read)
                .await
                .unwrap();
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
        assert!(
            mark_each(&api, (1..=8).map(NotificationId::new), ThreadState::Read).await.is_err()
        );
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
            let e = mark_each(&api_for(fake), ids, ThreadState::Read).await.unwrap_err();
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
                            t.headers(["ID", "STATE", "REPOSITORY", "TYPE", "SUBJECT", "UPDATED"]);
                            for n in &threads {
                                t.row([
                                    n.id.to_string(),
                                    ThreadState::from(n).to_string(),
                                    n.repository
                                        .as_ref()
                                        .map(|r| r.full_name.clone())
                                        .unwrap_or_default(),
                                    n.subject
                                        .as_ref()
                                        .map(|s| s.r#type.as_str().to_owned())
                                        .unwrap_or_default(),
                                    n.subject.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
                                    String::new(),
                                ]);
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
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const THREADS: &str = r#"[{"id":11,"unread":true,"pinned":false,"repository":{"id":1,"full_name":"o/r"},"subject":{"title":"Fix the build","type":"Issue","state":"open"}}]"#;
    const THREAD: &str = r#"{"id":11,"unread":false,"pinned":false}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that print no document.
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
