//! `fjo stopwatch` — the live timer.
//!
//! `tea` does not expose this at all, and neither does `gh`, because GitHub has no equivalent
//! feature. It is one of the clearer arguments for a Forgejo-native CLI: the timer is already in
//! the web UI, and until now the only way to start one from a terminal was a hand-written
//! `curl`.
//!
//! # The one invariant everything here is shaped around
//!
//! **One stopwatch per user, instance-wide.** Not one per repository, not one per issue — one.
//! `GET /user/stopwatches` returns a list because that is the shape REST wanted, but it holds at
//! most one element. Every design decision below follows from that:
//!
//! * `stop`, `cancel`, and `status` take **no arguments** and need **no repository**. The server
//!   already knows which issue is being timed, so asking the user to repeat it — or to be inside
//!   the right checkout — would be pure ceremony. `fjo stopwatch stop` works from a home
//!   directory, which is where you are when you remember you left one running.
//! * `start` on a second issue cannot silently work. Forgejo would refuse, or (worse, depending
//!   on version) move the timer. So `start` reads the running stopwatch first and, if there is
//!   one, **names the issue it is on** and the two ways out. An error that says "conflict"
//!   without saying *what* conflicts is the failure mode this exists to avoid.
//!
//! # Stopping is not cancelling
//!
//! `stop` converts the elapsed time into a tracked-time entry (see [`crate::cmd::times`]).
//! `cancel` throws it away. The API spells the second one `DELETE …/stopwatch/delete`, which
//! reads like a cleanup rather than a data loss, so both commands report how much time was at
//! stake before acting on it.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::StopWatch;
use futures::StreamExt;

use crate::args::{YesArg, duration};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Reach, Shown};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

const STOPWATCH_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_STOP_WATCH);

const LONG_ABOUT: &str = "\
Time work on an issue. Only one timer can run per user on a server.

`stop` saves the elapsed time as a tracked-time entry; `cancel` discards it.
Running timers are not included in tracked-time totals.
`stop`, `cancel`, and `status` work outside a checkout.

  fjo stopwatch start 42   # begin timing issue #42 of this repository
  fjo stopwatch status     # what is running, and for how long
  fjo stopwatch stop       # stop it and record the elapsed time
  fjo stopwatch cancel     # stop it and discard the elapsed time";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "Start timing an issue")]
    Start(StartArgs),
    #[command(about = "Stop the timer and record the elapsed time")]
    Stop(StopArgs),
    #[command(about = "Stop the timer and discard the elapsed time")]
    Cancel(CancelArgs),
    /// What is being timed, and for how long
    Status,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Start timing an issue.

If another timer is running, stop or cancel it first.")]
pub struct StartArgs {
    /// Issue number, as you see it: 42 or #42
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Stop the timer and save the elapsed time.

No issue argument or checkout is required.")]
pub struct StopArgs {
    /// Placeholder so `--json` has a document; see the group help
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, hide = true, value_name = "ISSUE")]
    pub issue: Option<IssueIndex>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Stop the timer and discard the elapsed time. This cannot be undone.

Use `fjo stopwatch stop` to save the time instead.")]
pub struct CancelArgs {
    /// Placeholder so an explicit issue can still be named
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, hide = true, value_name = "ISSUE")]
    pub issue: Option<IssueIndex>,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            // `start` re-reads the timer it created, and `stop` reports the timer as it stood
            // when it was stopped, so all three answer with a StopWatch document.
            Self::Start(_) | Self::Stop(_) | Self::Cancel(_) | Self::Status => STOPWATCH_FIELDS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::Start(a) => start(rt, &api, globals, a, emit).await,
            Cmd::Stop(a) => stop(rt, &api, globals, a, emit).await,
            Cmd::Cancel(a) => cancel(rt, &api, globals, a, emit).await,
            Cmd::Status => status(&api, Reach::of(globals), emit).await,
        }
    })
}

// ------------------------------------------------------------------------------------- start

