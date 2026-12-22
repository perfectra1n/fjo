//! `fjo status` — the cross-repository dashboard `tea` conspicuously lacks.
//!
//! Every other list command in `fjo` is scoped to one repository, which means the question people
//! actually start their day with — *what is waiting for me anywhere?* — needs one command per
//! repository and a lot of scrolling. `/repos/issues/search` answers it in a single call because it
//! searches every repository the token can see, and the notification endpoint supplies what
//! happened since you last looked.
//!
//! This earns its place as a porcelain command on two counts from
//! `docs/porcelain-conventions.md`: it is several API calls behind one word, and its rendering —
//! labelled sections of aligned rows — is materially better than several JSON arrays.
//!
//! # Sections
//!
//! Assigned issues, assigned pull requests, review requests, mentions (open issues and pull
//! requests that mention you) and unread notifications are instance-wide. The last section, the
//! failing Actions runs, is about **the repository you are in** (or the one `-R` names): a
//! workflow whose latest run on a branch or pull request failed. Outside a repository it is left
//! out silently, and `--no-runs` leaves it out anywhere, so `fjo status` keeps working in `/tmp`.
//!
//! # One section never hides another
//!
//! The sections need different things of a token (`read:issue`, `read:notification`,
//! `read:repository`) and of the server, so any of them can fail alone. Each is read on its own;
//! one that failed is named on stderr, shown as not read (`null` under `--json`, never an empty
//! list, which would say that nothing is waiting), and the rest are printed. The command then
//! ends with that failure, so a script does not take part of a dashboard for the whole.
//!
//! Runs that are simply not there to read (Actions off, or a token that may not see them) are not
//! a failure: the section is about whatever directory this ran in, not something that was asked
//! for.

use std::collections::BTreeSet;
use std::io::Write;
use std::ops::ControlFlow;
use std::time::Duration;

use clap::Args as ClapArgs;
use forgejo_client::{Api, query};
use forgejo_core::Result;
use forgejo_core::context::none_here;
use forgejo_core::error::render::error_line;
use forgejo_core::error::{Error, ErrorKind};
use forgejo_core::types::{RepoSlug, same_name_ci};
use forgejo_model::{ActionRun, Issue, NotificationThread};
use futures::TryStreamExt;
use serde::Serialize;

use crate::args::{ActionsOutcome, Refusal, RunStatus, StateFilter, ThreadState, UserArg};
use crate::cmd::support;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{Emit, FieldTable, Prepared, Window};
use crate::global::GlobalOpts;
use crate::output::{Table, Term, project::FieldKind, project::FieldSpec};
use crate::runtime::Runtime;

/// `--json` selects whole sections, because that is what the top-level keys are.
///
/// `--json review_requests --jq '.review_requests[].html_url'` is the intended shape; a section is
/// an array of the API's issue, notification or run objects, so every field name inside one is
/// Forgejo's (see `docs/output.md`).
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec {
        name: "assigned_issues",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open issues assigned to you, anywhere",
    },
    FieldSpec {
        name: "assigned_pull_requests",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open pull requests assigned to you",
    },
    FieldSpec {
        name: "review_requests",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "pull requests waiting for your review",
    },
    FieldSpec {
        name: "mentions",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open issues and pull requests that mention you",
    },
    FieldSpec {
        name: "activity",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "unread notification threads",
    },
    FieldSpec {
        name: "failing_runs",
        kind: FieldKind::Json,
        doc: "the repository you are in, and its workflows whose latest run on a ref failed",
    },
];

/// What each section is called on stderr.
const ASSIGNED_ISSUES: &str = "assigned issues";
const ASSIGNED_PULLS: &str = "assigned pull requests";
const REVIEW_REQUESTS: &str = "review requests";
const MENTIONS: &str = "mentions";
const NOTIFICATIONS: &str = "notifications";
const FAILING_RUNS: &str = "failing runs";

/// The most time each request is given, so that a section whose request is never answered fails
/// alone rather than holding up the others.
const REQUEST_TIME: Duration = Duration::from_secs(30);

/// How many recent runs are read to find the failing ones.
const RECENT_RUNS: i32 = 50;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Leave a repository out; repeatable
    #[arg(short = 'e', long = "exclude", value_name = "OWNER/NAME", value_parser = excluded)]
    pub exclude: Vec<RepoSlug>,

    /// Only look at repositories owned by this user or organization
    #[arg(short = 'o', long = "org", value_name = "OWNER")]
    pub org: Option<UserArg>,

    /// Leave out the failing Actions runs of the repository you are in
    #[arg(long = "no-runs")]
    pub no_runs: bool,
}

const LONG_HELP: &str = "\
Show assigned issues, assigned pull requests, review requests, mentions and unread notifications
from every repository you can see, and the failing Actions runs of the repository you are in.

Failing runs are the workflows whose latest run on a branch or pull request failed, among the
last 50 runs; one that has run again since, or is running, drops off. A run that was skipped
does not count, and one that was cancelled only for what the same event started. A closed pull
request's failed run stays until it falls out of those 50. They are left out outside a repository,
and with --no-runs.

A section that cannot be read (a token without its scope, say) does not hide the others: it is
named on stderr, null under --json, and the command exits with that failure's code.

--limit applies separately to each section: 30 per section by default; --paginate lists all. The
heading of a section with more than that says so.
No checkout is required.

  fjo status
  fjo status --org my-team
  fjo status -e noisy/repo -e other/repo
  fjo status --json review_requests --jq '.review_requests[].html_url'
  fjo status --json failing_runs --jq '.failing_runs.runs[]?.html_url'";

/// One dashboard, assembled from typed sections.
///
/// `None` is a section with no answer: it failed, or `--json` did not select it and it was not
/// asked for (and is not printed either).
#[derive(Debug, Default, Serialize)]
struct Dashboard {
    assigned_issues: Option<Vec<Issue>>,
    #[serde(rename = "assigned_pull_requests")]
    assigned_pulls: Option<Vec<Issue>>,
    review_requests: Option<Vec<Issue>>,
    /// Open issues and pull requests that mention you, most recently created first (the order
    /// Forgejo's search cuts each half in), at most `--limit`.
    mentions: Option<Vec<Issue>>,
    #[serde(rename = "activity")]
    unread: Option<Vec<NotificationThread>>,
    /// Absent (not `null`) when no repository was in play, so a script can tell "none failing"
    /// from "not looked"; present with `readable: false` when the runs could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    failing_runs: Option<FailingRuns>,
    /// The sections, by name, that `--limit` cut.
    #[serde(skip)]
    cut: Vec<&'static str>,
}

/// The rows of a section, and whether `--limit` left any out.
type Cut<T> = (T, bool);

