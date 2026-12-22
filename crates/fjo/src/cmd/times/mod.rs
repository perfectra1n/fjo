//! `fjo times` — tracked time.
//!
//! # The distinction that trips everyone up
//!
//! Forgejo has **two** time features and they are not the same thing:
//!
//! * **Tracked time** (this group) is a list of recorded durations attached to an issue. Each
//!   entry has an id, a user, and a length. Nothing is running.
//! * **A stopwatch** ([`crate::cmd::stopwatch`]) is a live timer. At most one runs per user at
//!   a time, and stopping it *creates* a tracked-time entry.
//!
//! So `fjo times add 42 1h25m` records an hour and twenty-five minutes you already spent, and
//! `fjo stopwatch start 42` begins measuring time you are about to spend. Neither can see the
//! other's state: a running stopwatch contributes nothing to a total until it is stopped.
//!
//! # What earns this a porcelain command over `fjo raw`
//!
//! * **Durations.** The API takes an integer number of seconds. Nobody types 5100. See
//!   [`crate::args::duration`], which is also the only place in the tool that knows Go's syntax.
//! * **Three endpoints, one verb.** `times list` reads
//!   `/repos/{o}/{r}/issues/{n}/times`, `/repos/{o}/{r}/times`, or `/user/times` depending on
//!   how much you named — and the last of those works outside a checkout.
//! * **Totals.** A timesheet's question is "how long did this take", which is a sum the API
//!   never returns.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::Timestamp;
use forgejo_core::types::ids::{IssueIndex, TrackedTimeId};
use forgejo_model::TrackedTime;
use serde_json::{Value, json};

use crate::args::duration::{self, WorkDuration};
use crate::args::{EndBound, TimeBound, UserArg, YesArg};
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown, Window};
use crate::global::GlobalOpts;
use crate::output::{FieldKind, FieldSpec, Table};
use crate::runtime::Runtime;

const LONG_ABOUT: &str = "\
Manage time recorded on issues.

Use `fjo stopwatch` for a running timer. Time is added to these totals only when
the timer stops. Durations require units: 1h25m, 90m, 2h, 45s, 1.5h, or 3d.

  fjo times add 42 1h25m              # record on issue #42 of this repository
  fjo times list 42                   # what has been recorded on #42
  fjo times list --total              # this repository's total, all issues, all users
  fjo times list --all --mine --total everything you have recorded, in every repository
  fjo times list --from 7d --user bob what bob logged here in the last week";

/// Fields of the document `--total` produces.
///
/// Invented names, which `docs/porcelain-conventions.md` otherwise forbids — permissible only
/// because this document is `fjo`'s own sum rather than anything the API returns, so there are
/// no API names to be faithful to.
static TOTAL_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "duration", kind: FieldKind::Str, doc: "The total, Go-style: 1h25m" },
    FieldSpec {
        name: "entries",
        kind: FieldKind::Int,
        doc: "How many tracked-time entries were summed",
    },
    FieldSpec {
        name: "seconds",
        kind: FieldKind::Int,
        doc: "The total, in seconds — the API's own unit",
    },
];

