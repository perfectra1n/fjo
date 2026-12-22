//! `fjo milestone` — milestones.
//!
//! What this adds over `fjo raw issue edit-milestone`: **every subcommand takes a title, not an
//! id.** Forgejo's milestone routes are all `/milestones/{id}`, and nobody knows that a
//! milestone called `1.0` is id 7. `list --state all` is searched, so closing a milestone does
//! not make it unreachable, and an *ambiguous* title is refused rather than guessed —
//! Forgejo happily allows two milestones called `1.0`, which real testing turned up. See
//! `crate::cmd::support::resolve::milestone`.
//!
//! `issues` is the other reason this group exists: it is `issue list -m <title>` with the
//! milestone's own progress counters in the banner, which is the question people actually ask
//! ("what is left in 1.0?").

use clap::{Args as ClapArgs, Subcommand};
use forgejo_core::error::Result;
use forgejo_model::{Issue, Milestone};

use crate::args::{Deadline, OpenClosed, StateFilter, YesArg};
use crate::cmd::issue::shared::{self, Cx, MilestonePatch};
use crate::cmd::support;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::render::Blank;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage milestones and list their issues.

Select milestones by title, not ID. Both open and closed milestones are searched.

  fjo milestone list -s all
  fjo milestone create 1.0 -d 2026-12-31 --description 'first stable release'
  fjo milestone issues 1.0
  fjo milestone close 1.0";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List milestones
    List(ListArgs),
    /// Create a milestone
    Create(CreateArgs),
    /// Change a milestone's title, description or deadline
    Edit(EditArgs),
    /// Close a milestone
    Close(TitleArgs),
    /// Reopen a closed milestone
    Reopen(TitleArgs),
    /// Delete a milestone
    Delete(DeleteArgs),
    /// List the issues in a milestone
    Issues(IssuesArgs),
}

