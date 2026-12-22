//! `fjo notification list`.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_core::types::ids::NotificationId;
use forgejo_model::NotificationThread;

use super::{Filters, Mark, mark_each};
use crate::args::ThreadState;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{Emit, Reach, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub filters: Filters,
    /// Mark the unread threads that were listed as read, once printed; pinned ones stay pinned
    #[arg(long = "mark-read")]
    pub mark_read: bool,
}

/// The columns of a thread, shared by `list` and `watch`.
pub(super) const HEADERS: [&str; 6] = ["ID", "STATE", "REPOSITORY", "TYPE", "SUBJECT", "UPDATED"];

/// One thread as [`HEADERS`] lays it out.
pub(super) fn row(n: &NotificationThread) -> [String; 6] {
    [
        n.id.to_string(),
        ThreadState::from(n).to_string(),
        n.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
        n.subject.as_ref().map(|s| s.r#type.as_str().to_owned()).unwrap_or_default(),
        n.subject.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
        support::render::ago(n.updated_at.as_ref(), Blank::Empty),
    ]
}

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    let threads: Vec<NotificationThread> =
        window.drain(args.filters.threads(api, globals, None)).await?;

    emit.list_value(
        support::to_value(&threads)?,
        threads.len(),
        Shown::truncated("notifications").window(window),
        |t| {
            t.headers(HEADERS);
            for n in &threads {
                t.row(row(n));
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
        //
        // Unread ones only: `to-status=read` replaces a pinned status, so marking every listed
        // thread (under `-a` or `-s pinned`) would unpin the threads the user kept, which
        // `view --mark-read` never does either.
        let unread: Vec<NotificationId> = threads
            .iter()
            .filter(|n| ThreadState::from(*n) == ThreadState::Unread)
            .map(|n| NotificationId::new(n.id))
            .collect();
        mark_each(api, &Reach::of(globals), unread.iter().copied(), Mark::Read).await.1?;
        let kept = threads.len() - unread.len();
        let note = match (unread.len(), kept) {
            (_, 0) => format!("marked {} read", super::count(unread.len())),
            (0, _) => {
                "nothing unread to mark; read and pinned threads are left as they are".to_owned()
            }
            (marked, kept) => format!(
                "marked {} read; {kept} already read or pinned left as they are",
                super::count(marked)
            ),
        };
        support::note(rt.term(), &note);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const THREADS: &str =
        r#"[{"id":1,"unread":true},{"id":2,"unread":true},{"id":3,"unread":true}]"#;

    fn server() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/notifications", |c| t::paged(c, THREADS));
        Arc::new(t::on_fn(fake, "GET", "/api/v1/repos/o/r/notifications", |c| t::paged(c, THREADS)))
    }

    fn first_query(fake: &FakeTransport, path: &str) -> String {
        let calls = t::calls(fake, "GET", path);
        calls.first().unwrap_or_else(|| panic!("no request to {path}")).query.replace("%3A", ":")
    }

    const FILTERS: [&str; 7] = [
        "--type",
        "pull",
        "--type",
        "issue",
        "--since",
        "2026-01-01T00:00:00Z",
        "--until=2026-02-01T00:00:00Z",
    ];

    #[test]
    fn type_and_time_filters_reach_the_query() {
        let fake = server();
        let mut argv = vec!["notification", "list"];
        argv.extend(FILTERS);
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        for want in [
            "subject-type=pull",
            "subject-type=issue",
            "since=2026-01-01T00:00:00Z",
            "before=2026-02-01T00:00:00Z",
            "status-types=unread",
        ] {
            assert!(q.contains(want), "{want} missing from {q}");
        }
    }

    /// `all=true` makes Forgejo ignore `status-types`, so a state is never sent with it.
    #[test]
    fn a_state_is_never_sent_with_all() {
        let fake = server();
        t::run_captured(
            &["notification", "list", "-a", "-s", "pinned"],
            Arc::clone(&fake),
            t::checkout,
        )
        .0
        .unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        assert!(q.contains("status-types=pinned") && !q.contains("all="), "{q}");
        let fake = server();
        t::run_captured(&["notification", "list", "-a"], Arc::clone(&fake), t::checkout).0.unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        assert!(q.contains("all=true") && !q.contains("status-types"), "{q}");
    }

    /// Bug this prevents: `-a --mark-read` sending `to-status=read` for a pinned thread, which
    /// unpins it, and for one already read.
    #[test]
    fn mark_read_marks_only_the_unread_threads_listed() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/notifications", |c| {
            t::paged(
                c,
                r#"[{"id":1,"unread":true},{"id":2,"unread":false,"pinned":true},
                    {"id":3,"unread":false}]"#,
            )
        });
        let fake = Arc::new(t::on_fn(fake, "PATCH", "/api/v1/notifications/threads/1", |_| {
            Canned::json(205, r#"{"id":1}"#)
        }));
        t::run_captured(
            &["notification", "list", "-a", "--mark-read"],
            Arc::clone(&fake),
            t::checkout,
        )
        .0
        .unwrap();
        let patched: Vec<String> =
            fake.calls().iter().filter(|c| c.method == "PATCH").map(|c| c.path.clone()).collect();
        assert_eq!(patched, ["/api/v1/notifications/threads/1"]);
    }

    /// Bug this prevents: `--mark-read` calling `PUT /notifications`, which also marks threads
    /// that arrived between the listing and the request — silently losing a notification the user
    /// never saw. Here the third is one that `--limit` left out.
    #[test]
    fn mark_read_only_marks_the_threads_that_were_listed() {
        let settings = Canned::json(200, r#"{"max_response_items":50}"#);
        let mut fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
        fake = t::on_fn(fake, "GET", "/api/v1/notifications", |c| t::paged(c, THREADS));
        for id in 1..=3 {
            let path = format!("/api/v1/notifications/threads/{id}");
            fake = t::on(fake, "PATCH", &path, Canned::json(205, format!(r#"{{"id":{id}}}"#)));
        }
        let fake = Arc::new(fake);
        let argv = ["notification", "list", "-L", "2", "--mark-read"];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        result.unwrap();
        assert_eq!(out.lines().count(), 2, "{out}");
        let mut wrote = t::requests(&fake);
        wrote.retain(|r| !r.starts_with("GET "));
        wrote.sort_unstable();
        let thread = |id| format!("PATCH /api/v1/notifications/threads/{id}");
        assert_eq!(wrote, [thread(1), thread(2)]);
    }

    /// What was marked is said, and so is what was not and why.
    #[test]
    fn mark_read_says_what_it_marked_and_what_it_left() {
        let unread = r#"{"id":1,"unread":true}"#;
        let kept = r#"{"id":2,"unread":false},{"id":3,"unread":true,"pinned":true}"#;
        for (threads, note) in [
            (format!("[{unread}]"), "marked 1 thread read\n"),
            (
                format!("[{unread},{kept}]"),
                "marked 1 thread read; 2 already read or pinned left as they are\n",
            ),
            (
                format!("[{kept}]"),
                "nothing unread to mark; read and pinned threads are left as they are\n",
            ),
        ] {
            let settings = Canned::json(200, r#"{"max_response_items":50}"#);
            let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
            let fake = t::on(fake, "GET", "/api/v1/notifications", t::one_page(&threads));
            let marked = Canned::json(205, r#"{"id":1}"#);
            let fake = t::on(fake, "PATCH", "/api/v1/notifications/threads/1", marked);
            crate::runtime::testing::draw_for(crate::output::Term::tty(80));
            let argv = ["notification", "list", "-a", "--mark-read"];
            let (result, _, said) = t::run_heard(&argv, Arc::new(fake), t::checkout);
            result.unwrap();
            assert_eq!(said, note);
        }
    }

    #[test]
    fn a_backwards_window_is_refused_before_any_request() {
        let fake = server();
        let argv = ["notification", "list", "--since", "2026-02-01", "--until", "2026-01-01"];
        let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("swap them"), "{e}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn filters_reach_the_repository_route_with_a_typed_repo() {
        let fake = server();
        let mut argv = vec!["notification", "list", "-R", "o/r"];
        argv.extend(FILTERS);
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/notifications").is_empty());
        let q = first_query(&fake, "/api/v1/repos/o/r/notifications");
        for want in
            ["subject-type=pull", "since=2026-01-01T00:00:00Z", "before=2026-02-01T00:00:00Z"]
        {
            assert!(q.contains(want), "{want} missing from {q}");
        }
    }

    #[test]
    fn list_honours_local_limit_and_page() {
        let fake = server();
        let ids = |argv: &[&str]| {
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap();
            out
        };
        assert_eq!(ids(&["notification", "list", "-L", "2", "--jq", ".[].id"]), "1\n2\n");
        assert_eq!(
            ids(&["notification", "list", "-L", "2", "--page", "2", "--jq", ".[].id"]),
            "3\n"
        );
    }
}