/// The fields of one tracked-time entry.
const TRACKED: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_TRACKED_TIME);

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Record time already spent on an issue
    Add(AddArgs),
    /// List recorded time, for an issue, a repository, or every repository
    List(ListArgs),
    /// Delete one recorded entry
    Delete(DeleteArgs),
    /// Delete every entry on an issue
    Reset(ResetArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Record time spent on an issue.

Include a duration unit: 1h25m, 90m, 2h, 45s, 1.5h, or 3d.

  fjo times add 42 1h25m
  fjo times add '#42' 90m --user bob")]
pub struct AddArgs {
    /// Issue number, as you see it: 42 or #42
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,

    /// How long: 1h25m, 90m, 2h, 1.5h, 3d
    #[arg(value_name = "DURATION")]
    pub duration: WorkDuration,

    /// Record it for another user; needs issue-manager rights. `@me` is you
    #[arg(long, value_name = "USER")]
    pub user: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List recorded time.

Specify an issue number for one issue, omit it for this repository, or use --all
for all accessible repositories. --total shows a sum instead of entries; JSON
totals contain duration, entries, and seconds.

  fjo times list 42     # one issue
  fjo times list        # every issue in this repository
  fjo times list --all  # every repository you can see — works outside a checkout")]
pub struct ListArgs {
    /// Issue number; omit for the whole repository
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: Option<IssueIndex>,

    /// List time across all accessible repositories
    #[arg(long, conflicts_with = "issue")]
    pub all: bool,

    /// Only your own entries
    #[arg(long, conflicts_with = "user")]
    pub mine: bool,

    /// Only this user's entries; `@me` is you
    #[arg(long, value_name = "USER")]
    pub user: Option<UserArg>,

    /// Only entries recorded at or after this point: 2026-09-01, an RFC 3339 instant, or a
    /// duration meaning "ago" (7d)
    #[arg(long, value_name = "WHEN")]
    pub from: Option<TimeBound>,

    /// Only entries recorded up to this point, same formats as --from; a date includes that day
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,

    /// Print the sum instead of the entries
    #[arg(long)]
    pub total: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete a time entry.

Use the entry ID from `fjo times list`, not the issue number.")]
pub struct DeleteArgs {
    /// Issue the entry is on
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,

    /// Entry id, from `fjo times list`
    #[arg(value_parser = crate::args::refusing::<TrackedTimeId>, value_name = "ID")]
    pub id: TrackedTimeId,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete all time entries on an issue, for every user. This cannot be undone.")]
pub struct ResetArgs {
    /// Issue to clear
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Cmd {
    /// Which field table `--json` validates against, before any request is made.
    fn fields(&self) -> FieldTable {
        match self {
            Self::Add(_) => TRACKED,
            Self::List(a) if a.total => FieldTable::Local(TOTAL_FIELDS),
            Self::List(_) => TRACKED,
            // Both answer with a 204; there is no document to select from.
            Self::Delete(_) | Self::Reset(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `fjo times list --json` answers with no token and no network.
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::Add(a) => add(rt, &api, globals, a, emit).await,
            Cmd::List(a) => list(rt, &api, globals, a, emit).await,
            Cmd::Delete(a) => delete(rt, &api, globals, a).await,
            Cmd::Reset(a) => reset(rt, &api, globals, a).await,
        }
    })
}

// ------------------------------------------------------------------------------------- add

async fn add(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &AddArgs,
    emit: &mut Emit,
) -> Result<()> {
    let seconds = args.duration.seconds();
    let slug = rt.repo(globals)?.slug.clone();
    // `None`, not `Some(String::new())`: no `--user` means the field is omitted and the entry
    // lands on the token's own account. Sending an explicit `""` asks the server to look up a
    // user with no name, which is the same zero-value-for-unset mistake `repo fork` made.
    let user_name = match &args.user {
        Some(u) => Some(u.resolve(api).await?),
        None => None,
    };

    let body = forgejo_model::AddTimeOption { created: None, time: seconds, user_name };
    let added = api
        .issue()
        .add_time(&slug.owner, &slug.name, args.issue.get(), &body)
        .await
        .map_err(|e| explain_not_found(e, &slug))?;

    if emit.machine() {
        return emit.json(&added);
    }
    emit.done(&format!(
        "Recorded {} on {slug}#{} for {}",
        duration::format(added.time),
        args.issue,
        support::render::dash(&added.user_name)
    ));
    Ok(())
}

// ------------------------------------------------------------------------------------ list

async fn list(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let since = args.from.map(|TimeBound(at)| at);
    let before = args.until.map(|EndBound(at)| at);

    // `--total` has to sum every entry in scope, not the first page of them: a total that
    // silently covers 30 of 400 entries is worse than no total at all. So the default limit of
    // 30 is dropped, and only a `--limit` the user asked for out loud survives.
    let window = if args.total { Window::whole(globals) } else { Window::new(globals) };

    let times = if args.all {
        // `--all` reaches `/user/times`, which needs no repository — so repository resolution is
        // never attempted, and `fjo times list --all` works from a home directory.
        let scope = Scope { all: true, slug: None, issue: args.issue };

        // Independent reads, so they overlap. `/user/times` takes no `user` parameter — it is
        // inherently the caller's — so the login behind `--user @me` / `--mine` is only ever a
        // client-side filter, and nothing in the request depends on knowing it first. The other
        // two scopes *do* put `user` on the query, which is why only this branch joins.
        //
        // `join!` with an unwrap in a fixed order rather than `try_join!`: `try_join!` surfaces
        // whichever error happened to occur first, so a host that failed both reads would report a
        // different message run to run. Resolving the login is what a sequential `list` attempted
        // first, so its error stays first.
        //
        // That filter runs here, so the window has to come after it when there is one.
        let scan = if args.user.is_some() || args.mine { Window::ALL } else { window };
        let (user, times) =
            futures::join!(wanted_user(api, args), collect(api, &scope, None, since, before, scan));
        let user = user?;
        let mut times = times?;
        // Applied here rather than passed into `collect`, because the filter is the whole reason
        // the login was needed and `collect` no longer learns it in time.
        retain_user(&mut times, user.as_deref());
        if scan != window {
            window.apply_vec(&mut times);
        }
        times
    } else {
        let user = wanted_user(api, args).await?;
        let scope =
            Scope { all: false, slug: Some(rt.repo(globals)?.slug.clone()), issue: args.issue };
        collect(api, &scope, user.as_deref(), since, before, window).await?
    };

    if args.total {
        return write_total(emit, &times);
    }

    let shown = Shown::counted("entries")
        .when_empty(no_results(args, support::Reach::of(globals)))
        .window(window);
    emit.list(&times, shown, |t| fill_list(t, &times, args.all))?;
    if emit.machine() || times.is_empty() {
        return Ok(());
    }
    // A timesheet is read for its total, so it is always offered — on stderr, so
    // `fjo times list | cut -f3` still sees only entries.
    let seconds: i64 = times.iter().map(|e| e.time).sum();
    emit.done(&format!("Total: {}", duration::format(seconds)));
    Ok(())
}

/// The login `list` should narrow to, or `None` for everyone's entries.
///
/// `--user` wins over `--mine` because naming someone is the more specific request; `--mine` is
/// spelled `@me` through the same resolver so both paths agree on what "me" means.
async fn wanted_user(api: &Api, args: &ListArgs) -> Result<Option<String>> {
    match (&args.user, args.mine) {
        (Some(u), _) => Ok(Some(u.resolve(api).await?)),
        (None, true) => Ok(Some(UserArg::Me.resolve(api).await?)),
        (None, false) => Ok(None),
    }
}

/// Drop the entries that are not `user`'s.
///
/// Only ever needed for `/user/times`, which has no `user` query parameter. Shared between
/// [`collect`] and its `--all` caller so the two cannot drift into disagreeing about what
/// `--user bob` means.
fn retain_user(times: &mut Vec<TrackedTime>, user: Option<&str>) {
    if let Some(u) = user {
        times.retain(|t| t.user_name == u);
    }
}

/// Which of the three tracked-time collections to read.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    /// `/user/times`: every repository, and no repository context needed.
    pub all: bool,
    pub slug: Option<forgejo_core::types::RepoSlug>,
    pub issue: Option<IssueIndex>,
}

/// Read the tracked time in `scope`.
///
/// Takes an `&Api` and plain values rather than a `Runtime`, so the request it builds is testable
/// against a `FakeTransport` — the three endpoints differ only in their path, which is exactly the
/// kind of thing that is wrong once and then wrong forever.
pub(crate) async fn collect(
    api: &Api,
    scope: &Scope,
    user: Option<&str>,
    since: Option<Timestamp>,
    before: Option<Timestamp>,
    window: Window,
) -> Result<Vec<TrackedTime>> {
    if scope.all {
        let query = forgejo_client::query::UserCurrentTrackedTimesQuery {
            since,
            before,
            ..Default::default()
        };
        let mut out = window.drain(api.user().current_tracked_times(&query)).await?;
        // `/user/times` has no `user` parameter — it is inherently yours — so `--user` there can
        // only be a filter applied after the fact.
        retain_user(&mut out, user);
        return Ok(out);
    }

    let slug = scope.slug.clone().ok_or_else(|| {
        support::usage("tracked time in one repository needs a repository; pass -R owner/name")
    })?;
    let found = match scope.issue {
        Some(index) => {
            let query = forgejo_client::query::IssueTrackedTimesQuery {
                since,
                before,
                user: user.map(str::to_owned),
                ..Default::default()
            };
            let ops = api.issue();
            window.drain(ops.tracked_times(&slug.owner, &slug.name, index.get(), &query)).await
        }
        None => {
            let query = forgejo_client::query::RepoTrackedTimesQuery {
                since,
                before,
                user: user.map(str::to_owned),
                ..Default::default()
            };
            window.drain(api.repo().tracked_times(&slug.owner, &slug.name, &query)).await
        }
    };
    found.map_err(|e| explain_not_found(e, &slug))
}

/// The `--total` document: `{duration, entries, seconds}`.
pub(crate) fn total_value(times: &[TrackedTime]) -> Value {
    let seconds: i64 = times.iter().map(|t| t.time).sum();
    json!({
        "duration": duration::format(seconds),
        "entries": times.len(),
        "seconds": seconds,
    })
}

fn write_total(emit: &mut Emit, times: &[TrackedTime]) -> Result<()> {
    if emit.machine() {
        return emit.json(&total_value(times));
    }
    // One line on stdout, not stderr: this *is* the answer, and `fjo times list --total`
    // belongs in a `$(…)`.
    let seconds: i64 = times.iter().map(|t| t.time).sum();
    emit.line(&duration::format(seconds))?;
    emit.done(&format!("{} entr{}", times.len(), if times.len() == 1 { "y" } else { "ies" }));
    Ok(())
}

/// The `list` table.
///
/// `qualified` prefixes the repository to each issue number, which `--all` needs: `#3` on its own
/// is meaningless across repositories, and spanning them is that flag's whole purpose.
pub(crate) fn fill_list(t: &mut Table, times: &[TrackedTime], qualified: bool) {
    t.headers(["ID", "ISSUE", "TIME", "USER", "WHEN"]);
    for entry in times {
        t.row([
            entry.id.to_string(),
            issue_label(entry, qualified),
            duration::format_compact(entry.time),
            support::render::dash(&entry.user_name),
            support::render::when(entry.created),
        ]);
    }
}

/// `#42`, or `owner/repo#42` when the list spans repositories.
///
/// Falls back to the deprecated `issue_id` only when the embedded issue is absent: that field is
/// a *database* id, not the number a user recognises, so it is a last resort and marked as one.
fn issue_label(entry: &TrackedTime, qualified: bool) -> String {
    match &entry.issue {
        Some(issue) => match (&issue.repository, qualified) {
            (Some(repo), true) => format!("{}#{}", repo.full_name, issue.number),
            _ => format!("#{}", issue.number),
        },
        None => format!("id:{}", entry.issue_id),
    }
}

/// Nothing listed, and how to record some as this caller: tracked time and a stopwatch are
/// per user.
fn no_results(args: &ListArgs, reach: support::Reach<'_>) -> String {
    let scope = match (args.all, args.issue) {
        (true, _) => "any of your repositories".to_owned(),
        (false, Some(i)) => format!("issue #{i}"),
        (false, None) => "this repository".to_owned(),
    };
    format!(
        "No tracked time on {scope}. `{}` records some, and `{}` times it live.",
        reach.typed("times add ISSUE DURATION"),
        reach.typed("stopwatch start ISSUE"),
    )
}

// -------------------------------------------------------------------------- delete / reset

async fn delete(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &DeleteArgs) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    support::confirm(
        args.yes,
        support::Action::Question(&format!(
            "Delete tracked-time entry {} on {slug}#{}?",
            args.id, args.issue
        )),
    )?;
    api.issue()
        .delete_time(&slug.owner, &slug.name, args.issue.get(), args.id.get())
        .await
        .map_err(|e| explain_not_found(e, &slug))?;
    support::note(rt.term(), &format!("Deleted entry {}", args.id));
    Ok(())
}

async fn reset(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &ResetArgs) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    support::confirm(
        args.yes,
        support::Action::Question(&format!(
            "Delete ALL tracked time on {slug}#{} — every user's entries, not just yours?",
            args.issue
        )),
    )?;
    api.issue()
        .reset_time(&slug.owner, &slug.name, args.issue.get())
        .await
        .map_err(|e| explain_not_found(e, &slug))?;
    support::note(rt.term(), &format!("Cleared the timesheet on {slug}#{}", args.issue));
    Ok(())
}

// ----------------------------------------------------------------------------------- shared

/// Turn the 404 an instance with time tracking switched off returns into an explanation.
///
/// Forgejo answers *every* tracked-time endpoint with 404 when the repository has the timetracker
/// unit disabled — indistinguishable, from the status alone, from a missing issue. `tea` reports
/// "not found" here and users conclude they typed the wrong number.
pub(crate) fn explain_not_found(e: Error, slug: &forgejo_core::types::RepoSlug) -> Error {
    if !e.is_not_found() {
        return e;
    }
    e.with_hint(format!(
        "{slug} answered \"not found\" for a tracked-time request. Either the issue does not \
         exist, or time tracking is switched off for this repository — check Settings ▸ Units ▸ \
         Enable Time Tracking, or `{}`. Instance-wide it is [service] ENABLE_TIMETRACKING.",
        forgejo_core::error::render::command(
            "repo view --json has_issues",
            crate::session::instance().as_ref().map(|h| h.as_str()),
            Some(slug)
        )
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;

    /// Bug this prevents: the empty list's hints printed without the `--login` and `--sudo` it
    /// ran with, so pasted they recorded time, or started a stopwatch, as the default account.
    #[test]
    fn the_empty_hint_records_time_as_the_caller() {
        let globals = GlobalOpts {
            login: Some("ops".into()),
            repo: Some("o/r".parse().unwrap()),
            ..GlobalOpts::default()
        };
        let args = ListArgs {
            issue: None,
            all: false,
            mine: false,
            user: None,
            from: None,
            until: None,
            total: false,
        };
        let said = no_results(&args, support::Reach::of(&globals));
        // And in the repository typed with -R: an issue number means nothing elsewhere.
        assert!(said.contains("`fjo times add ISSUE DURATION -R o/r --login ops`"), "{said}");
        assert!(said.contains("`fjo stopwatch start ISSUE -R o/r --login ops`"), "{said}");
    }
    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    /// Two entries with **null** timestamps, deliberately.
    ///
    /// `support::render::when` renders in the reader's own zone, so a fixture with a real instant would
    /// snapshot differently in CI than on a developer's machine — a snapshot people re-accept
    /// without reading is worse than no snapshot. The formatting itself is pinned in UTC by
    /// `support::render::tests::a_real_timestamp_is_rendered_to_the_minute`.
    const ENTRIES: &str = r#"[
      {"id":7,"time":5100,"user_name":"alice","created":null,
       "issue":{"number":42,"title":"Make it faster",
                "repository":{"full_name":"them/proj","name":"proj","owner":"them","id":1}}},
      {"id":8,"time":900,"user_name":"bob","created":null,
       "issue":{"number":42,"title":"Make it faster",
                "repository":{"full_name":"them/proj","name":"proj","owner":"them","id":1}}}
    ]"#;

    fn entries() -> Vec<TrackedTime> {
        serde_json::from_str(ENTRIES).expect("the fixture is valid TrackedTime JSON")
    }

    fn slug() -> forgejo_core::types::RepoSlug {
        forgejo_core::types::RepoSlug::new("them", "proj")
    }

    /// Bug this prevents: `list` sending the *repository* path when an issue was named, or the
    /// other way round. The three scopes differ only in their URL, so a mix-up returns a
    /// plausible-looking answer about the wrong thing — and `--from`/`--until`/`--user` have to
    /// reach the wire as `since`/`before`/`user`, whose names do not match the flags.
    #[tokio::test]
    async fn each_scope_requests_its_own_endpoint_with_the_filters_on_the_query() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/issues/42/times",
                    testing::one_page(ENTRIES),
                )
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/times",
                    testing::one_page(ENTRIES),
                )
                .on(testing::method("GET"), "/api/v1/user/times", testing::one_page(ENTRIES))
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        let since = Timestamp::from_jiff("2026-09-01T00:00:00Z".parse().unwrap());

        // One issue.
        let scope = Scope { all: false, slug: Some(slug()), issue: Some(IssueIndex::new(42)) };
        let out =
            collect(&api, &scope, Some("alice"), Some(since), None, Window::ALL).await.unwrap();
        assert_eq!(out.len(), 2);
        let call =
            &fake.calls_to(&testing::method("GET"), "/api/v1/repos/them/proj/issues/42/times")[0];
        assert_eq!(call.query_param("user"), Some("alice"));
        assert!(
            call.query.contains("since="),
            "--from must reach the wire as `since`: {}",
            call.query
        );

        // The whole repository.
        let scope = Scope { all: false, slug: Some(slug()), issue: None };
        collect(&api, &scope, None, None, None, Window::ALL).await.unwrap();
        assert_eq!(
            fake.calls_to(&testing::method("GET"), "/api/v1/repos/them/proj/times").len(),
            1
        );

        // Every repository — and no repository context is used, which is why `slug` is None here.
        let scope = Scope { all: true, slug: None, issue: None };
        collect(&api, &scope, None, None, None, Window::ALL).await.unwrap();
        assert_eq!(fake.calls_to(&testing::method("GET"), "/api/v1/user/times").len(), 1);
    }

    /// Bug this prevents: `--user` being silently dropped on `--all`. `/user/times` has no `user`
    /// parameter, so the filter has to be applied client-side or a report of "what bob logged"
    /// would quietly be "what everyone logged".
    #[tokio::test]
    async fn a_user_filter_is_applied_client_side_for_the_all_repositories_scope() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/user/times",
            testing::one_page(ENTRIES),
        ));
        let api = testing::api(fake.clone());
        let scope = Scope { all: true, slug: None, issue: None };
        let out = collect(&api, &scope, Some("bob"), None, None, Window::ALL).await.unwrap();
        assert_eq!(out.len(), 1, "only bob's entry should survive");
        assert_eq!(out[0].user_name, "bob");
        let call = &fake.calls_to(&testing::method("GET"), "/api/v1/user/times")[0];
        assert!(
            !call.query.contains("user="),
            "the endpoint has no user parameter: {}",
            call.query
        );
    }

    /// The same property once the `--all` branch stops telling `collect` who it is looking for.
    ///
    /// Bug this prevents: overlapping the `GET /user` with the times walk and losing the filter in
    /// the move. `list` now joins the two, so `collect` is handed `None` and applies nothing — if
    /// the call site forgot [`retain_user`], `--all --user bob` would quietly report everyone's
    /// hours under bob's name, and the request would still look correct on the wire.
    #[tokio::test]
    async fn the_all_scope_still_filters_by_user_when_the_login_is_resolved_alongside_it() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/user/times",
            testing::one_page(ENTRIES),
        ));
        let api = testing::api(fake.clone());
        let scope = Scope { all: true, slug: None, issue: None };

        // Exactly what the joined call site does: walk with no user, then filter.
        let mut out = collect(&api, &scope, None, None, None, Window::ALL).await.unwrap();
        assert!(out.len() > 1, "the fixture has to contain somebody else's entry to be a test");
        retain_user(&mut out, Some("bob"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].user_name, "bob");

        // And knowing the login early buys nothing on the wire, which is what makes the join safe.
        let call = &fake.calls_to(&testing::method("GET"), "/api/v1/user/times")[0];
        assert!(
            !call.query.contains("user="),
            "the endpoint has no user parameter: {}",
            call.query
        );
    }

    /// `--all --mine` is the degenerate case: `/user/times` is already only yours, so the filter
    /// matches every row. It is kept anyway rather than special-cased, because the `GET /user` it
    /// depends on is also what proves the token still belongs to the login it claims.
    #[test]
    fn filtering_the_all_scope_by_your_own_login_keeps_everything() {
        let mut mine: Vec<TrackedTime> =
            entries().into_iter().map(|t| TrackedTime { user_name: "alice".into(), ..t }).collect();
        let before = mine.len();
        retain_user(&mut mine, Some("alice"));
        assert_eq!(mine.len(), before);
        // And `None` is not a filter at all.
        let mut all = entries();
        let before = all.len();
        retain_user(&mut all, None);
        assert_eq!(all.len(), before);
    }

    /// Bug this prevents: `add` sending the duration as the user typed it, or in minutes. The API
    /// takes seconds, and `1h25m` is 5100 of them.
    #[tokio::test]
    async fn add_posts_the_duration_as_whole_seconds() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("POST"),
            "/api/v1/repos/them/proj/issues/42/times",
            Canned::json(200, r#"{"id":9,"time":5100,"user_name":"alice"}"#),
        ));
        let api = testing::api(fake.clone());
        let body = forgejo_model::AddTimeOption {
            created: None,
            time: duration::parse_seconds("1h25m").unwrap(),
            user_name: None,
        };
        api.issue().add_time("them", "proj", 42, &body).await.unwrap();
        let call =
            &fake.calls_to(&testing::method("POST"), "/api/v1/repos/them/proj/issues/42/times")[0];
        let sent: serde_json::Value =
            serde_json::from_slice(call.body.as_ref().expect("a JSON body")).unwrap();
        assert_eq!(sent["time"], 5100);
    }

    /// The table as a list command prints it, banner and all.
    fn render_list(term: &crate::output::Term, times: &[TrackedTime], qualified: bool) -> String {
        testing::listed(term, times, Shown::counted("entries"), |t| fill_list(t, times, qualified))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        let times = entries();
        insta::assert_snapshot!("times_list_human", render_list(&testing::term(), &times, false));
        insta::assert_snapshot!(
            "times_list_piped",
            render_list(&crate::output::Term::piped(), &times, false)
        );
        // `--all` qualifies the ISSUE column with the repository, because `#42` alone means
        // nothing once the list spans repositories.
        insta::assert_snapshot!("times_list_all", render_list(&testing::term(), &times, true));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "times_list_json",
            testing::as_json(TRACKED, "id,time,user_name", &entries())
        );
    }

    /// The `--total` document, which is the one place this group invents field names.
    #[test]
    fn the_total_document_carries_the_duration_the_count_and_the_seconds() {
        insta::assert_snapshot!(
            "times_total_json",
            testing::as_json(
                FieldTable::Local(TOTAL_FIELDS),
                "duration,entries,seconds",
                &total_value(&entries())
            )
        );
    }

    /// Bug this prevents: printing the deprecated `issue_id` — a database id — in a column
    /// headed ISSUE, so `fjo times delete <that number>` operates on a different, real issue.
    #[test]
    fn the_issue_column_shows_the_number_users_recognise() {
        let mut entry = TrackedTime { issue_id: 91_827, ..TrackedTime::default() };
        entry.issue = Some(forgejo_model::Issue {
            number: IssueIndex::new(42),
            repository: Some(forgejo_model::RepositoryMeta {
                full_name: "them/proj".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(issue_label(&entry, false), "#42");
        assert_eq!(issue_label(&entry, true), "them/proj#42");

        // With no embedded issue there is nothing but the database id, and it is labelled as
        // one so nobody mistakes it for a number they can type.
        let bare = TrackedTime { issue_id: 91_827, ..TrackedTime::default() };
        assert_eq!(issue_label(&bare, false), "id:91827");
    }

    /// Bug this prevents: reporting a repository with time tracking disabled as a missing
    /// issue. Both are a bare 404, and the wrong reading sends the user to check their typing
    /// instead of the repository's settings.
    ///
    /// And it stays a not-found: exit 5, with the request it came from, so a script that tests
    /// for "not found" still sees one.
    #[test]
    fn a_404_names_time_tracking_as_a_possible_cause() {
        let e = explain_not_found(
            Error::new(ErrorKind::ResourceNotFound {
                kind: forgejo_core::error::Resource::Issue,
                id: "42".to_owned(),
                slug: Some(forgejo_core::types::RepoSlug::new("them", "proj")),
                org: None,
                server_message: None,
            })
            .with_ctx(forgejo_core::error::RequestCtx { status: Some(404), ..Default::default() }),
            &forgejo_core::types::RepoSlug::new("them", "proj"),
        );
        assert_eq!(e.exit_code(), 5);
        assert!(matches!(*e.kind, ErrorKind::ResourceNotFound { .. }), "{:?}", e.kind);
        assert_eq!(e.ctx.status, Some(404));
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("time tracking is switched off"), "{msg}");
        assert!(msg.contains("ENABLE_TIMETRACKING"), "{msg}");
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const ENTRIES: &str = r#"[
      {"id":7,"time":5100,"user_name":"alice","created":null,
       "issue":{"number":42,"title":"Make it faster",
                "repository":{"full_name":"them/proj","name":"proj","owner":"them","id":1}}},
      {"id":8,"time":900,"user_name":"bob","created":null,
       "issue":{"number":42,"title":"Make it faster",
                "repository":{"full_name":"them/proj","name":"proj","owner":"them","id":1}}}
    ]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/them/proj/issues/42/times",
            t::one_page(ENTRIES),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/them/proj/issues/43/times", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/them/proj/times", t::one_page(ENTRIES));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/them/proj/issues/42/times",
            forgejo_core::http::transport::Canned::json(
                200,
                r#"{"id":9,"time":5100,"user_name":"alice","created":null}"#,
            ),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/them/proj/issues/42/times/9", t::empty());
        let r = ["-R", "them/proj"];
        let line = |args: &[&'static str]| -> Vec<&'static str> {
            args.iter().copied().chain(r.iter().copied()).collect()
        };
        let runs = [
            line(&["times", "list", "42"]),
            line(&["times", "list", "42", "--json", "id,time,user_name"]),
            line(&["times", "list", "42", "--jq", ".[].user_name"]),
            line(&["times", "list", "42", "--json"]),
            line(&["times", "list", "43"]),
            line(&["times", "list", "43", "--json", "id"]),
            line(&["times", "list"]),
            line(&["times", "list", "--total"]),
            line(&["times", "list", "--total", "--json", "duration,seconds"]),
            line(&["times", "list", "--total", "--jq", ".entries"]),
            line(&["times", "list", "--total", "--json"]),
            line(&["times", "add", "42", "1h25m"]),
            line(&["times", "add", "42", "1h25m", "--json", "id,time"]),
            line(&["times", "add", "42", "1h25m", "--jq", ".user_name"]),
            line(&["times", "add", "42", "1h25m", "--json"]),
            line(&["times", "delete", "42", "9", "--yes"]),
            line(&["times", "delete", "42", "9", "--yes", "--json", "id"]),
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo
        ));
    }
}