async fn start(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &StartArgs,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();

    // Read before writing. The server would refuse anyway, but its refusal does not say which
    // issue is holding the timer, and that is the only fact the user needs.
    if let Some(running) = running(api).await? {
        if is_same(&running, &slug, args.issue) {
            support::note(
                rt.term(),
                &format!("Already timing {} ({})", label(&running), elapsed(&running)),
            );
            return report(emit, &running);
        }
        return Err(already_running(Reach::of(globals), &running));
    }

    api.issue()
        .start_stop_watch(&slug.owner, &slug.name, args.issue.get())
        .await
        .map_err(|e| explain(e, &slug))?;
    support::note(rt.term(), &format!("Timing {slug}#{}", args.issue));

    // Only re-read when someone is going to look at the document; the note above is the whole
    // answer for a human, and a second round trip for it would be waste.
    if emit.machine()
        && let Some(started) = running(api).await?
    {
        return report(emit, &started);
    }
    Ok(())
}

/// The refusal, naming the issue that is already being timed.
///
/// **A `Usage` error, not a `Conflict`.** `Conflict` is the taxonomy's word for a 409 *the server
/// sent*, and its message field is literally `server_message`: putting our own text there would
/// print "the server refused this as conflicting with the current state (HTTP 409)" as the
/// headline for a refusal the server was never asked about. Naming the issue matters more than
/// the exit code here, and `Usage` is the only variant whose message reaches the headline.
///
/// The taxonomy has no variant for "the instance's state makes this impossible, and here is what
/// to do about it"; one would be worth adding.
fn already_running(reach: Reach<'_>, running: &StopWatch) -> Error {
    let on = |words: &str| reach.command(words);
    usage(format!(
        "a stopwatch is already running on {} ({} so far), and Forgejo allows only one at a \
         time. Stop it and record the time with `{}`, or discard it with `{}`.",
        label(running),
        elapsed(running),
        on("stopwatch stop"),
        on("stopwatch cancel"),
    ))
}

// -------------------------------------------------------------------------------- stop/cancel

async fn stop(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &StopArgs,
    emit: &mut Emit,
) -> Result<()> {
    let target = target(rt, api, globals, args.issue).await?;
    api.issue()
        .stop_stop_watch(&target.slug.owner, &target.slug.name, target.issue.get())
        .await
        .map_err(|e| explain(e, &target.slug))?;

    match &target.watch {
        // The stopwatch is gone by the time the call returns, so the elapsed time has to come
        // from the read that preceded it — which is also why `stop` is worth a porcelain
        // command: the API's 204 tells you nothing about what was recorded.
        Some(w) => {
            support::note(
                rt.term(),
                &format!(
                    "Stopped {} and recorded {}. View with `{}`.",
                    label(w),
                    elapsed(w),
                    Reach::of(globals)
                        .command("times list")
                        .operand(&w.issue_index.to_string())
                        .with_repo(&RepoSlug::new(&w.repo_owner_name, &w.repo_name))
                ),
            );
            report(emit, w)
        }
        None => {
            support::note(rt.term(), &format!("Stopped the timer on {}", target.describe()));
            Ok(())
        }
    }
}

async fn cancel(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &CancelArgs,
    emit: &mut Emit,
) -> Result<()> {
    let target = target(rt, api, globals, args.issue).await?;
    let question = match &target.watch {
        Some(w) => format!("Discard {} of untimed work on {}?", elapsed(w), label(w)),
        None => format!("Discard the running timer on {}?", target.describe()),
    };
    support::confirm(args.yes, support::Action::Question(&question))?;

    api.issue()
        .delete_stop_watch(&target.slug.owner, &target.slug.name, target.issue.get())
        .await
        .map_err(|e| explain(e, &target.slug))?;
    match &target.watch {
        Some(w) => {
            support::note(
                rt.term(),
                &format!("Discarded {} on {}. No time recorded.", elapsed(w), label(w)),
            );
            report(emit, w)
        }
        None => {
            support::note(rt.term(), &format!("Discarded the timer on {}", target.describe()));
            Ok(())
        }
    }
}

// ------------------------------------------------------------------------------------ status

