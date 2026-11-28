//! `fjo admin runner` — Actions runners registered anywhere on the instance.
//!
//! `GET /admin/actions/runners` is the only view that sees *all* of them at once: a runner can be
//! scoped to the instance, to an organization, to a user, or to a single repository, and the
//! per-scope endpoints each show one slice. When a job is stuck waiting, "which runners exist
//! and are any of them online" is the first question, and this is the command that answers it.
//!
//! The two forges answer that route differently, so the listing is written once per forge:
//!
//! * **Forgejo** returns a plain, paged array whose items carry `owner_id` and `repo_id`, with
//!   `0` meaning "not this kind". `ownership` in the human view is derived from those, so an
//!   operator does not have to know that `owner_id: 0, repo_id: 4` means "repository-scoped".
//! * **Gitea** returns a `{total_count, runners}` envelope, and does not say which scope a runner
//!   belongs to — its runner object carries no owner or repository — so that view cannot either.
//!   `run runners --org`/`--user` and the per-repository listing answer "whose is it" one scope at
//!   a time.

use clap::{Args as ClapArgs, Subcommand};
use forge_client::Api;
use forge_client::forge_model::ActionRunner;
use forge_core::error::Result;
#[cfg(feature = "forgejo")]
use forge_core::http::Paging;

use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;

#[cfg(feature = "forgejo")]
pub const OP_RUNNER: &str = "getAdminRunners";

/// The item, not `getAdminRunners`'s `{total_count, runners}` envelope: the items are what print.
#[cfg(feature = "gitea")]
pub const OP_RUNNER: &str = "getAdminRunner";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List every runner on this instance, whatever it is scoped to
    List(List),

    /// Remove a runner's registration, so it can no longer pick up jobs
    ///
    /// This does not stop the runner process; it revokes its registration. A running job is not
    /// interrupted, but nothing new is handed to it.
    Delete(Delete),
}

#[derive(Debug, ClapArgs)]
pub struct List {
    /// Only runners owned directly by the instance, not those scoped to an org, user or repository
    #[cfg(feature = "forgejo")]
    #[arg(long)]
    pub instance_only: bool,

    /// Only runners an administrator has disabled
    #[cfg(feature = "gitea")]
    #[arg(long)]
    pub disabled: bool,

    #[cfg_attr(
        feature = "forgejo",
        arg(help = "Only runners whose status matches, e.g. online, offline, idle, active")
    )]
    #[cfg_attr(
        feature = "gitea",
        arg(help = "Only runners whose status matches: online or offline")
    )]
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct Delete {
    #[arg(
        value_name = "RUNNER-ID",
        help = concat!("The runner's numeric id, as shown by `", forge_core::tool!(), " admin runner list`")
    )]
    pub id: String,

    /// Skip the confirmation
    #[arg(long)]
    pub yes: bool,
}