/// The sections that failed, by name, and why.
#[derive(Debug, Default)]
struct Failures(Vec<(&'static str, Error)>);

impl Failures {
    /// The section `answer` holds, naming it in `cut` when it was cut, or `None` with its failure
    /// kept.
    fn or_note<T>(
        &mut self,
        cut: &mut Vec<&'static str>,
        name: &'static str,
        answer: Option<Result<Cut<T>>>,
    ) -> Option<T> {
        match answer? {
            Ok((rows, more)) => {
                if more {
                    cut.push(name);
                }
                Some(rows)
            }
            Err(e) => {
                self.0.push((name, e));
                None
            }
        }
    }

    /// Say which sections are missing: one line for each reason, since one missing scope takes
    /// several sections with it.
    fn warn(&self) {
        for line in self.lines() {
            support::warn(&line);
        }
    }

    fn lines(&self) -> Vec<String> {
        let mut reasons: Vec<(String, Vec<&str>)> = Vec::new();
        for (name, e) in &self.0 {
            let why = error_line(e);
            match reasons.iter_mut().find(|(known, _)| *known == why) {
                Some((_, names)) => names.push(name),
                None => reasons.push((why, vec![name])),
            }
        }
        reasons
            .into_iter()
            .map(|(why, names)| format!("could not read {}: {why}", names.join(", ")))
            .collect()
    }

    /// What the command ends with: the first failure.
    fn into_result(self) -> Result<()> {
        self.0.into_iter().next().map_or(Ok(()), |(_, e)| Err(e))
    }
}

/// The failing runs of one repository.
#[derive(Debug, Serialize)]
struct FailingRuns {
    /// `owner/name`, as the API spells a repository's `full_name`.
    #[serde(serialize_with = "full_name")]
    repository: RepoSlug,
    /// False when the runs could not be read (Actions off, no access, or an error), so a script
    /// does not take an unread section for a passing one. `runs` is then empty.
    readable: bool,
    runs: Vec<ActionRun>,
}

impl FailingRuns {
    fn unreadable(repository: &RepoSlug) -> Self {
        Self { repository: repository.clone(), readable: false, runs: Vec::new() }
    }
}

fn full_name<S: serde::Serializer>(slug: &RepoSlug, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.collect_str(slug)
}

impl Dashboard {
    /// Whether any section has an answer. Runs marked unreadable are not one.
    fn has_any(&self) -> bool {
        self.assigned_issues.is_some()
            || self.assigned_pulls.is_some()
            || self.review_requests.is_some()
            || self.mentions.is_some()
            || self.unread.is_some()
            || self.failing_runs.as_ref().is_some_and(|f| f.readable)
    }

    /// Whether every section was read and has nothing in it. Runs that could not be read are not
    /// "none failing": no all-clear for them.
    fn is_empty(&self) -> bool {
        fn none<T>(section: &Option<Vec<T>>) -> bool {
            section.as_ref().is_some_and(Vec::is_empty)
        }
        none(&self.assigned_issues)
            && none(&self.assigned_pulls)
            && none(&self.review_requests)
            && none(&self.mentions)
            && none(&self.unread)
            && self.failing_runs.as_ref().is_none_or(|f| f.readable && f.runs.is_empty())
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Field discovery answers before any request.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let _bounded = forgejo_core::http::bound_requests(REQUEST_TIME, None);
        let org = UserArg::resolve_opt(args.org.as_ref(), &api).await?;
        // A section the selected --json fields leave out is not asked for; the human view shows
        // every one.
        let selected = |field: &str| !emit.machine() || emit.selects(field);
        let here = match !args.no_runs && selected("failing_runs") {
            true => runs_repository(rt, globals),
            false => None,
        };
        let here = here.filter(|slug| in_org(rt.term(), slug, org.as_deref()));
        // An excluded repository's runs are not read at all, rather than read and dropped.
        let here = here.filter(|slug| !args.exclude.iter().any(|e| e.same_repo(slug)));
        if let Some(org) = org.as_ref().filter(|_| !emit.machine()) {
            support::note(
                rt.term(),
                &format!(
                    "Recent Activity is narrowed to {org} by fjo; the inbox has no owner filter"
                ),
            );
        }
        let scope = Scope { org: org.as_deref(), excluded: &args.exclude };
        let (board, failures) =
            fetch(rt.term(), &api, Window::new(globals), scope, here.as_ref(), selected).await;
        // Nothing could be read: the failure is the whole answer.
        if !board.has_any() && !failures.0.is_empty() {
            return failures.into_result();
        }
        failures.warn();
        if !board.cut.is_empty() {
            support::note(
                rt.term(),
                &format!(
                    "showing the first {} of each of {}; raise --limit, or pass --paginate, to \
                     see more",
                    support::limit(globals),
                    board.cut.join(", ")
                ),
            );
        }
        let shown = show(emit, &board, failures.0.is_empty());
        // The section's failure before a filter's that tripped over its `null`.
        failures.into_result().and(shown)
    })
}

fn show(emit: &mut Emit, board: &Dashboard, whole: bool) -> Result<()> {
    if emit.machine() {
        return emit.json(board);
    }
    // Emptiness is success. A clear inbox is the good outcome, and exiting non-zero for it would
    // break `fjo status && echo all clear`.
    if whole && board.is_empty() {
        emit.done(
            "no assigned issues, pull requests, review requests, mentions, or unread notifications",
        );
    }
    let term = *emit.term();
    emit.render_text(|out| write_human(board, &term, out))
}

/// The repository whose runs to show: a typed `-R`, else the checkout's, else none.
///
/// Never an error: `fjo status` works anywhere, and where no repository of the instance is, there is
/// no runs section. One that was named and cannot be used, or that several remotes could be, is
/// said rather than dropped.
fn runs_repository(rt: &Runtime, globals: &GlobalOpts) -> Option<RepoSlug> {
    let e = match rt.repo(globals) {
        Ok(ctx) => return Some(ctx.slug.clone()),
        Err(e) => e,
    };
    if let ErrorKind::AmbiguousRemote { candidates, .. } = e.kind() {
        let remotes: Vec<String> =
            candidates.iter().map(|c| format!("{} is {}", c.remote, c.slug)).collect();
        support::warn(&format!(
            "failing runs left out: several remotes could be the repository you are in ({}); \
             choose one with `{}`, or name one with -R",
            remotes.join(", "),
            support::Reach::of(globals).command("repo set-default"),
        ));
    } else if globals.repo.is_some() || !none_here(&e) {
        support::warn(&format!("failing runs left out: {}", error_line(&e)));
    }
    None
}

/// Whether the repository you are in belongs to `--org`, when one was given. One that does not
/// is left out of a dashboard narrowed to that owner, with a note saying so.
fn in_org(term: &Term, slug: &RepoSlug, org: Option<&str>) -> bool {
    match org {
        Some(org) if !same_name_ci(org, &slug.owner) => {
            support::note(
                term,
                &format!("failing runs left out: {slug} is not owned by --org {org}"),
            );
            false
        }
        Some(_) | None => true,
    }
}

/// Which items a dashboard keeps: `--org`'s, and none from an `-e` repository.
#[derive(Debug, Clone, Copy)]
struct Scope<'a> {
    org: Option<&'a str>,
    excluded: &'a [RepoSlug],
}

impl Scope<'_> {
    /// Whether an item from the repository `full_name` is from an `-e` repository.
    fn excludes(self, full_name: Option<&str>) -> bool {
        is_excluded(full_name, self.excluded)
    }

    /// Whether the repository `full_name` belongs to `--org`; every one does without it. For the
    /// inbox, whose route has no owner filter.
    fn owns(self, full_name: Option<&str>) -> bool {
        self.org.is_none_or(|org| {
            full_name
                .and_then(|name| name.split_once('/'))
                .is_some_and(|(owner, _)| same_name_ci(owner, org))
        })
    }
}