async fn status(api: &Api, reach: Reach<'_>, emit: &mut Emit) -> Result<()> {
    let Some(w) = running(api).await? else {
        // Nothing running is not an error — the same rule as an empty list, and printed as one:
        // `[]` for a machine, a note for a human. A shell script asking "am I timing anything?"
        // should read the output, not the exit code.
        let none = Shown::counted("timers").when_empty(format!(
            "No timer running. `{}` starts one.",
            reach.typed("stopwatch start ISSUE")
        ));
        return emit.list::<StopWatch>(&[], none, |_| {});
    };
    emit.one_text(&w, |term| render_status(term, reach, &w))
}

/// The `status` view.
///
/// Two shapes, as the output contract requires. Piped it is one TAB-separated line whose second
/// field is the elapsed **seconds** rather than `1h25m`, because a script wants to compare it
/// (`[ "$(fjo stopwatch status | cut -f2)" -gt 3600 ]`) and cannot compare a Go duration.
pub(crate) fn render_status(term: &Term, reach: Reach<'_>, w: &StopWatch) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail, and threading a `Result`
    // through a pure renderer would add an error path that has no reachable case.
    use std::fmt::Write as _;
    let mut o = String::new();
    if term.tty {
        let _ = writeln!(o, "{}  {}", label(w), support::render::dash(&w.issue_title));
        let _ = writeln!(o, "elapsed  {}", elapsed(w));
        let _ = writeln!(o, "started  {}", support::render::when(w.created));
        let stop = reach.command("stopwatch stop");
        let _ = writeln!(o, "\nNot yet recorded. Save with `{stop}`.");
    } else {
        let _ = writeln!(o, "{}\t{}\t{}", label(w), w.seconds, w.issue_title);
    }
    o
}

// ------------------------------------------------------------------------------------ shared

/// The running stopwatch, if there is one.
///
/// `/user/stopwatches` is paginated in the specification and holds at most one item in practice,
/// so this takes the first and does not walk further.
async fn running(api: &Api) -> Result<Option<StopWatch>> {
    let query = forgejo_client::query::UserGetStopWatchesQuery::default();
    let mut stream = api.user().get_stop_watches(&query).take(1);
    match stream.next().await {
        Some(item) => Ok(Some(item?)),
        None => Ok(None),
    }
}

/// What `stop`/`cancel` should act on.
struct Target {
    slug: RepoSlug,
    issue: IssueIndex,
    /// The stopwatch as it stood before we acted, so the report can say how long it ran.
    watch: Option<StopWatch>,
}

impl Target {
    fn describe(&self) -> String {
        format!("{}#{}", self.slug, self.issue)
    }
}

/// `stop` or `cancel` with nothing running, naming how to start one here: in the repository
/// typed with `-R`, as this caller.
fn nothing_running(reach: Reach<'_>) -> Error {
    support::usage(format!(
        "no stopwatch is running. Start one with `{}`.",
        reach.typed("stopwatch start ISSUE")
    ))
}

/// Resolve what to stop: the running stopwatch, or an explicitly named issue.
///
/// The running stopwatch is preferred *and* supplies the repository, which is what makes
/// `fjo stopwatch stop` work outside a checkout. Repository resolution is only attempted when
/// an issue was named explicitly, so the common case never shells out to `git`.
async fn target(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    explicit: Option<IssueIndex>,
) -> Result<Target> {
    let watch = running(api).await?;
    match (explicit, watch) {
        (None, Some(w)) => Ok(Target {
            slug: RepoSlug::new(w.repo_owner_name.clone(), w.repo_name.clone()),
            issue: IssueIndex::new(w.issue_index),
            watch: Some(w),
        }),
        (None, None) => Err(nothing_running(Reach::of(globals))),
        (Some(index), w) => {
            let slug = rt.repo(globals)?.slug.clone();
            let watch = w.filter(|w| is_same(w, &slug, index));
            Ok(Target { slug, issue: index, watch })
        }
    }
}

fn is_same(w: &StopWatch, slug: &RepoSlug, index: IssueIndex) -> bool {
    w.issue_index == index.get()
        && slug.same_repo(&RepoSlug::new(w.repo_owner_name.as_str(), w.repo_name.as_str()))
}

/// `owner/repo#42`.
fn label(w: &StopWatch) -> String {
    format!("{}/{}#{}", w.repo_owner_name, w.repo_name, w.issue_index)
}

