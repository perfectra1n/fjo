//! `fjo admin runner` — Actions runners registered anywhere on the instance.
//!
//! `GET /admin/actions/runners` is the only view that sees *all* of them at once: a runner can be
//! scoped to the instance, to an organization, to a user, or to a single repository, and the
//! per-scope endpoints each show one slice. When a job is stuck in `waiting`, "which runners exist
//! and are any of them online" is the first question, and this is the command that answers it.
//!
//! `ownership` in the human view is derived, not a field: the API reports `owner_id` and `repo_id`
//! with `0` meaning "not this kind", so an operator would otherwise have to know that
//! `owner_id: 0, repo_id: 4` means "repository-scoped".

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::forgejo_model::{ActionRunner, ActionRunnerStatus};
use forgejo_core::error::Result;
use futures::TryStreamExt;

use crate::args::{YesArg, open_enum};
use crate::cmd::support::{self, Emit, FieldTable};
use crate::global::GlobalOpts;

pub const OP_RUNNER: &str = "getAdminRunners";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List every runner on this instance, whatever it is scoped to
    List(ListArgs),

    /// Remove a runner's registration, so it can no longer pick up jobs
    ///
    /// This does not stop the runner process; it revokes its registration. A running job is not
    /// interrupted, but nothing new is handed to it.
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only runners owned directly by the instance, not those scoped to an org, user or repository
    #[arg(long)]
    pub instance_only: bool,

    /// Only runners whose status matches: offline, idle or active
    #[arg(long, value_name = "STATUS", value_parser = open_enum::<ActionRunnerStatus>(), hide_possible_values = true)]
    pub status: Option<ActionRunnerStatus>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The runner's numeric id, as shown by `fjo admin runner list`
    #[arg(value_name = "RUNNER-ID")]
    pub id: String,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op(OP_RUNNER),
        Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Delete(_))
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List(a) => {
            // `visible=false` is the API's way of saying "only what the instance owns directly",
            // which reads backwards on the wire and is why the flag is spelled the other way here.
            let q = forgejo_client::query::GetAdminRunnersQuery::default()
                .with_visible(!a.instance_only);
            let window = support::Window::new(globals);
            let ops = api.admin();
            let stream = ops.get_admin_runners(&q);
            let runners = match &a.status {
                // Filtered before the window, which counts the runners shown. How many there are
                // with that status is known only when the walk reached the end.
                Some(want) => {
                    let wanted = stream.try_filter(|r| {
                        std::future::ready(r.status.as_str().eq_ignore_ascii_case(want.as_str()))
                    });
                    support::Fetched { items: window.drain(wanted).await?, total: None, window }
                }
                None => {
                    let probe = |p| ops.get_admin_runners_page(&q, p);
                    support::fetch(globals, window, stream, probe).await?
                }
            };
            let shown = runners.counted("runners");
            let runners = runners.items;
            emit.list(&runners, shown, |table| {
                table.headers(["ID", "NAME", "STATUS", "OWNERSHIP", "LABELS", "VERSION"]);
                for r in &runners {
                    table.row([
                        r.id.to_string(),
                        r.name.clone(),
                        r.status.to_string(),
                        ownership(r),
                        r.labels.join(","),
                        r.version.clone(),
                    ]);
                }
            })
        }

        Cmd::Delete(a) => {
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "unregister runner {} from this instance",
                    a.id
                )),
            )?;
            api.admin().delete_admin_runner(&a.id).await?;
            emit.done(&format!(
                "unregistered runner {}; the runner process is still running but will get no new \
                 jobs",
                a.id
            ));
            Ok(())
        }
    }
}