/// Every section `selected` asks for, concurrently, with the failures of those that had no answer.
///
/// Joined rather than sequential `await`s: they are independent reads, and on a self-hosted
/// instance across a WAN the difference is one round trip against several. Each is awaited to its
/// own answer, so one that fails takes no other with it (see the module docs).
///
/// Each section drains through the [`Window`] rather than one plain request, because Forgejo
/// silently clamps `limit` to `max_response_items` (50 by default): asking for `--limit 200` and
/// stopping at the first short page is the data-loss bug `forgejo_core::http::paginate` documents at
/// length. What `-e` leaves out (and, for the inbox, what `--org` does) is filtered from the
/// stream *before* the window, so a section still fills to `--limit` with what it keeps.
async fn fetch(
    term: &Term,
    api: &Api,
    window: Window,
    scope: Scope<'_>,
    here: Option<&RepoSlug>,
    selected: impl Fn(&str) -> bool,
) -> (Dashboard, Failures) {
    let search = async |field: &str, kind: &str, q: query::IssueSearchIssuesQuery| {
        if !selected(field) {
            return None;
        }
        let q = query::IssueSearchIssuesQuery {
            state: Some(StateFilter::Open.as_query().to_owned()),
            owner: scope.org.map(str::to_owned),
            r#type: Some(kind.to_owned()),
            ..q
        };
        let kept = move |i: &Issue| {
            std::future::ready(!scope.excludes(i.repository.as_ref().map(|r| r.full_name.as_str())))
        };
        Some(window.drain_and_peek(api.issue().search_issues(&q).try_filter(kept)).await)
    };
    let assigned = || query::IssueSearchIssuesQuery { assigned: Some(true), ..Default::default() };
    let mentioned =
        || query::IssueSearchIssuesQuery { mentioned: Some(true), ..Default::default() };
    let requested =
        query::IssueSearchIssuesQuery { review_requested: Some(true), ..Default::default() };
    let mentions = async {
        let halves = futures::join!(
            search("mentions", "issues", mentioned()),
            search("mentions", "pulls", mentioned())
        );
        match halves {
            (Some(Ok((issues, more_issues))), Some(Ok((pulls, more_pulls)))) => {
                let more = more_issues || more_pulls || issues.len() + pulls.len() > window.cap();
                Some(Ok((merge_mentions(issues, pulls, window.cap()), more)))
            }
            // Half of the section would read as all of it.
            (Some(Err(e)), _) | (_, Some(Err(e))) => Some(Err(e)),
            (None, _) | (_, None) => None,
        }
    };
    // Unread only: with no `status-types` Forgejo answers unread *and pinned*, and a pinned
    // thread is one you kept, not one waiting for you. The route has no owner filter, so
    // `--org` is applied here too.
    let activity = query::NotifyGetListQuery {
        status_types: vec![ThreadState::Unread.as_str().to_owned()],
        ..Default::default()
    };
    let unread = async {
        if !selected("activity") {
            return None;
        }
        let threads = api.notify().get_list(&activity).try_filter(move |t| {
            let repo = t.repository.as_ref().map(|r| r.full_name.as_str());
            std::future::ready(scope.owns(repo) && !scope.excludes(repo))
        });
        Some(window.drain_and_peek(threads).await)
    };
    let runs = async {
        match here {
            Some(slug) => Some(failing_runs(term, api, slug, window.cap()).await),
            None => None,
        }
    };
    let (issues, pulls, requests, mentions, unread, runs) = futures::join!(
        search("assigned_issues", "issues", assigned()),
        search("assigned_pull_requests", "pulls", assigned()),
        search("review_requests", "pulls", requested),
        mentions,
        unread,
        runs,
    );
    let mut failures = Failures::default();
    let mut cut = Vec::new();
    let mut board = Dashboard {
        assigned_issues: failures.or_note(&mut cut, ASSIGNED_ISSUES, issues),
        assigned_pulls: failures.or_note(&mut cut, ASSIGNED_PULLS, pulls),
        review_requests: failures.or_note(&mut cut, REVIEW_REQUESTS, requests),
        mentions: failures.or_note(&mut cut, MENTIONS, mentions),
        unread: failures.or_note(&mut cut, NOTIFICATIONS, unread),
        failing_runs: failures.or_note(&mut cut, FAILING_RUNS, runs).or_else(|| {
            // Marked, not left out: absent says that no repository was looked at.
            here.map(FailingRuns::unreadable)
        }),
        cut: Vec::new(),
    };
    board.cut = cut;
    (board, failures)
}

/// Mentioned issues and mentioned pulls merged, most recently created first, cut to `cap`.
///
/// By creation, not by update: Forgejo's search answers each half newest-created first and the
/// window cut each to `cap` in that order, so a merge by update time would present the cut as the
/// most recent activity while an older item updated today was never read.
fn merge_mentions(issues: Vec<Issue>, pulls: Vec<Issue>, cap: usize) -> Vec<Issue> {
    let mut all: Vec<Issue> = issues.into_iter().chain(pulls).collect();
    // `Reverse` on the key, not a reversed sort, so ties keep the order the server gave them.
    all.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    all.truncate(cap);
    all
}

/// The workflows of `slug` whose latest run on a branch or pull request failed, at most `cap`.
///
/// Marked unreadable, with a note, when they are not there to read ([`unreadable`]); any other
/// failure (a 500, a timeout) is the section's.
async fn failing_runs(
    term: &Term,
    api: &Api,
    slug: &RepoSlug,
    cap: usize,
) -> Result<Cut<FailingRuns>> {
    let recent_runs = usize::try_from(RECENT_RUNS).unwrap_or_default();
    let mut recent: Vec<ActionRun> = Vec::new();
    // Walked page by page: an instance whose `max_response_items` is under 50 answers a page of
    // 50 with fewer, without saying so.
    let walked = support::envelope(
        None,
        async |page| {
            let q = query::ListActionRunsQuery {
                limit: Some(RECENT_RUNS),
                page: Some(page),
                ..Default::default()
            };
            let response = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((response.workflow_runs, response.total_count))
        },
        |runs| {
            recent.extend(runs);
            match recent.len() >= recent_runs {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            }
        },
    )
    .await;
    match walked {
        Ok(_) => recent.truncate(recent_runs),
        Err(e) if unreadable(&e) => {
            support::note(
                term,
                &format!(
                    "the Actions runs of {slug} are not readable (Actions is off, or the token \
                     cannot see them); pass --no-runs to skip them"
                ),
            );
            return Ok((FailingRuns::unreadable(slug), false));
        }
        Err(e) => return Err(e),
    }
    let mut runs = failing(recent);
    let more = runs.len() > cap;
    runs.truncate(cap);
    Ok((FailingRuns { repository: slug.clone(), readable: true, runs }, more))
}

/// Whether the runs route answered "not for you": a 404 (Actions off, or a checkout of a
/// repository this instance does not have), a 403, or a token without the scope.
fn unreadable(e: &Error) -> bool {
    e.not_found().is_some()
        || matches!(e.kind(), ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. })
}