/// A milestone, by title.
#[derive(Debug, ClapArgs)]
pub struct TitleArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which milestones to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,

    /// Due date: YYYY-MM-DD, or a full RFC 3339 timestamp
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<Deadline>,

    /// What the milestone is for
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// New title
    #[arg(long = "title", value_name = "TITLE")]
    pub new_title: Option<String>,

    /// New due date: YYYY-MM-DD, or a full RFC 3339 timestamp
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<Deadline>,

    /// New description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Set the state directly, instead of using close/reopen
    #[arg(short = 's', long, value_enum)]
    pub state: Option<StateFilter>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct IssuesArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Which issues to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `issues` answers with issues; everything else with milestones. The table has to be right
    // before the first request, because bare `--json` is answered without one.
    let table = match &args.command {
        Cmd::Issues(_) => forgejo_client::fields::FIELDS_ISSUE,
        Cmd::List(_)
        | Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_) => forgejo_client::fields::FIELDS_MILESTONE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };

    support::with_runtime(globals, async |rt| {
        let cx = &mut Cx::in_repo(rt, globals, emit)?;
        match &args.command {
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::Create(a) => create(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Close(a) => set_state(cx, a, OpenClosed::Closed).await,
            Cmd::Reopen(a) => set_state(cx, a, OpenClosed::Open).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Issues(a) => issues(cx, globals, a).await,
        }
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    let query = forgejo_client::query::IssueGetMilestonesListQuery::default()
        .with_state(a.state.as_query());
    // Scoped so the borrow of `cx.api` ends before the table is written.
    let support::Fetched { items: milestones, total, window } = {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.issue();
        support::fetch(
            globals,
            support::Window::new(globals),
            ops.get_milestones_list(owner, name, &query),
            |p| ops.get_milestones_list_page(owner, name, &query, p),
        )
        .await?
    };

    if cx.emit.machine() {
        return cx.emit.json(&milestones);
    }
    let repo = cx.repo()?.clone();
    if milestones.is_empty() {
        let otherwise = format!("no {} milestones in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(milestones.len() as u64);
    let noun = format!("{} milestone{} in {repo}", a.state.as_query(), support::plural_s(n));
    cx.emit.one(&milestones, |table| {
        if milestones.is_empty() {
            return;
        }
        table.headers(["TITLE", "STATE", "OPEN", "CLOSED", "DUE", "UPDATED"]);
        for m in &milestones {
            table.row([
                m.title.clone(),
                m.state.to_string(),
                m.open_issues.to_string(),
                m.closed_issues.to_string(),
                support::render::date(m.due_on.as_ref(), Blank::EmDash),
                support::render::ago(m.updated_at.as_ref(), Blank::EmDash),
            ]);
        }
        table.banner(support::banner(milestones.len(), total, &noun));
    })
}

// -------------------------------------------------------------------------------- create

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    let mut body = forgejo_model::CreateMilestoneOption {
        title: Some(a.title.clone()),
        description: a.description.clone(),
        ..forgejo_model::CreateMilestoneOption::default()
    };
    if let Some(Deadline(due)) = a.deadline {
        body.due_on = Some(due);
    }
    let milestone = cx.api.issue().create_milestone(cx.owner()?, cx.name()?, &body).await?;
    emit(cx, &milestone, "Created")
}

// ---------------------------------------------------------------------- edit, close, reopen

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let state = a
        .state
        .map(OpenClosed::try_from)
        .transpose()
        .map_err(|_| support::usage("-s/--state on an edit takes open or closed, not all"))?;
    let mut patch = MilestonePatch {
        title: a.new_title.clone(),
        description: a.description.clone(),
        state,
        ..MilestonePatch::default()
    };
    if let Some(Deadline(due)) = a.deadline {
        patch.due_on = Some(due);
    }
    if patch.is_empty() {
        return Err(support::usage(
            "nothing to change; pass --title, -d/--deadline, --description or -s/--state",
        ));
    }

    let existing = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;
    let milestone = shared::patch_milestone(cx, existing.id, &patch).await?;
    emit(cx, &milestone, "Updated")
}

async fn set_state(cx: &mut Cx, a: &TitleArgs, state: OpenClosed) -> Result<()> {
    let plan = titled(cx, &a.title).await?;
    // A sparse patch: `EditMilestoneOption` would also send `description:""`, erasing it, and
    // `title:""`, which Forgejo rejects outright.
    let patch = MilestonePatch { state: Some(state), ..MilestonePatch::default() };
    let verb = match state {
        OpenClosed::Closed => "Closed",
        OpenClosed::Open => "Reopened",
    };
    plan.run(async |existing| {
        let milestone = shared::patch_milestone(cx, existing.id, &patch).await?;
        emit(cx, &milestone, verb)
    })
    .await
}

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = titled(cx, &a.target.title).await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |existing| {
        format!(
            "Delete milestone {:?} from {repo} ({} open, {} closed issue(s) lose it)",
            existing.title, existing.open_issues, existing.closed_issues
        )
    })?;
    plan.run(async |existing| {
        cx.api.issue().delete_milestone(cx.owner()?, cx.name()?, existing.id.get()).await?;
        cx.emit.one_text(&existing, |_| format!("Deleted milestone {:?}\n", existing.title))
    })
    .await
}

/// Every milestone named, looked up by title before any is changed.
async fn titled(cx: &Cx, title: &str) -> Result<Plan<Milestone>> {
    Plan::resolve(
        &[title],
        async |title: &&str| support::resolve::milestone(&cx.api, cx.repo()?, title).await,
        |milestone| milestone.id,
    )
    .await
}

// -------------------------------------------------------------------------------- issues