/// What a runner is scoped to, from the two ids the API reports.
///
/// The encoding is `0` for "not this kind", which is exactly the sort of thing a human should not
/// have to decode from a table.
fn ownership(r: &ActionRunner) -> String {
    match (r.owner_id, r.repo_id) {
        (0, 0) => "instance".to_owned(),
        (0, repo) => format!("repository {repo}"),
        (owner, 0) => format!("user or org {owner}"),
        (owner, repo) => format!("user or org {owner}, repository {repo}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    const RUNNERS: &str = r#"[
        {"id":1,"name":"builder","status":"online","labels":["docker","ubuntu-latest"],
         "version":"6.0.1"},
        {"id":2,"name":"repo-local","status":"offline","repo_id":9,"labels":["self-hosted"]},
        {"id":3,"name":"org-wide","status":"online","owner_id":4,"labels":["arm64"]}]"#;

    /// Bug this prevents: an operator reading `owner_id: 0, repo_id: 9` and concluding the runner
    /// is unowned, when it is scoped to one repository and will never pick up their job.
    #[test]
    fn ownership_is_spelled_out_rather_than_left_as_two_zeroes() {
        let runners: Vec<ActionRunner> = serde_json::from_str(RUNNERS).unwrap();
        assert_eq!(ownership(&runners[0]), "instance");
        assert_eq!(ownership(&runners[1]), "repository 9");
        assert_eq!(ownership(&runners[2]), "user or org 4");
    }

    #[tokio::test]
    async fn list_shows_every_scope_by_default() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            testing::one_page(RUNNERS),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = ListArgs { instance_only: false, status: None };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::tty(100),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        assert_eq!(
            testing::calls(&fake, "GET", "/api/v1/admin/actions/runners")[0].query_param("visible"),
            Some("true")
        );
        insta::assert_snapshot!(buf.text());
    }

    /// Bug this prevents: `--instance-only` sending `visible=true`. The parameter reads backwards
    /// on the wire, so it is exactly the kind of flag that ends up inverted.
    #[tokio::test]
    async fn instance_only_sends_visible_false() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, "[]"),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = ListArgs { instance_only: true, status: None };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        assert_eq!(
            testing::calls(&fake, "GET", "/api/v1/admin/actions/runners")[0].query_param("visible"),
            Some("false")
        );
    }

    /// Bug this prevents: one request, cut to `-L` and only then filtered by `--status`, so
    /// `--paginate` showed Forgejo's first page alone and `--status online -L 2` could show no
    /// runner at all when the first two were offline.
    #[tokio::test]
    async fn the_list_walks_every_page_and_filters_before_the_limit() {
        let fake = Arc::new(testing::on_fn(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            |call| {
                let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let runners = match page {
                    1 => {
                        r#"{"id":1,"name":"a","status":"offline"},{"id":2,"name":"b","status":"offline"}"#
                    }
                    2 => {
                        r#"{"id":3,"name":"c","status":"online"},{"id":4,"name":"d","status":"online"}"#
                    }
                    _ => "",
                };
                Canned::json(200, format!("[{runners}]"))
            },
        ));
        let api = testing::api(fake.clone());
        async fn listed(api: &Api, globals: GlobalOpts, status: Option<&str>) -> Vec<String> {
            let args = ListArgs { instance_only: false, status: status.map(Into::into) };
            let buf = crate::output::capture::Buffer::default();
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            run(api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
            buf.text().lines().filter_map(|l| l.split('\t').nth(1).map(str::to_owned)).collect()
        }

        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!(listed(&api, all, None).await, ["a", "b", "c", "d"]);
        let two = GlobalOpts { limit: Some(2), ..GlobalOpts::default() };
        assert_eq!(listed(&api, two, Some("online")).await, ["c", "d"]);
    }

    #[tokio::test]
    async fn status_filtering_happens_here_because_the_endpoint_has_no_such_parameter() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            testing::one_page(RUNNERS),
        ));
        let api = testing::api(fake);
        let globals = GlobalOpts::default();
        let args = ListArgs { instance_only: false, status: Some("OFFLINE".into()) };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        let out = buf.text();
        assert!(out.contains("repo-local"), "{out}");
        assert!(!out.contains("builder"), "{out}");
    }
}