/// The latest run of each workflow and ref, where that is a failure; newest first.
///
/// Whatever started it: a push that failed is fixed by a run somebody dispatched since, on the same
/// ref. `prettyref` is the branch, the tag or the pull request (`#3`). One that waits or runs says
/// nothing yet, and the failure before it is being looked at.
///
/// A skipped run (every job's `if:` said no) ran nothing, so it says nothing about the one before
/// it. Nor does a cancelled one, except that somebody stopped what was tried again: it hides the
/// failure of a run the same event started, and of no other.
fn failing(mut runs: Vec<ActionRun>) -> Vec<ActionRun> {
    // Ids are allocated in creation order, so the highest is the latest.
    runs.sort_by_key(|r| std::cmp::Reverse(r.id.get()));
    let (mut seen, mut stopped) = (BTreeSet::new(), BTreeSet::new());
    runs.retain(|r| {
        let key = (r.workflow_id.clone(), r.prettyref.clone());
        let by_event = (key.clone(), r.event.clone());
        match r.run_status() {
            RunStatus::Skipped => false,
            RunStatus::Cancelled => {
                stopped.insert(by_event);
                false
            }
            status => {
                seen.insert(key) && status == RunStatus::Failure && !stopped.contains(&by_event)
            }
        }
    });
    runs
}

/// `-e owner/name`, validated while the command line is parsed, so a typo is never reported as a
/// configuration or authentication problem.
///
/// Checked up front rather than compared loosely later: `-e cli` silently matching nothing is the
/// kind of flag that looks like it worked, and the user then wonders why the repository is still
/// listed.
fn excluded(raw: &str) -> std::result::Result<RepoSlug, Refusal> {
    let spec = raw.trim();
    match spec.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok(RepoSlug::new(owner, name))
        }
        _ => Err(Refusal::new(format!(
            "--exclude wants owner/name, and {:?} is not that",
            forgejo_core::http::redact::typed(spec)
        ))),
    }
}

/// Whether an item from the repository `full_name` is excluded.
///
/// Compared as a whole name, ignoring case as Forgejo does. A prefix match would make
/// `-e noisy/repo` also hide `noisy/repo-two`, which is a different repository. An item with no
/// repository is never excluded.
fn is_excluded(full_name: Option<&str>, excluded: &[RepoSlug]) -> bool {
    full_name.is_some_and(|name| excluded.iter().any(|e| e.is_full_name(name)))
}

fn write_human(board: &Dashboard, term: &Term, out: &mut dyn Write) -> std::io::Result<()> {
    let mut first = true;
    let mut section = |title: &str, name: &str, rows: Option<Vec<Vec<String>>>| {
        // A section with nothing in it is still printed, with a dash. Omitting it would make the
        // layout jump around between runs, and "no review requests" is information.
        if !first {
            writeln!(out)?;
        }
        first = false;
        // In the heading, where a pipe carries it too.
        match &rows {
            Some(rows) if board.cut.contains(&name) => {
                writeln!(out, "{title} (first {}; more with --limit)", rows.len())?;
            }
            _ => writeln!(out, "{title}")?,
        }
        // Why is on stderr. A dash would say that nothing is waiting.
        let Some(rows) = rows else {
            writeln!(out, "  (could not be read)")?;
            return Ok(());
        };
        if rows.is_empty() {
            writeln!(out, "  -")?;
            return Ok(());
        }
        let mut table = Table::new(term);
        for row in rows {
            table.row(row);
        }
        // Indented by two, matching `gh status`, so the section headings stand out on a terminal.
        for line in table.render_to_string().lines() {
            writeln!(out, "  {line}")?;
        }
        std::io::Result::Ok(())
    };
    let issues =
        |items: &Option<Vec<Issue>>| items.as_ref().map(|i| i.iter().map(issue_row).collect());

    section("Assigned Issues", ASSIGNED_ISSUES, issues(&board.assigned_issues))?;
    section("Assigned Pull Requests", ASSIGNED_PULLS, issues(&board.assigned_pulls))?;
    section("Review Requests", REVIEW_REQUESTS, issues(&board.review_requests))?;
    section("Mentions", MENTIONS, issues(&board.mentions))?;
    let threads = board.unread.as_ref().map(|t| t.iter().map(activity_row).collect());
    section("Recent Activity", NOTIFICATIONS, threads)?;
    if let Some(failing) = &board.failing_runs {
        // Not readable is not "none failing".
        let rows =
            failing.readable.then(|| failing.runs.iter().map(|r| run_row(r, term)).collect());
        section(&format!("Failing runs in {}", failing.repository), FAILING_RUNS, rows)?;
    }
    Ok(())
}

/// `owner/repo#42`, the title, and how long ago it moved.
///
/// The repository is part of the *first* column rather than a column of its own because the whole
/// point of this command is that rows come from different repositories, and a reader scanning it
/// needs `owner/repo#42` as one token they can paste into `fjo issue view`.
fn issue_row(issue: &Issue) -> Vec<String> {
    let repo = issue.repository.as_ref().map_or("", |r| r.full_name.as_str());
    vec![
        format!("{repo}#{}", issue.number),
        issue.title.clone(),
        render::ago(issue.updated_at.as_ref(), Blank::Empty),
    ]
}