async fn issues(cx: &mut Cx, globals: &GlobalOpts, a: &IssuesArgs) -> Result<()> {
    // Resolved first, so a mistyped title is "no milestone titled …, it has: …" rather than an
    // empty list that looks like a finished milestone.
    let milestone = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;

    // `type=issues` for the same reason as `fjo issue list`: this endpoint answers with pull
    // requests too. `milestones` takes the title; the id would also work, but the title is what
    // the `Link` header then echoes, which keeps `--paginate` legible in `--debug`.
    let query = forgejo_client::query::IssueListIssuesQuery::default()
        .with_state(a.state.as_query())
        .with_type("issues")
        .with_milestones(&milestone.title);
    let window = support::Window::new(globals);
    let found: Vec<Issue> =
        window.drain(cx.api.issue().list_issues(cx.owner()?, cx.name()?, &query)).await?;

    if found.is_empty() && !cx.emit.machine() {
        let otherwise =
            format!("no {} issues in milestone {:?}", a.state.as_query(), milestone.title);
        support::note(&cx.term, &window.empty_note(None, otherwise));
    }
    let term = *cx.emit.term();
    cx.emit.one(&found, |table| {
        if found.is_empty() {
            return;
        }
        table.headers(["NUMBER", "STATE", "TITLE", "LABELS", "UPDATED"]);
        for issue in &found {
            table.row([
                format!("#{}", issue.number),
                issue.state.to_string(),
                issue.title.clone(),
                issue
                    .labels
                    .iter()
                    .map(|l| support::render::label_chip(&term, l))
                    .collect::<Vec<_>>()
                    .join(", "),
                support::render::ago(issue.updated_at.as_ref(), Blank::EmDash),
            ]);
        }
        // The milestone's own counters, which is the number people are after: "2 of 5 done".
        table.banner(format!(
            "Milestone {:?}: {} open, {} closed, due {}",
            milestone.title,
            milestone.open_issues,
            milestone.closed_issues,
            support::render::date(milestone.due_on.as_ref(), Blank::EmDash)
        ));
    })
}

// ------------------------------------------------------------------------------- helpers

