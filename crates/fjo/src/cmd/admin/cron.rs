//! `fjo admin cron` — the instance's scheduled maintenance tasks.
//!
//! Forgejo runs a set of internal cron jobs: garbage collection, mirror updates, expiring stale
//! sessions, checking repository health. `list` shows their schedules and when each last ran;
//! `run` triggers one **now**, which is the thing an operator wants when a mirror is stale or a
//! repository's statistics are wrong and they do not want to wait for the next tick.
//!
//! `run` answers `204` whether or not the task exists on the instance, so a typo in a task name
//! looks like success. `list`ing first and matching the name is therefore not a nicety — it is the
//! only way this command can tell the operator the truth, and one extra `GET` is a cheap price for
//! not lying about a maintenance job.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;
use futures::TryStreamExt;

use crate::args::YesArg;
use crate::cmd::support::{self, Emit, FieldTable};
use crate::global::GlobalOpts;

pub const OP_CRON: &str = "adminCronList";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show every scheduled task, its schedule, and when it last ran
    List,

    /// Run one scheduled task immediately
    ///
    /// The task runs in the background on the server; this command returns as soon as the
    /// instance has accepted it, not when it has finished.
    Run(RunArgs),
}

#[derive(Debug, ClapArgs)]
pub struct RunArgs {
    /// The task's name, exactly as `fjo admin cron list` prints it
    #[arg(value_name = "TASK")]
    pub task: String,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List => FieldTable::Op(OP_CRON),
        // Triggering a task answers 204.
        Cmd::Run(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Run(_))
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List => {
            let q = forgejo_client::query::AdminCronListQuery::default();
            let ops = api.admin();
            let tasks =
                support::fetch(globals, support::Window::new(globals), ops.cron_list(&q), |p| {
                    ops.cron_list_page(&q, p)
                })
                .await?;
            let shown = tasks.counted("scheduled tasks");
            let tasks = tasks.items;
            emit.list(&tasks, shown, |table| {
                table.headers(["TASK", "SCHEDULE", "RUNS", "LAST", "NEXT"]);
                for c in &tasks {
                    table.row([
                        c.name.clone(),
                        c.schedule.clone(),
                        c.exec_times.to_string(),
                        support::render::rfc3339(c.prev.as_ref()),
                        support::render::rfc3339(c.next.as_ref()),
                    ]);
                }
            })
        }

        Cmd::Run(a) => {
            let known = task_names(api).await?;
            if !known.iter().any(|n| n == &a.task) {
                return Err(support::usage(format!(
                    "this instance has no scheduled task called {:?}.\nit knows: {}",
                    a.task,
                    known.join(", ")
                )));
            }
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "run the scheduled task {} on this instance now",
                    a.task
                )),
            )?;
            api.admin().cron_run(&a.task).await?;
            emit.done(&format!("queued {}. Check the server log for the result.", a.task));
            Ok(())
        }
    }
}

/// Every task name the instance admits to, walked to the end.
///
/// Walked rather than one page: the check would otherwise reject a real task that happened to sit
/// on page two, which is a worse failure than not checking at all.
async fn task_names(api: &Api) -> Result<Vec<String>> {
    let q = forgejo_client::query::AdminCronListQuery::default();
    api.admin().cron_list(&q).map_ok(|task| task.name).try_collect().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    const TASKS: &str = r#"[
        {"name":"update_mirrors","schedule":"@every 10m","exec_times":12,
         "prev":"2024-05-01T10:00:00Z","next":"2024-05-01T10:10:00Z"},
        {"name":"git_gc_repos","schedule":"@every 72h","exec_times":1,
         "prev":"2024-04-30T02:00:00Z","next":"2024-05-03T02:00:00Z"}]"#;

    /// A fake that answers page 1 with the two tasks and every later page with `[]`.
    ///
    /// `on_fn`, not `on`: a canned reply ignores the query, so it re-serves a full page for
    /// ever. With no `Link` header, no `x-total-count`, no empty page and no short page, not one
    /// of the paginator's termination rules can fire, and `task_names` walks until `MAX_PAGES`
    /// and errors — which is exactly what a `?page`-ignoring instance would do to a user.
    ///
    /// Answering off the **query** rather than off a call counter is the point. `on_sequence`
    /// would hand out `[]` to the second request whatever it asked for, so a client that forgot
    /// to increment `page` — the bug that hangs against a real server — would still pass here.
    /// A real server decides from the request it was given, and so does this one.
    fn instance() -> Arc<FakeTransport> {
        let fake = testing::on_fn(FakeTransport::new(), "GET", "/api/v1/admin/cron", |call| {
            let page: usize = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            Canned::json(200, if page == 1 { TASKS } else { "[]" })
        });
        let fake = testing::on(fake, "POST", "/api/v1/admin/cron/update_mirrors", testing::empty());
        Arc::new(fake)
    }

    #[tokio::test]
    async fn list_shows_the_schedule_and_the_last_run() {
        let api = testing::api(instance());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::tty(100),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List).await.unwrap();
        }
        insta::assert_snapshot!(buf.text());
    }

    /// The bug this exists to prevent: `POST /admin/cron/nosuchtask` answers `204`, so a mistyped
    /// task name reports success and nothing runs. An operator waiting for stale mirrors to
    /// refresh would have no way to know.
    #[tokio::test]
    async fn an_unknown_task_name_is_refused_and_the_real_ones_are_listed() {
        let fake = instance();
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        let cmd = Cmd::Run(RunArgs { task: "update_mirror".into(), yes: YesArg { yes: true } });
        let e = run(&api, &globals, &mut emit, &cmd).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("update_mirrors"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method == "GET"),
            "nothing may be triggered: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn a_known_task_is_triggered() {
        let fake = instance();
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        let cmd = Cmd::Run(RunArgs { task: "update_mirrors".into(), yes: YesArg { yes: true } });
        run(&api, &globals, &mut emit, &cmd).await.unwrap();
        assert!(
            fake.calls()
                .iter()
                .any(|c| c.method == "POST" && c.path == "/api/v1/admin/cron/update_mirrors"),
            "{:?}",
            fake.calls()
        );
    }
}