/// A notification thread. The subject's *type* is shown next to the repository because `issue` and
/// `pull` are what tell a reader which command to reach for next.
fn activity_row(thread: &NotificationThread) -> Vec<String> {
    let repo = thread.repository.as_ref().map_or("", |r| r.full_name.as_str());
    let (kind, title) =
        thread.subject.as_ref().map_or(("", ""), |s| (s.r#type.as_str(), s.title.as_str()));
    vec![
        match (repo.is_empty(), kind.is_empty()) {
            (true, _) => kind.to_owned(),
            (false, true) => repo.to_owned(),
            (false, false) => format!("{repo} ({kind})"),
        },
        title.to_owned(),
        render::ago(thread.updated_at.as_ref(), Blank::Empty),
    ]
}

/// A failing run: its id, how it ended, the workflow file, the ref, its title, and when.
fn run_row(run: &ActionRun, term: &Term) -> Vec<String> {
    vec![
        run.id.to_string(),
        render::state_cell(term, &run.status),
        run.workflow_id.clone(),
        run.prettyref.clone(),
        run.title.clone(),
        render::ago(run.started.as_ref().or(run.created.as_ref()), Blank::Empty),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use super::*;
    use crate::cmd::support::testing as t;

    /// An issue as Forgejo sends it, `"assignees": null` included: the `null` that once broke the
    /// typed decode, kept on purpose so these tests are a regression net for it.
    fn issue_json(full_name: &str, number: i64, title: &str, updated: &str) -> Value {
        let mut issue = json!({
            "id": number,
            "number": number,
            "title": title,
            "state": "open",
            "assignees": null,
            "labels": null,
            "repository": { "id": 1, "full_name": full_name, "name": "r", "owner": "o" },
        });
        // Left out when empty, so a snapshot does not age.
        if !updated.is_empty() {
            issue["updated_at"] = json!(updated);
        }
        issue
    }

    fn issue(full_name: &str, number: i64, updated: &str) -> Issue {
        serde_json::from_value(issue_json(full_name, number, "t", updated)).expect("an issue")
    }

    /// A run as `GET /repos/{o}/{r}/actions/runs` lists it; `prettyref` is `#3` for a pull request.
    fn run_json(id: i64, workflow: &str, prettyref: &str, status: &str) -> Value {
        let event = if prettyref.starts_with('#') { "pull_request" } else { "push" };
        json!({
            "id": id,
            "workflow_id": workflow,
            "event": event,
            "prettyref": prettyref,
            "status": status,
            "title": format!("run {id}"),
        })
    }

    fn run(id: i64, workflow: &str, prettyref: &str, status: &str) -> ActionRun {
        serde_json::from_value(run_json(id, workflow, prettyref, status)).expect("a run")
    }

    const THREAD: &str = r#"{"id":7,"unread":true,"repository":{"id":1,"full_name":"o/r"},"subject":{"title":"Ping","type":"Issue"}}"#;

    /// A server answering each search from its own flags, so a section that asked the wrong
    /// question gets the wrong rows and the snapshot shows it.
    fn server(runs: Canned) -> FakeTransport {
        server_with(move |_| runs.clone())
    }

    /// [`server`], with the runs route answered from the request.
    fn server_with(
        runs: impl Fn(&forgejo_core::http::transport::RecordedCall) -> Canned + Send + Sync + 'static,
    ) -> FakeTransport {
        server_of(runs, t::one_page(&format!("[{THREAD}]")))
    }

    /// [`server_with`], and what the inbox answers.
    fn server_of(
        runs: impl Fn(&forgejo_core::http::transport::RecordedCall) -> Canned + Send + Sync + 'static,
        inbox: Canned,
    ) -> FakeTransport {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", |c| {
            let flag = |k: &str| c.query_param(k) == Some("true");
            let pulls = c.query_param("type") == Some("pulls");
            let rows = match (flag("assigned"), flag("review_requested"), flag("mentioned"), pulls)
            {
                (true, _, _, false) => {
                    vec![issue_json("o/r", 1, "assigned issue", "")]
                }
                (true, _, _, true) => {
                    vec![issue_json("o/r", 2, "assigned pull", "")]
                }
                (_, true, _, _) => vec![issue_json("x/y", 3, "review me", "")],
                (_, _, true, false) => {
                    vec![issue_json("x/y", 4, "mentioned issue", "")]
                }
                (_, _, true, true) => {
                    vec![issue_json("o/r", 5, "mentioned pull", "")]
                }
                (false, false, false, _) => vec![],
            };
            t::one_page(&Value::Array(rows).to_string())
        });
        let fake = t::on(fake, "GET", "/api/v1/notifications", inbox);
        t::on_fn(fake, "GET", "/api/v1/repos/o/r/actions/runs", runs)
    }

    fn runs_answer() -> Canned {
        let runs = json!({
            "total_count": 3,
            "workflow_runs": [
                run_json(12, "ci.yml", "main", "failure"),
                run_json(11, "ci.yml", "main", "success"),
                run_json(10, "lint.yml", "main", "success"),
            ],
        });
        Canned::json(200, runs.to_string())
    }

    fn status(
        argv: &[&str],
        fake: &Arc<FakeTransport>,
        git: fn() -> FakeGit,
    ) -> (Result<()>, String) {
        t::run_captured(argv, Arc::clone(fake), git)
    }

    fn json_of(argv: &[&str], fake: &Arc<FakeTransport>, git: fn() -> FakeGit) -> Value {
        let (result, out) = status(argv, fake, git);
        result.unwrap_or_else(|e| panic!("fjo {}: {e}", argv.join(" ")));
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    /// Bug this prevents: the whole dashboard failing to decode because one issue in it is
    /// unassigned, which is how Forgejo marshals an empty `assignees`.
    #[test]
    fn typed_sections_decode_null_assignees() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--json", "assigned_issues"], &fake, FakeGit::not_a_repo);
        assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
        assert_eq!(board["assigned_issues"][0]["assignees"], json!([]), "{board}");
    }

    /// Mentions come from two searches (issues and pulls); the section is one list, newest
    /// created first (the order each half was cut in), and `--limit` caps the section rather
    /// than each half.
    #[test]
    fn mentions_merge_issues_and_pulls_newest_first_capped() {
        let made = |number: i64, created: &str, updated: &str| -> Issue {
            let mut v = issue_json("a/b", number, "t", updated);
            v["created_at"] = json!(created);
            serde_json::from_value(v).expect("an issue")
        };
        // #1 is the oldest but was updated last: it must not jump ahead of newer ones.
        let issues = vec![
            made(3, "2026-01-05T00:00:00Z", "2026-01-05T00:00:00Z"),
            made(1, "2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z"),
        ];
        let pulls = vec![made(2, "2026-01-03T00:00:00Z", "2026-01-03T00:00:00Z")];
        let merged = merge_mentions(issues, pulls, 2);
        let numbers: Vec<i64> = merged.iter().map(|i| i.number.get()).collect();
        assert_eq!(numbers, [3, 2]);
    }

    /// Bug this prevents: a row with an empty first column, so nobody can tell which repository
    /// (or, with none, what kind of thing) it is about.
    #[test]
    fn rows_name_their_repository_and_subject_kind() {
        let row = issue_row(&issue("them/proj", 42, ""));
        assert_eq!((row[0].as_str(), row[1].as_str()), ("them/proj#42", "t"));
        let thread =
            |v: Value| -> NotificationThread { serde_json::from_value(v).expect("a thread") };
        let row = activity_row(&thread(json!({
            "id": 1,
            "repository": { "id": 1, "full_name": "them/proj" },
            "subject": { "type": "Pull", "title": "needs your review" },
        })));
        assert_eq!((row[0].as_str(), row[1].as_str()), ("them/proj (Pull)", "needs your review"));
        let row = activity_row(&thread(json!({ "id": 2, "subject": { "type": "Issue" } })));
        assert_eq!(row[0], "Issue", "a thread with no repository still names its kind");
    }

    /// "Failing" means what is failing now: a workflow fixed by a later run on the same branch
    /// drops off, and two branches are two separate questions.
    #[test]
    fn failing_runs_keep_only_the_latest_per_workflow_and_ref() {
        let started_by = |event: &str, mut run: ActionRun| {
            run.event = event.to_owned();
            run
        };
        let cases: [(&str, Vec<ActionRun>, Vec<i64>); 13] = [
            (
                "a run by hand fixes a push",
                vec![
                    started_by("workflow_dispatch", run(2, "ci.yml", "main", "success")),
                    started_by("push", run(1, "ci.yml", "main", "failure")),
                ],
                vec![],
            ),
            (
                "fail then pass is fixed",
                vec![run(2, "ci.yml", "main", "success"), run(1, "ci.yml", "main", "failure")],
                vec![],
            ),
            (
                "pass then fail is failing",
                vec![run(1, "ci.yml", "main", "success"), run(2, "ci.yml", "main", "failure")],
                vec![2],
            ),
            (
                "two branches are kept apart",
                vec![
                    run(3, "ci.yml", "a", "failure"),
                    run(2, "ci.yml", "b", "failure"),
                    run(1, "ci.yml", "a", "success"),
                ],
                vec![3, 2],
            ),
            (
                "two workflows on one branch are kept apart",
                vec![run(2, "lint.yml", "main", "failure"), run(1, "ci.yml", "main", "failure")],
                vec![2, 1],
            ),
            (
                "two pull requests are kept apart",
                vec![run(41, "ci.yml", "#2", "success"), run(40, "ci.yml", "#1", "failure")],
                vec![40],
            ),
            (
                "a run somebody cancelled did not fail",
                vec![run(5, "ci.yml", "main", "cancelled")],
                vec![],
            ),
            (
                "a run whose every job was skipped fixed nothing",
                vec![run(2, "ci.yml", "main", "skipped"), run(1, "ci.yml", "main", "failure")],
                vec![1],
            ),
            (
                "nor does it break what passed",
                vec![run(2, "ci.yml", "main", "skipped"), run(1, "ci.yml", "main", "success")],
                vec![],
            ),
            (
                "the run tried again was stopped",
                vec![run(2, "ci.yml", "main", "cancelled"), run(1, "ci.yml", "main", "failure")],
                vec![],
            ),
            (
                "a run by hand that was stopped does not fix a push",
                vec![
                    started_by("workflow_dispatch", run(2, "ci.yml", "main", "cancelled")),
                    run(1, "ci.yml", "main", "failure"),
                ],
                vec![1],
            ),
            (
                "a stopped run brings back no failure that was fixed",
                vec![
                    started_by("workflow_dispatch", run(3, "ci.yml", "main", "cancelled")),
                    run(2, "ci.yml", "main", "success"),
                    run(1, "ci.yml", "main", "failure"),
                ],
                vec![],
            ),
            (
                "one that is running again is not failing now",
                vec![run(7, "ci.yml", "main", "running"), run(6, "ci.yml", "main", "failure")],
                vec![],
            ),
        ];
        for (name, runs, want) in cases {
            let got: Vec<i64> = failing(runs).iter().map(|r| r.id.get()).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    /// Outside a repository there is no runs section, and no request for one: `fjo status` works
    /// in `/tmp`.
    #[test]
    fn no_repository_means_no_failing_runs_key() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());

        let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
        assert_eq!(board["failing_runs"]["readable"], true, "{board}");
        let ids: Vec<&Value> =
            board["failing_runs"]["runs"].as_array().unwrap().iter().map(|r| &r["id"]).collect();
        assert_eq!(ids, [&json!(12)], "{board}");
    }

    /// Bug this prevents: the section gone without a word in a checkout with two equal remotes, or
    /// for a `-R` that cannot be used. Silence is for where there is no repository.
    #[test]
    fn runs_left_out_for_want_of_a_choice_are_named() {
        fn two_forks() -> FakeGit {
            FakeGit::repo()
                .with_branch("main")
                .with_remote("fork", "https://forge.test/me/r.git")
                .with_remote("mirror", "https://forge.test/them/r.git")
        }
        fn elsewhere() -> FakeGit {
            FakeGit::repo().with_branch("main").with_remote("origin", "https://other.test/o/r.git")
        }
        let said = |argv: &[&str], git: fn() -> FakeGit| {
            let fake = Arc::new(server(runs_answer()));
            let (result, said) = t::run_said(argv, fake, git);
            result.unwrap();
            said
        };
        let ambiguous = said(&["status"], two_forks);
        assert!(ambiguous.contains("fork is me/r, mirror is them/r"), "{ambiguous}");
        assert!(ambiguous.contains("`fjo repo set-default"), "{ambiguous}");
        assert!(ambiguous.contains("-R"), "{ambiguous}");
        t::assert_pasteable(&ambiguous);
        for (argv, git) in [
            (&["status"][..], FakeGit::not_a_repo as fn() -> FakeGit),
            (&["status"], FakeGit::repo),
            (&["status"], elsewhere),
            (&["status", "--host", "forge.test"], elsewhere),
            (&["status", "--no-runs"], two_forks),
            (&["status", "-R", "o/r"], two_forks),
        ] {
            assert_eq!(said(argv, git), "", "{argv:?}");
        }
        let elsewhere = said(&["status", "-R", "other.test/o/r"], FakeGit::not_a_repo);
        assert!(elsewhere.contains("failing runs left out: "), "{elsewhere}");
    }

    /// `--org` narrows the dashboard to one owner, and a checkout of another owner's repository
    /// is not part of it.
    #[test]
    fn org_leaves_out_the_runs_of_another_owner() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--org", "someone-else", "--jq", "."], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
        let board = json_of(&["status", "--org", "O", "--jq", "."], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
    }

    /// The activity section asks for unread threads only (Forgejo's default adds pinned ones), and
    /// `--org` narrows it, which the route cannot do itself.
    #[test]
    fn activity_is_unread_only_and_narrowed_by_org() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"].as_array().map(Vec::len), Some(1), "{board}");
        let calls = t::calls(&fake, "GET", "/api/v1/notifications");
        assert!(calls.iter().all(|c| c.query.contains("status-types=unread")), "{calls:?}");
        let board =
            json_of(&["status", "--org", "elsewhere", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"], json!([]), "{board}");
        let board = json_of(&["status", "--org", "O", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"].as_array().map(Vec::len), Some(1), "{board}");
    }

    #[test]
    fn no_runs_skips_the_runs_request() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--no-runs", "--jq", "."], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
    }

    /// Bug this prevents: `--json review_requests` still reading the runs (and printing a note
    /// about them) for a section the selection leaves out.
    #[test]
    fn a_selection_without_failing_runs_skips_the_runs_request() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--json", "review_requests"], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
        let board = json_of(&["status", "--json", "failing_runs"], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
    }

    /// Bug this prevents: a repository with Actions turned off, or a token that may not see them,
    /// making the whole dashboard fail.
    #[test]
    fn runs_that_are_not_there_to_read_are_a_note_not_an_error() {
        let scope = r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#;
        for (code, body) in [(403, r#"{"message":"nope"}"#), (404, "{}"), (403, scope)] {
            let fake = Arc::new(server(Canned::json(code, body)));
            let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
            // Present and marked, so a script does not read "not readable" as "none failing" or
            // as "no repository was looked at".
            assert_eq!(
                board["failing_runs"],
                json!({"repository": "o/r", "readable": false, "runs": []}),
                "{code}: {board}"
            );
            assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
        }
    }

    /// Bug this prevents: one section that cannot be read (here a token without the notification
    /// scope) hiding all the others, or reading as nothing waiting. It is `null`, or says so in
    /// the human view, the rest is printed, and the command ends with that failure.
    #[test]
    fn a_section_that_fails_hides_no_other_and_never_reads_as_empty() {
        let scope = r#"{"message":"token does not have at least one of required scope(s): [read:notification]"}"#;
        let without_inbox = || Arc::new(server_of(|_| runs_answer(), Canned::json(403, scope)));
        let run = |argv: &[&str], code: i32| {
            let (result, out) = status(argv, &without_inbox(), t::checkout);
            assert_eq!(result.map_or_else(|e| e.exit_code(), |()| 0), code, "{argv:?}: {out}");
            out
        };
        let board: Value = serde_json::from_str(&run(&["status", "--jq", "."], 4)).unwrap();
        assert_eq!(board["activity"], Value::Null, "{board}");
        assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
        assert_eq!(board["failing_runs"]["runs"][0]["id"], 12, "{board}");

        let (_, said) = t::run_said(&["status"], without_inbox(), t::checkout);
        assert!(said.starts_with("could not read notifications: "), "{said}");
        assert!(said.contains("required scope"), "{said}");

        let human = run(&["status"], 4);
        assert!(human.contains("Recent Activity\n  (could not be read)\n"), "{human}");
        assert!(human.contains("assigned issue"), "{human}");
        // A filter that trips over the `null` does not take the failure's place.
        assert_eq!(run(&["status", "--jq", ".activity[].id"], 4), "");
        // Nor is there anything to fail when the section was not asked for, or to print when
        // nothing else was.
        run(&["status", "--json", "mentions,failing_runs"], 0);
        assert_eq!(run(&["status", "--json", "activity"], 4), "");
    }

    /// Runs that fail as any request can (a 500) are the section's failure, not "not for you".
    #[test]
    fn a_runs_route_that_fails_is_a_failure() {
        let fake = Arc::new(server(Canned::json(500, r#"{"message":"boom"}"#)));
        let (result, out) = status(&["status", "--jq", "."], &fake, t::checkout);
        assert_eq!(result.expect_err("a failed section").exit_code(), 7);
        let board: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(board["failing_runs"]["readable"], false, "{board}");
        assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
    }

    /// One missing scope takes four sections with it, and is one thing to say.
    #[test]
    fn failures_with_one_reason_are_one_line() {
        let down =
            |status| Error::new(ErrorKind::ServerError { status, server_message: "x".into() });
        let failures = Failures(vec![
            ("assigned issues", down(502)),
            ("notifications", down(500)),
            ("mentions", down(502)),
        ]);
        let lines = failures.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("could not read assigned issues, mentions: "), "{lines:?}");
        assert_eq!(failures.into_result().unwrap_err().exit_code(), 7);
    }

    /// Mentions are read in two halves. Bug this prevents: one that failed leaving the other to
    /// pass for all of them.
    #[test]
    fn half_of_the_mentions_is_not_the_mentions() {
        for failing in ["issues", "pulls"] {
            let settings = Canned::json(200, r#"{"max_response_items":50}"#);
            let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
            let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", move |c| {
                if c.query_param("mentioned") == Some("true")
                    && c.query_param("type") == Some(failing)
                {
                    return Canned::json(500, r#"{"message":"boom"}"#);
                }
                t::one_page(&json!([issue_json("o/r", 1, "found", "")]).to_string())
            });
            let fake = Arc::new(t::on(fake, "GET", "/api/v1/notifications", t::one_page("[]")));
            let argv = ["status", "--jq", "."];
            let t::Said { result, out, err: said } = t::run_both(&argv, &fake, FakeGit::not_a_repo);
            assert_eq!(result.expect_err(failing).exit_code(), 7);
            let board: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(board["mentions"], Value::Null, "{failing}: {board}");
            assert_eq!(board["assigned_issues"][0]["number"], 1, "{failing}: {board}");
            assert!(said.starts_with("could not read mentions: "), "{failing}: {said}");
            let (_, human) = status(&["status"], &fake, FakeGit::not_a_repo);
            assert!(human.contains("Mentions\n  (could not be read)\n"), "{failing}: {human}");
        }
    }

    /// Bug this prevents: a section cut to `--limit` reading as all there is. Each says so in its
    /// heading, and stderr names them; one that just fits does not.
    #[test]
    fn a_section_that_was_cut_says_so() {
        for mentioned in [(1, 1), (2, 0), (0, 2)] {
            cut_sections_say_so(mentioned);
        }
    }

    fn cut_sections_say_so(mentioned: (i64, i64)) {
        let settings = Canned::json(200, r#"{"max_response_items":50}"#);
        let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
        // Two of everything; the mentions are two of one kind, or one of each.
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", move |c| {
            let count = match (c.query_param("mentioned"), c.query_param("type")) {
                (Some("true"), Some("issues")) => mentioned.0,
                (Some("true"), _) => mentioned.1,
                _ => 2,
            };
            let rows: Vec<Value> = (1..=count).map(|n| issue_json("o/r", n, "t", "")).collect();
            t::one_page(&Value::Array(rows).to_string())
        });
        let threads = t::one_page(&json!([{"id": 1}, {"id": 2}]).to_string());
        let fake = t::on(fake, "GET", "/api/v1/notifications", threads);
        let runs = json!({"total_count": 2, "workflow_runs": [
            run_json(2, "a.yml", "main", "failure"), run_json(1, "b.yml", "main", "failure"),
        ]});
        let runs = Canned::json(200, runs.to_string());
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs", runs));
        let run = |limit: &str| {
            crate::runtime::testing::draw_for(Term::tty(100));
            let argv = ["status", "--limit", limit];
            let t::Said { result, out, err: said } = t::run_both(&argv, &fake, t::checkout);
            result.unwrap();
            (out, said)
        };
        let (out, said) = run("1");
        for heading in [
            "Assigned Issues",
            "Assigned Pull Requests",
            "Review Requests",
            "Mentions",
            "Recent Activity",
            "Failing runs in o/r",
        ] {
            assert!(out.contains(&format!("{heading} (first 1; more with --limit)\n")), "{out}");
        }
        assert!(
            said.contains(
                "showing the first 1 of each of assigned issues, assigned pull requests, review \
                 requests, mentions, notifications, failing runs; raise --limit"
            ),
            "{said}"
        );
        let (out, said) = run("2");
        assert!(!out.contains("more with --limit"), "{out}");
        assert_eq!(said, "");
    }

    /// Bug this prevents: one request that is never answered holding up every other section.
    #[test]
    fn every_request_has_a_time_limit() {
        let fake = Arc::new(server(runs_answer()));
        json_of(&["status", "--jq", "."], &fake, t::checkout);
        for call in fake.calls() {
            assert!(call.timeout.is_some(), "{}", call.path);
        }
    }

    /// Each section `--json` leaves out costs no request.
    #[test]
    fn only_the_selected_sections_are_asked_for() {
        let asked = |field: &str| {
            let fake = Arc::new(server(runs_answer()));
            json_of(&["status", "--json", field], &fake, t::checkout);
            let count = |path| {
                let first = |c: &&_| {
                    let c: &forgejo_core::http::transport::RecordedCall = c;
                    c.query_param("page").is_none_or(|p| p == "1")
                };
                t::calls(&fake, "GET", path).iter().filter(first).count()
            };
            [
                count("/api/v1/repos/issues/search"),
                count("/api/v1/notifications"),
                count("/api/v1/repos/o/r/actions/runs"),
            ]
        };
        assert_eq!(asked("assigned_issues"), [1, 0, 0]);
        assert_eq!(asked("mentions"), [2, 0, 0]);
        assert_eq!(asked("activity"), [0, 1, 0]);
        assert_eq!(asked("failing_runs"), [0, 0, 1]);
        // With nothing to ask, the document still says so.
        let fake = Arc::new(server(runs_answer()));
        let argv = ["status", "--no-runs", "--json", "failing_runs"];
        assert_eq!(json_of(&argv, &fake, t::checkout), json!({"failing_runs": null}));
    }

    /// Exclusion has to reach *every* section. Filtering only the issue list would leave the
    /// excluded repository's pull requests, mentions, notifications and runs on screen, which
    /// reads as the flag half-working.
    #[test]
    fn exclusion_covers_every_section() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", ".", "-e", "o/r", "-e", "X/Y"], &fake, t::checkout);
        for key in
            ["assigned_issues", "assigned_pull_requests", "review_requests", "mentions", "activity"]
        {
            assert_eq!(board[key], json!([]), "{key}: {board}");
        }
        assert!(board.get("failing_runs").is_none(), "{board}");
        // Not read and dropped: never read.
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
    }

    /// Bug this prevents: the excluded repository's items filling `--limit` and then being
    /// dropped, so a section showed nothing though other repositories had items for it.
    #[test]
    fn exclusion_comes_before_the_limit() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        // Every search answers the excluded repository's item first.
        let rows = json!([issue_json("o/r", 1, "excluded", ""), issue_json("x/y", 9, "kept", "")]);
        let fake =
            t::on(fake, "GET", "/api/v1/repos/issues/search", t::one_page(&rows.to_string()));
        let threads = json!([
            {"id": 1, "unread": true, "repository": {"id": 1, "full_name": "o/r"}},
            {"id": 9, "unread": true, "repository": {"id": 2, "full_name": "x/y"}},
        ]);
        let fake = Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/notifications",
            t::one_page(&threads.to_string()),
        ));
        let argv = ["status", "--jq", ".", "-e", "o/r", "--limit", "1", "--no-runs"];
        let board = json_of(&argv, &fake, FakeGit::not_a_repo);
        for key in ["assigned_issues", "assigned_pull_requests", "review_requests", "mentions"] {
            let numbers: Vec<&Value> =
                board[key].as_array().unwrap().iter().map(|i| &i["number"]).collect();
            assert_eq!(numbers, [&json!(9)], "{key}: {board}");
        }
        assert_eq!(board["activity"][0]["id"], 9, "{board}");
    }

    /// Bug this prevents: the runs read as one page of 50, which an instance whose
    /// `max_response_items` is smaller cuts short without saying so, hiding a failing workflow
    /// whose latest run is further down.
    #[test]
    fn failing_runs_read_fifty_runs_whatever_the_page_size() {
        // 60 runs, newest first, in pages of 20 whatever was asked for. Only `deep.yml`'s
        // (the 45th) and `old.yml`'s (the 55th, past the 50 read) runs failed.
        let all: Vec<Value> = (1..=60)
            .rev()
            .map(|id| match 61 - id {
                45 => run_json(id, "deep.yml", "main", "failure"),
                55 => run_json(id, "old.yml", "main", "failure"),
                _ => run_json(id, "ci.yml", "main", "success"),
            })
            .collect();
        let fake = Arc::new(server_with(move |c| {
            let page: usize = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let rows: Vec<Value> = all.iter().skip((page - 1) * 20).take(20).cloned().collect();
            Canned::json(200, json!({"total_count": 60, "workflow_runs": rows}).to_string())
        }));
        let board = json_of(&["status", "--json", "failing_runs"], &fake, t::checkout);
        let paths: Vec<&Value> = board["failing_runs"]["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["workflow_id"])
            .collect();
        assert_eq!(paths, [&json!("deep.yml")], "{board}");
        // Three pages hold the 50; the fourth is never read.
        assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").len(), 3);
    }

    /// `--json` used to hand back the API's raw objects. Typed, every key a script could have
    /// read is still there: the old sections, and every field of an item the API sent.
    #[test]
    fn json_keys_are_a_superset_of_the_old_ones() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        let keys: Vec<&str> = board.as_object().unwrap().keys().map(String::as_str).collect();
        for old in ["assigned_issues", "assigned_pull_requests", "review_requests", "activity"] {
            assert!(keys.contains(&old), "{old} is gone: {keys:?}");
        }
        let sent = issue_json("o/r", 1, "assigned issue", "");
        let typed = &board["assigned_issues"][0];
        for key in sent.as_object().unwrap().keys() {
            assert!(typed.get(key).is_some(), "the issue lost {key}: {typed}");
        }
        let sent: Value = serde_json::from_str(THREAD).unwrap();
        let typed = &board["activity"][0];
        for key in sent.as_object().unwrap().keys() {
            assert!(typed.get(key).is_some(), "the thread lost {key}: {typed}");
        }
        // The declared field table and the document agree, so `--json mentions` is accepted.
        let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
        let mut keys: Vec<&str> = board.as_object().unwrap().keys().map(String::as_str).collect();
        let mut declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        keys.sort_unstable();
        declared.sort_unstable();
        assert_eq!(keys, declared);
    }

    /// Bug this prevents: an unreadable runs section counted as "none failing", so a dashboard
    /// with nothing else in it printed the all-clear.
    #[test]
    fn unreadable_runs_are_not_an_all_clear() {
        let slug = RepoSlug::new("o", "r");
        let mut board = nothing_waiting();
        assert!(board.is_empty());
        board.failing_runs = Some(FailingRuns::unreadable(&slug));
        assert!(!board.is_empty());
        board.failing_runs = Some(FailingRuns { repository: slug, readable: true, runs: vec![] });
        assert!(board.is_empty());
        // Nor is a section that was not read.
        board.mentions = None;
        assert!(!board.is_empty());
    }

    /// Every section read, and nothing in it.
    fn nothing_waiting() -> Dashboard {
        Dashboard {
            assigned_issues: Some(vec![]),
            assigned_pulls: Some(vec![]),
            review_requests: Some(vec![]),
            mentions: Some(vec![]),
            unread: Some(vec![]),
            failing_runs: None,
            cut: Vec::new(),
        }
    }

    /// Bug this prevents: `-e cli` (an owner with no repository name) matching nothing while
    /// looking like it worked, so the user keeps seeing rows they thought they had excluded.
    #[test]
    fn exclude_insists_on_owner_slash_name() {
        assert_eq!(excluded(" a/b ").unwrap(), RepoSlug::new("a", "b"));
        for bad in ["a", "a/", "/b", "a/b/c", ""] {
            assert!(excluded(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn exclusion_matches_the_full_name_and_nothing_else() {
        let excluded = [RepoSlug::new("noisy", "repo")];
        assert!(is_excluded(Some("noisy/repo"), &excluded));
        // A prefix must not match: `noisy/repo-two` is a different repository.
        assert!(!is_excluded(Some("noisy/repo-two"), &excluded));
        assert!(!is_excluded(Some("other/repo"), &excluded));
        // Forgejo ignores case in owner and repository names, so `-e noisy/repo` is `Noisy/Repo`.
        assert!(is_excluded(Some("Noisy/REPO"), &excluded));
        // An item with no repository at all is never excluded, rather than always excluded.
        assert!(!is_excluded(None, &excluded));
    }

    /// An empty section is still printed. Otherwise the layout moves between runs and the reader
    /// cannot tell "no review requests" from "the review-request call failed".
    #[test]
    fn empty_sections_are_shown_as_a_dash() {
        let mut buf = Vec::new();
        write_human(&nothing_waiting(), &Term::tty(100), &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        for heading in [
            "Assigned Issues",
            "Assigned Pull Requests",
            "Review Requests",
            "Mentions",
            "Recent Activity",
        ] {
            assert!(text.contains(heading), "{heading} missing from:\n{text}");
        }
        assert!(!text.contains("Failing runs"), "{text}");
        assert_eq!(text.matches("  -").count(), 5, "{text}");
    }

    /// The whole board, human and machine, in and out of a repository.
    #[test]
    fn status_output_contract() {
        let fake = Arc::new(server(runs_answer()));
        let runs: [&[&str]; 4] = [
            &["status"],
            &["status", "--json", "mentions", "--jq", ".mentions[].title"],
            &["status", "--json"],
            &["status", "--no-runs"],
        ];
        let mut report = t::output_report(&runs, &fake, t::checkout);
        report.push_str(&t::output_report(&[&["status"]], &fake, FakeGit::not_a_repo));
        insta::assert_snapshot!(report);
    }
}