fn emit(cx: &mut Cx, milestone: &Milestone, verb: &str) -> Result<()> {
    cx.emit.one_text(milestone, |_| {
        format!(
            "{verb} milestone {:?} ({}, due {})\n",
            milestone.title,
            milestone.state,
            support::render::date(milestone.due_on.as_ref(), Blank::EmDash)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::RepoSlug;
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn cx(
        fake: Arc<FakeTransport>,
        buf: &Buffer,
        globals: &GlobalOpts,
        term: Term,
        table: &'static [forgejo_client::meta_types::FieldSpec],
    ) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = forgejo_client::Api::new(client);
        Cx::for_test(api, Some(RepoSlug::new("perf3ct", "fjo")), term, globals, table, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;

    fn with_milestones() -> FakeTransport {
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_sequence(
                method!("GET"),
                "/api/v1/repos/perf3ct/fjo/milestones",
                Vec::from([Canned::json(200, MILESTONES), Canned::json(200, "[]")]),
            )
    }

    /// The whole reason this group exists: **a title on the command line becomes an id in the
    /// path.** Bug this prevents: sending the title as `{id}` (a 404, or worse a match against a
    /// numeric title), or requiring users to know that `1.0` is milestone 7.
    #[tokio::test]
    async fn a_title_is_resolved_to_the_id_the_route_wants() {
        let fake = Arc::new(with_milestones().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/fjo/milestones/7",
            Canned::json(200, r#"{"id":7,"title":"1.0","state":"closed"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap();

        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/fjo/milestones/7");
        assert_eq!(patch.len(), 1, "the id came from the lookup, not from the title");
        // Only the state: `EditMilestoneOption` would also send `description:""`, erasing it.
        assert_eq!(patch[0].body_str(), r#"{"state":"closed"}"#);
        // And the lookup asked for every state, so closing a closed milestone still finds it.
        let lookup = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/fjo/milestones")
            .expect("the lookup");
        assert!(lookup.query.contains("state=all"), "{}", lookup.query);
        assert_eq!(text(&buf), "Closed milestone \"1.0\" (closed, due —)\n");
    }

    /// Bug this prevents: resolving an ambiguous title to whichever milestone the server
    /// listed first. Forgejo does not enforce unique titles — creating `1.0` twice succeeds —
    /// so "pick the first" would close, edit or delete the wrong milestone and report success.
    #[tokio::test]
    async fn two_milestones_with_one_title_are_refused_rather_than_guessed() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/milestones",
                    Vec::from([
                        Canned::json(
                            200,
                            r#"[{"id":7,"title":"1.0","state":"open"},
                                {"id":8,"title":"1.0","state":"open"}]"#,
                        ),
                        Canned::json(200, "[]"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        let e = set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ids 7, 8"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PATCH"),
            "nothing is changed while the title is ambiguous"
        );
    }

    #[tokio::test]
    async fn an_unknown_title_lists_the_titles_that_exist() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), forgejo_client::fields::FIELDS_MILESTONE);
        let e = set_state(&mut cx, &TitleArgs { title: "3.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        // Exit 2: the argument was wrong, and nothing reached the server — so this must not
        // render as "the server rejected the values in this request".
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("1.0, 2.0"), "{e}");
    }

    #[tokio::test]
    async fn list_renders_progress_counters() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::tty(90), forgejo_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    #[tokio::test]
    async fn list_json_uses_the_api_field_names() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts {
            json: Some("title,open_issues,closed_issues".to_owned()),
            ..GlobalOpts::default()
        };
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), forgejo_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_json", text(&buf));
    }

    /// `issues` must send the milestone *and* `type=issues`; without the latter it lists pull
    /// requests attached to the milestone as well.
    #[tokio::test]
    async fn milestone_issues_filters_by_title_and_excludes_pull_requests() {
        let fake = Arc::new(with_milestones().on_sequence(
            method!("GET"),
            "/api/v1/repos/perf3ct/fjo/issues",
            Vec::from([
                Canned::json(
                    200,
                    r#"[{"id":1,"number":42,"title":"It broke","state":"open","milestone":{"id":7,"title":"1.0"}}]"#,
                ),
                Canned::json(200, "[]"),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::tty(90), forgejo_client::fields::FIELDS_ISSUE);
        let args =
            IssuesArgs { target: TitleArgs { title: "1.0".to_owned() }, state: StateFilter::Open };
        issues(&mut cx, &globals, &args).await.unwrap();

        let call = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/fjo/issues")
            .expect("the issue list request");
        assert!(call.query.contains("milestones=1.0"), "{}", call.query);
        assert!(call.query.contains("type=issues"), "{}", call.query);
        insta::assert_snapshot!("issues_human", text(&buf));
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(
            fake.clone(),
            &buf,
            &globals,
            Term::piped(),
            forgejo_client::fields::FIELDS_MILESTONE,
        );
        let args = EditArgs {
            target: TitleArgs { title: "1.0".to_owned() },
            new_title: None,
            deadline: None,
            description: None,
            state: None,
        };
        assert_eq!(edit(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;
    const ONE: &str = r#"{"id": 7, "title": "1.0", "state": "closed", "open_issues": 2,
        "closed_issues": 3, "due_on": "2026-12-31T00:00:00Z"}"#;
    const ISSUES: &str = r#"[{"id": 942, "number": 42, "title": "It broke", "state": "open",
        "labels": [{"id": 4, "name": "bug", "color": "e11d21"}]}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/milestones", t::one_page(MILESTONES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/milestones", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/milestones", Canned::json(201, ONE));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/milestones/7", Canned::json(200, ONE));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/milestones/7", t::empty());
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", |call| {
            match call.query_param("milestones") {
                Some("1.0") => t::one_page(ISSUES),
                _ => t::one_page("[]"),
            }
        });

        let runs: [&[&str]; 26] = [
            &["milestone", "list"],
            &["milestone", "list", "--json", "title,open_issues"],
            &["milestone", "list", "--jq", ".[].title"],
            &["milestone", "list", "--json"],
            &["milestone", "list", "-R", "o/empty"],
            &["milestone", "list", "-R", "o/empty", "--json", "title"],
            &["milestone", "create", "1.0"],
            &["milestone", "create", "1.0", "--json", "id,title"],
            &["milestone", "create", "1.0", "--jq", ".due_on"],
            &["milestone", "edit", "1.0", "--description", "x"],
            &["milestone", "edit", "1.0", "--description", "x", "--json", "state"],
            &["milestone", "close", "1.0"],
            &["milestone", "close", "1.0", "--json", "state"],
            &["milestone", "close", "1.0", "--jq", ".state"],
            &["milestone", "reopen", "1.0"],
            &["milestone", "reopen", "1.0", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes"],
            &["milestone", "delete", "1.0", "--yes", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes", "--jq", ".id"],
            &["milestone", "delete", "1.0", "--json"],
            &["milestone", "issues", "1.0"],
            &["milestone", "issues", "1.0", "--json", "number,title"],
            &["milestone", "issues", "1.0", "--jq", ".[].number"],
            &["milestone", "issues", "1.0", "--json"],
            &["milestone", "issues", "2.0"],
            &["milestone", "issues", "2.0", "--json", "number"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