pub fn op(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::List(_) => OP_RUNNER,
        Cmd::Delete(_) => "",
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Delete(_))
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit<'_>, cmd: &Cmd) -> Result<()> {
    match cmd {
        Cmd::List(a) => list(api, globals, emit, a).await,

        Cmd::Delete(a) => {
            support::confirm_term(
                emit.term(),
                a.yes,
                &format!("unregister runner {} from this instance", a.id),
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

#[cfg(feature = "forgejo")]
async fn list(api: &Api, globals: &GlobalOpts, emit: &mut Emit<'_>, a: &List) -> Result<()> {
    // `visible=false` is the API's way of saying "only what the instance owns directly",
    // which reads backwards on the wire and is why the flag is spelled the other way here.
    let q = forge_client::query::GetAdminRunnersQuery::default().with_visible(!a.instance_only);
    let cap = support::item_cap(globals);
    let (runners, total) = if globals.paginate {
        let runners = support::drain(api.admin().get_admin_runners(&q), cap).await?;
        let n = runners.len() as u64;
        (runners, Some(n))
    } else {
        let (runners, info) =
            api.admin().get_admin_runners_page(&q, Paging { limit: cap, per_page: None }).await?;
        (runners, info.total_count)
    };
    // Filtered here because the endpoint has no status parameter.
    let runners: Vec<ActionRunner> = match &a.status {
        Some(want) => {
            runners.into_iter().filter(|r| r.status.as_str().eq_ignore_ascii_case(want)).collect()
        }
        None => runners,
    };
    emit.many(&runners, total, "runners", |table, runners| {
        table.headers(["ID", "NAME", "STATUS", "OWNERSHIP", "LABELS", "VERSION"]);
        for r in runners {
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

#[cfg(feature = "gitea")]
async fn list(api: &Api, globals: &GlobalOpts, emit: &mut Emit<'_>, a: &List) -> Result<()> {
    let mut q = forge_client::query::GetAdminRunnersQuery::default();
    if a.disabled {
        q = q.with_disabled(true);
    }
    let response = api.admin().get_admin_runners(&q).await?;
    let total = u64::try_from(response.total_count).ok();
    let mut runners = response.runners;
    if let Some(cap) = support::item_cap(globals) {
        runners.truncate(cap);
    }
    // Filtered here because the endpoint has no status parameter.
    let runners: Vec<ActionRunner> = match &a.status {
        Some(want) => runners.into_iter().filter(|r| r.status.eq_ignore_ascii_case(want)).collect(),
        None => runners,
    };
    let total = if a.status.is_some() { None } else { total };
    emit.many(&runners, total, "runners", |table, runners| {
        table.headers(["ID", "NAME", "STATUS", "BUSY", "DISABLED", "LABELS"]);
        for r in runners {
            table.row([
                r.id.to_string(),
                r.name.clone(),
                r.status.clone(),
                yes(r.busy),
                yes(r.disabled),
                r.labels.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(","),
            ]);
        }
    })
}

/// What a runner is scoped to, from the two ids the API reports.
///
/// The encoding is `0` for "not this kind", which is exactly the sort of thing a human should not
/// have to decode from a table.
#[cfg(feature = "forgejo")]
fn ownership(r: &ActionRunner) -> String {
    match (r.owner_id, r.repo_id) {
        (0, 0) => "instance".to_owned(),
        (0, repo) => format!("repository {repo}"),
        (owner, 0) => format!("user or org {owner}"),
        (owner, repo) => format!("user or org {owner}, repository {repo}"),
    }
}

#[cfg(feature = "gitea")]
fn yes(b: bool) -> String {
    if b { "yes".to_owned() } else { String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forge_core::http::FakeTransport;
    use forge_core::http::transport::Canned;
    use std::sync::Arc;

    #[cfg(feature = "forgejo")]
    const RUNNERS: &str = r#"[
        {"id":1,"name":"builder","status":"online","labels":["docker","ubuntu-latest"],
         "version":"6.0.1"},
        {"id":2,"name":"repo-local","status":"offline","repo_id":9,"labels":["self-hosted"]},
        {"id":3,"name":"org-wide","status":"online","owner_id":4,"labels":["arm64"]}]"#;

    #[cfg(feature = "gitea")]
    const RUNNERS: &str = r#"{"total_count":3,"runners":[
        {"id":1,"name":"builder","status":"online","busy":true,
         "labels":[{"id":0,"name":"docker","type":"custom"},{"id":1,"name":"ubuntu-latest","type":"custom"}]},
        {"id":2,"name":"repo-local","status":"offline","labels":[{"name":"self-hosted"}]},
        {"id":3,"name":"org-wide","status":"online","disabled":true,"labels":[{"name":"arm64"}]}]}"#;

    /// A `List` with no scope or state filter, and the given `--status`.
    fn unfiltered(status: Option<&str>) -> List {
        List {
            #[cfg(feature = "forgejo")]
            instance_only: false,
            #[cfg(feature = "gitea")]
            disabled: false,
            status: status.map(str::to_owned),
        }
    }

    /// Bug this prevents: an operator reading `owner_id: 0, repo_id: 9` and concluding the runner
    /// is unowned, when it is scoped to one repository and will never pick up their job.
    #[cfg(feature = "forgejo")]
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
            Canned::json(200, RUNNERS),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = unfiltered(None);
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut emit =
                Emit::new(&globals, None, &crate::output::Term::tty(100), &mut buf).unwrap();
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        #[cfg(feature = "forgejo")]
        assert_eq!(fake.calls()[0].query_param("visible"), Some("true"));
        // No filter unless one was asked for.
        #[cfg(feature = "gitea")]
        assert_eq!(fake.calls()[0].query_param("disabled"), None);
        insta::assert_snapshot!(String::from_utf8(buf).unwrap());
    }

    /// Bug this prevents: `--instance-only` sending `visible=true`. The parameter reads backwards
    /// on the wire, so it is exactly the kind of flag that ends up inverted.
    #[cfg(feature = "forgejo")]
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
        let args = List { instance_only: true, status: None };
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut emit =
                Emit::new(&globals, None, &crate::output::Term::piped(), &mut buf).unwrap();
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        assert_eq!(fake.calls()[0].query_param("visible"), Some("false"));
    }

    /// Bug this prevents: `--disabled` parsing and then never reaching the wire, so the operator
    /// reads every runner believing they are the disabled ones.
    #[cfg(feature = "gitea")]
    #[tokio::test]
    async fn disabled_is_sent_as_the_servers_own_filter() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, r#"{"total_count":0,"runners":[]}"#),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = List { disabled: true, status: None };
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut emit =
                Emit::new(&globals, None, &crate::output::Term::piped(), &mut buf).unwrap();
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        assert_eq!(fake.calls()[0].query_param("disabled"), Some("true"));
    }

    #[tokio::test]
    async fn status_filtering_happens_here_because_the_endpoint_has_no_such_parameter() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, RUNNERS),
        ));
        let api = testing::api(fake);
        let globals = GlobalOpts::default();
        let args = unfiltered(Some("OFFLINE"));
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut emit =
                Emit::new(&globals, None, &crate::output::Term::piped(), &mut buf).unwrap();
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("repo-local"), "{out}");
        assert!(!out.contains("builder"), "{out}");
    }
}