/// How long it has run.
///
/// From `seconds`, not from the `duration` string: `duration` is Go's `Duration::String`, which
/// renders 5100 seconds as `1h25m0s`, and the trailing `0s` is noise in a status line. The
/// numeric field is also the one a total can be computed from.
fn elapsed(w: &StopWatch) -> String {
    duration::format(w.seconds)
}

/// Emit the stopwatch document when machine output was asked for; a human already has the note.
fn report(emit: &mut Emit, w: &StopWatch) -> Result<()> {
    if emit.machine() { emit.json(w) } else { Ok(()) }
}

/// A 404 from a stopwatch endpoint is usually time tracking being switched off, not a missing
/// issue. Reuses `times`' explanation so both groups say the same thing.
fn explain(e: Error, slug: &RepoSlug) -> Error {
    crate::cmd::times::explain_not_found(e, slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    const RUNNING: &str = r#"[{"issue_index":42,"issue_title":"Make it faster",
      "repo_name":"proj","repo_owner_name":"them","seconds":5100,"duration":"1h25m0s",
      "created":null}]"#;

    fn watch(owner: &str, repo: &str, index: i64, seconds: i64) -> StopWatch {
        StopWatch {
            repo_owner_name: owner.to_owned(),
            repo_name: repo.to_owned(),
            issue_index: index,
            issue_title: "Make the thing faster".to_owned(),
            seconds,
            duration: "1h25m0s".to_owned(),
            created: None,
        }
    }

    /// Bug this prevents: the start hint without the `-R` typed, so an issue number pasted
    /// with it named an issue of whatever repository the shell was in.
    #[test]
    fn nothing_running_names_the_typed_repository() {
        let globals = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
        let said = nothing_running(Reach::of(&globals)).to_string();
        assert!(said.contains("`fjo stopwatch start ISSUE -R o/r`"), "{said}");
    }

    /// Bug this prevents — and the one the task singles out: `start` on a second issue failing
    /// with a bare "conflict", leaving the user to hunt for which issue is holding the timer.
    /// The message must name it, and must name both ways out.
    #[test]
    fn starting_a_second_timer_names_the_issue_already_being_timed() {
        let globals = GlobalOpts {
            host: Some("forge.test".into()),
            login: Some("ops".into()),
            sudo: Some("bob".into()),
            ..GlobalOpts::default()
        };
        let e = already_running(Reach::of(&globals), &watch("them", "proj", 42, 5_100));
        let msg = e.to_string();
        assert!(msg.contains("them/proj#42"), "{msg}");
        assert!(msg.contains("1h 25m"), "the elapsed time is part of the decision: {msg}");
        // Pasted anywhere, they reach the instance the timer runs on, as the user whose timer
        // it is: a stopwatch is per user.
        assert!(
            msg.contains("`fjo stopwatch stop --host forge.test --login ops --sudo bob`"),
            "{msg}"
        );
        assert!(
            msg.contains("`fjo stopwatch cancel --host forge.test --login ops --sudo bob`"),
            "{msg}"
        );
        // A usage error, so the message itself is the headline; see `already_running`.
        assert_eq!(e.exit_code(), 2);
    }

    /// Bug this prevents: comparing only the issue index, so a stopwatch running on `#42` of
    /// another repository looks like the one you asked to start — and `start` reports "already
    /// timing" while nothing is being timed here.
    #[test]
    fn a_running_timer_is_matched_on_the_repository_as_well_as_the_number() {
        let w = watch("them", "proj", 42, 60);
        assert!(is_same(&w, &RepoSlug::new("them", "proj"), IssueIndex::new(42)));
        assert!(!is_same(&w, &RepoSlug::new("them", "other"), IssueIndex::new(42)));
        assert!(!is_same(&w, &RepoSlug::new("someone", "proj"), IssueIndex::new(42)));
        assert!(!is_same(&w, &RepoSlug::new("them", "proj"), IssueIndex::new(43)));
        // Forgejo owner and repository names are case-insensitive, and `-R Them/Proj` is a
        // thing people type.
        assert!(is_same(&w, &RepoSlug::new("Them", "Proj"), IssueIndex::new(42)));
    }

    /// Bug this prevents: `stop` needing a repository. The running stopwatch already names one,
    /// which is what makes `fjo stopwatch stop` work from a home directory — and the request it
    /// then builds has to use *that* repository, not the one you happen to be standing in.
    #[tokio::test]
    async fn stop_takes_its_repository_from_the_running_timer() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/user/stopwatches", testing::one_page(RUNNING))
                .on(
                    testing::method("POST"),
                    "/api/v1/repos/them/proj/issues/42/stopwatch/stop",
                    Canned::new(204),
                )
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        let w = running(&api).await.unwrap().expect("one stopwatch is running");
        assert_eq!(label(&w), "them/proj#42");
        api.issue().stop_stop_watch(&w.repo_owner_name, &w.repo_name, w.issue_index).await.unwrap();
        assert_eq!(
            fake.calls_to(
                &testing::method("POST"),
                "/api/v1/repos/them/proj/issues/42/stopwatch/stop"
            )
            .len(),
            1
        );
    }

    /// `/user/stopwatches` is paginated in the specification and holds at most one item, so
    /// `running` must stop after the first page rather than walking a collection of one.
    #[tokio::test]
    async fn nothing_running_is_none_rather_than_an_error() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/user/stopwatches",
            testing::one_page("[]"),
        ));
        assert!(running(&testing::api(fake)).await.unwrap().is_none());
    }

    #[test]
    fn the_status_view_renders_the_same_data_two_ways() {
        let w = watch("them", "proj", 42, 5_100);
        insta::assert_snapshot!(
            "stopwatch_status_human",
            render_status(&testing::term(), Reach::of(&GlobalOpts::default()), &w)
        );
        insta::assert_snapshot!(
            "stopwatch_status_piped",
            render_status(&Term::piped(), Reach::of(&GlobalOpts::default()), &w)
        );
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        let w = watch("them", "proj", 42, 5_100);
        insta::assert_snapshot!(
            "stopwatch_status_json",
            testing::as_json(
                STOPWATCH_FIELDS,
                "issue_index,issue_title,repo_name,repo_owner_name,seconds",
                &w
            )
        );
    }

    /// Bug this prevents: showing Go's `1h25m0s` in a status line, where the trailing `0s` is
    /// noise, or trusting the `duration` string over the numeric field a total needs.
    #[test]
    fn elapsed_comes_from_seconds_not_from_gos_duration_string() {
        let w = watch("them", "proj", 42, 5_100);
        assert_eq!(elapsed(&w), "1h 25m");
        assert_ne!(elapsed(&w), w.duration);
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const RUNNING: &str = r#"[{"issue_index":42,"issue_title":"Make it faster",
      "repo_name":"proj","repo_owner_name":"them","seconds":5100,"duration":"1h25m0s",
      "created":null}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and nothing running, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let running =
            t::on(t::transport(), "GET", "/api/v1/user/stopwatches", t::one_page(RUNNING));
        let running =
            t::on(running, "POST", "/api/v1/repos/them/proj/issues/42/stopwatch/stop", t::empty());
        let running = t::on(
            running,
            "DELETE",
            "/api/v1/repos/them/proj/issues/42/stopwatch/delete",
            t::empty(),
        );
        let idle = t::on(t::transport(), "GET", "/api/v1/user/stopwatches", t::one_page("[]"));
        let git = forgejo_core::context::git::FakeGit::not_a_repo;
        let mut report = t::output_report(
            &[
                &["stopwatch", "status"],
                &["stopwatch", "status", "--json", "issue_index,seconds"],
                &["stopwatch", "status", "--jq", ".seconds"],
                &["stopwatch", "status", "--json"],
                &["stopwatch", "start", "42", "-R", "them/proj"],
                &["stopwatch", "start", "42", "-R", "them/proj", "--json", "seconds"],
                &["stopwatch", "stop"],
                &["stopwatch", "stop", "--json", "issue_index"],
                &["stopwatch", "cancel", "--yes", "--jq", ".duration"],
            ],
            &Arc::new(running),
            git,
        );
        report.push_str(&t::output_report(
            &[
                &["stopwatch", "status"],
                &["stopwatch", "status", "--json", "seconds"],
                &["stopwatch", "status", "--jq", "length"],
            ],
            &Arc::new(idle),
            git,
        ));
        insta::assert_snapshot!(report);
    }
}
