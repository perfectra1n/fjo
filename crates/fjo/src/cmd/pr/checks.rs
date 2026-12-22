//! `fjo pr checks` and `fjo pr status`.
//!
//! The checks themselves — reading them, the table, the summary and `next:` lines, and the exit
//! codes 0/1/8 — are [`crate::cmd::status_checks`], shared with `fjo commit status`. This module
//! is the pull-request glue: which commit is the pull request's head, and the `pr status` view.

use std::time::Duration;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::render::error_line;
use forgejo_core::error::{CheckSubject, Resource};
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{PullRequest, StateType};

use super::common;
use crate::args::{MatchHead, PrSelector, PrState};
use crate::cmd::status_checks::{self, Checked, Reading, Required, Scope, Verdict};
use crate::cmd::support::poll::changes;
use crate::cmd::support::{self, Emit, Interval, Outage, Tick, Ticker, Timeout};
use crate::global::GlobalOpts;
use crate::output::escape;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show CI checks for a pull request.

Exit codes: 0 for passed or no checks, 1 for failed checks, 8 for pending checks. A check the
protection rule of the base branch requires is pending until it reports, and fails on a
`warning`, which Forgejo does not merge on.

--required keeps only the checks the base branch requires, a missing one as a pending row. When
it requires none, that is a pass.

--watch waits until every check has finished, stopping at the first failure, and follows the
pull request when someone pushes to it. While no check has reported it waits too, since CI
starts a moment after a push; in a repository without CI, that is until --timeout. It exits 8
when --timeout comes first, and 1 when the pull request is merged or closed meanwhile.

Checks that pass are for the head there is by then. To merge what you looked at and
nothing else, name it: with --match-head-commit, a push ends the wait with exit 1.
current is the head as it is when the wait starts, and --json sha says which it was.

  fjo pr checks
  fjo pr checks 42
  fjo pr checks --json state,statuses
  fjo pr checks --watch --required
  sha=$(git rev-parse HEAD)
  fjo pr checks --watch --match-head-commit $sha && fjo pr merge --match-head-commit $sha
  fjo pr checks; case $? in 0) echo green;; 8) echo waiting;; *) echo red;; esac")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Open the pull request, whose page shows the checks, in a browser
    #[arg(short = 'w', long, conflicts_with_all = ["watch", "required"])]
    pub web: bool,

    /// Only the checks the base branch requires, with those not reported yet
    #[arg(long)]
    pub required: bool,

    /// Wait until every check has finished, stopping at the first failure
    #[arg(long)]
    pub watch: bool,

    /// Only while this commit is the head: exit 1 when it is not, or no longer (or `current`)
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<MatchHead>,
        conflicts_with = "web")]
    pub match_head_commit: Option<MatchHead>,

    /// Seconds between polls (or 30s, 1m)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "5", requires = "watch")]
    pub interval: Interval,

    /// Stop waiting after this long, and exit 8 (seconds, or 10m, 1h); 0 waits forever
    #[arg(long, value_name = "DURATION", default_value = "1h", requires = "watch")]
    pub timeout: Timeout,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request's state, checks, and merge status.

Without an argument, uses the pull request for the current branch.

  fjo pr status
  fjo pr status 42")]
pub struct StatusArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.web {
        // The pull request's own page: it is where Forgejo shows the checks, and there is no
        // page of its own for them.
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&found.pr.html_url));
    }

    let Some(sha) = head_sha(&found.pr) else {
        return emit.empty(&format!(
            "#{} has no head commit, so there is nothing to check",
            found.pr.number
        ));
    };
    let n = found.pr.number;
    common::check_head(n, args.match_head_commit.as_ref(), Some(sha.as_str()))?;
    let mut watched = Watched {
        scope: if args.required { Scope::Required } else { Scope::All },
        only: args.match_head_commit.as_ref().map(|_| sha.clone()),
        was_open: PrState::from(&found.pr).is_open(),
        ..Watched::of(&api, &found.slug, found.index())
    };
    let at = |sha| Checked {
        host: rt.host(),
        slug: &found.slug,
        sha,
        subject: CheckSubject::PullRequest { index: found.pr.number.to_string() },
    };
    let ended = if args.watch {
        let ticker = Ticker::start(args.interval, args.timeout)?;
        watched.watch(ticker, args.interval, |line| support::note(rt.term(), line)).await?
    } else {
        let checks = watched.read(&found.pr, &sha).await?;
        Ended { last: Some(Seen { sha, checks }), timed_out: None, failed: None }
    };
    let Some(Seen { sha, checks }) = &ended.last else {
        return Err(timed_out(args, &found, &ended));
    };
    if args.watch || args.match_head_commit.is_some() {
        support::note(rt.term(), &format!("the head of #{n} is {sha}"));
    }
    if ended.timed_out.is_some() {
        status_checks::print(rt, emit, checks, &at(sha))?;
        return Err(timed_out(args, &found, &ended));
    }
    if watched.requires_nothing() {
        nothing_required(rt, &found.pr);
        return if emit.machine() {
            status_checks::print(rt, emit, checks, &at(sha))
        } else {
            Ok(())
        };
    }
    status_checks::present(rt, emit, checks, at(sha))
}

/// `--required` where the base branch requires no check.
fn nothing_required(rt: &Runtime, pr: &PullRequest) {
    let base = common::base_ref(pr);
    support::note(rt.term(), &format!("{base} requires no checks, so there is none to wait for"));
}

/// The checks of a pull request, read once or until they settle.
struct Watched<'a> {
    api: &'a Api,
    slug: &'a RepoSlug,
    index: i64,
    scope: Scope,
    /// `--match-head-commit`: a head other than this ends it.
    only: Option<CommitSha>,
    /// Whether the pull request was open when this began: being merged or closed then ends a watch.
    was_open: bool,
    /// What the base branch read last requires, and that branch: another one is asked anew.
    rule: Option<(String, Required)>,
}

/// The checks as of one poll, and the commit they are on.
struct Seen {
    sha: CommitSha,
    checks: Reading,
}

/// How a watch ended.
struct Ended {
    /// What was seen last: `None` if no poll answered.
    last: Option<Seen>,
    /// How long it waited, when the timeout came first.
    timed_out: Option<Duration>,
    /// The failure of the last poll, when the timeout came during an outage.
    failed: Option<Error>,
}

impl<'a> Watched<'a> {
    /// All checks of whatever the head is.
    fn of(api: &'a Api, slug: &'a RepoSlug, index: i64) -> Self {
        Self { api, slug, index, scope: Scope::All, only: None, was_open: false, rule: None }
    }

    /// Why a watch ends though the checks have not: what it waits for is not what `pr` is any more.
    fn over(&self, pr: &PullRequest, head: Option<&CommitSha>) -> Option<Error> {
        let (n, state) = (pr.number, PrState::from(pr));
        let (state, why) = match &self.only {
            _ if self.was_open && !state.is_open() => {
                let how = if pr.merged { "merged" } else { "closed without a merge" };
                (Some(state.as_str().to_owned()), format!("#{n} was {how} while its checks ran"))
            }
            Some(only) if head != Some(only) => {
                let now = head.map_or("gone", CommitSha::short);
                let only = only.short();
                (None, format!("somebody pushed to #{n}: its head was {only} and is {now} now"))
            }
            _ => return None,
        };
        Some(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("pull request #{n}")),
            state,
            server_message: why,
        }))
    }

    /// Whether [`Scope::Required`] leaves nothing to look at.
    fn requires_nothing(&self) -> bool {
        self.scope == Scope::Required && matches!(self.rule, Some((_, Required::Nothing)))
    }

    /// The checks on `sha`, the head of `pr`.
    ///
    /// Without `--required`, not being told what the base branch requires is no reason to
    /// withhold the checks that did report, but it is said: exit 0 then means less than it does
    /// otherwise. A pull request that is not open has nothing left to require.
    async fn read(&mut self, pr: &PullRequest, sha: &CommitSha) -> Result<Reading> {
        let base = common::base_ref(pr);
        let only_required = self.scope == Scope::Required;
        if self.rule.as_ref().is_none_or(|(of, _)| of != base) {
            let required = if base.is_empty() || (!only_required && pr.state != StateType::Open) {
                Required::Nothing
            } else {
                match required(self.api, self.slug, base).await {
                    Err(e) if !only_required => {
                        support::warn(&unread_rule(base, &e));
                        Required::Nothing
                    }
                    read => read?,
                }
            };
            self.rule = Some((base.to_owned(), required));
        }
        let status = status_checks::combined(self.api, self.slug, sha).await?;
        let nothing = Required::Nothing;
        let required = self.rule.as_ref().map_or(&nothing, |(_, required)| required);
        Ok(Reading::new(status, required, self.scope))
    }

    /// One poll: the head may have moved, and the pull request may be into another base now.
    async fn look(&mut self) -> Result<Option<Seen>> {
        let pr =
            self.api.repo().get_pull_request(&self.slug.owner, &self.slug.name, self.index).await?;
        let sha = head_sha(&pr);
        if let Some(over) = self.over(&pr, sha.as_ref()) {
            return Err(over);
        }
        let Some(sha) = sha else { return Ok(None) };
        let checks = self.read(&pr, &sha).await?;
        Ok(Some(Seen { sha, checks }))
    }

    /// Poll until every check has finished or one has failed, saying what changes.
    async fn watch(
        &mut self,
        mut ticker: Ticker,
        interval: Interval,
        mut say: impl FnMut(&str),
    ) -> Result<Ended> {
        let _bounded = ticker.bound_requests();
        // The pull request was read once already, to find its number.
        let mut outage = Outage::every(interval).answered();
        let mut last: Option<Seen> = None;
        loop {
            if let Some(Some(now)) = outage.record(self.look().await)? {
                let settled = match now.checks.verdict() {
                    Verdict::Passed | Verdict::Failed => true,
                    Verdict::Pending => false,
                    Verdict::None => self.requires_nothing(),
                };
                match &last {
                    Some(before) if before.sha == now.sha => {
                        for line in
                            changes(&before.checks.observations(), &now.checks.observations())
                        {
                            say(&line);
                        }
                    }
                    Some(_) => say(&format!("the head moved to {}; following it", now.sha.short())),
                    None if now.checks.verdict() == Verdict::None && !settled => say(&format!(
                        "no check has reported on {} yet; waiting for one",
                        now.sha.short()
                    )),
                    None => {}
                }
                last = Some(now);
                if settled {
                    return Ok(Ended { last, timed_out: None, failed: None });
                }
            }
            if ticker.next(outage.asked_to_wait()).await == Tick::TimedOut {
                let failed = outage.take_failure();
                return Ok(Ended { last, timed_out: Some(ticker.waited()), failed });
            }
        }
    }
}

/// `--watch` reached `--timeout`: exit 8, with the command that waits again.
fn timed_out(args: &Args, found: &common::Found, ended: &Ended) -> Error {
    let mut resume = found.command("pr checks").operand(&found.pr.number.to_string());
    if args.required {
        resume = resume.flag("--required");
    }
    resume = resume.flag("--watch");
    if args.match_head_commit.is_some()
        && let Some(sha) = common::head_sha(&found.pr)
    {
        resume = resume.flag_value("--match-head-commit", &sha);
    }
    resume = resume.flag(&format!("-i {}", args.interval));
    Error::new(ErrorKind::StillPending {
        what: format!("a check on #{}", found.pr.number),
        waited: ended.timed_out.unwrap_or_default(),
        failed: ended.failed.as_ref().map(error_line),
        resume: resume.flag(&format!("--timeout {}", args.timeout)),
    })
}

/// The checks `base` requires, which anyone who can read the branch is told.
pub(super) async fn required(api: &Api, slug: &RepoSlug, base: &str) -> Result<Required> {
    let branch = api
        .repo()
        .get_branch(&slug.owner, &slug.name, base)
        .await
        .map_err(|e| e.retarget_not_found(Resource::Branch, base, Some(slug)))?;
    Ok(Required::of(&branch))
}

/// What is said where the checks are shown without knowing which are required.
pub(super) fn unread_rule(base: &str, e: &Error) -> String {
    format!(
        "the checks {base:?} requires could not be read, so one that has not reported is not \
         listed: {e}"
    )
}

pub async fn run_status(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &StatusArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    let checks = status_for(&api, &found, !emit.machine()).await;

    let shown = escape::shown(emit.term(), found.pr.clone())?;
    emit.one_text(&found.pr, |term| {
        let mut view = common::detail(&shown, term, false);
        let mut table = Table::new(term);
        table.row([
            "mergeable".to_owned(),
            if found.pr.merged {
                "already merged".to_owned()
            } else if found.pr.mergeable {
                "yes".to_owned()
            } else {
                "no (conflict or merge rule)".to_owned()
            },
        ]);
        table.row([
            "checks".to_owned(),
            match &checks {
                Some(checks) => checks.summary(),
                None => "unknown".to_owned(),
            },
        ]);
        table.row(["comments".to_owned(), found.pr.comments.to_string()]);
        table.row(["review comments".to_owned(), found.pr.review_comments.to_string()]);
        view.push('\n');
        view.push_str(&table.render_to_string());
        view
    })
}

/// The combined status, but only when something is going to print it.
///
/// Two rules, both load-bearing:
///
/// * Best-effort. `pr status` is a summary, and a repository whose status endpoint is unavailable
///   should still get the pull request's state and mergeability rather than an error — which is
///   why this answers `Option` and not `Result`.
/// * Bug this prevents: `fjo pr status --json state` paying for a status request that only the
///   human table reads. The machine path prints the pull request alone, and `pr status --json`
///   is precisely the shape a script polls in a loop, so that wasted call was being made once a
///   second.
///
/// Takes a bare [`Api`] rather than the [`Runtime`] it comes from, so a `FakeTransport` test can
/// assert the request this does *not* make without a network or a config file.
async fn status_for(api: &Api, found: &common::Found, wanted: bool) -> Option<Reading> {
    if !wanted {
        return None;
    }
    let sha = head_sha(&found.pr)?;
    let (slug, index) = (&found.slug, found.index());
    let mut watched = Watched::of(api, slug, index);
    watched.read(&found.pr, &sha).await.ok()
}

/// The commit the checks are attached to. A head the server reports without a well-formed id has
/// nothing to look checks up for.
pub(super) fn head_sha(pr: &PullRequest) -> Option<CommitSha> {
    pr.head.as_ref().and_then(|h| h.sha.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::transport::Canned;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    /// Bug this prevents: a pull request with no head commit leaving an earlier run's checks in
    /// `--output`'s file, read by a script as this pull request's.
    #[test]
    fn a_pull_request_with_no_head_replaces_an_old_output_file() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            forgejo_core::http::transport::Canned::json(200, r#"{"number":5}"#),
        );
        let argv = ["pr", "checks", "5", "-R", "o/r"];
        let saved = testing::saved_over_stale(&argv, &std::sync::Arc::new(fake), testing::checkout);
        assert_eq!(saved, "");
    }

    /// `pr checks 5` with `statuses` reported and `branch` as the answer for its base, `main`:
    /// the exit code, and what was said about it.
    fn checked(state: &str, statuses: &str, branch: Canned) -> (i32, String, Vec<String>) {
        let pr = format!(
            r#"{{"number":5,"state":"{state}","head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let status = format!(r#"{{"sha":"{SHA}","state":"success","statuses":[{statuses}]}}"#);
        let on = |fake, path: &str, answer| {
            testing::on(fake, "GET", &format!("/api/v1/repos/o/r/{path}"), answer)
        };
        let fake = on(testing::transport(), "pulls/5", Canned::json(200, pr));
        let fake = on(fake, &format!("commits/{SHA}/status"), Canned::json(200, status));
        let fake = std::sync::Arc::new(on(fake, "branches/main", branch));
        let argv = ["pr", "checks", "5", "-R", "o/r"];
        let (result, said) = testing::run_said(&argv, fake, testing::checkout);
        let pending = match result.as_ref().map_err(forgejo_core::Error::kind) {
            Err(forgejo_core::ErrorKind::ChecksPending { pending, .. }) => pending.clone(),
            _ => Vec::new(),
        };
        (result.map_or_else(|e| e.exit_code(), |()| 0), said, pending)
    }

    /// Bug this prevents: `pr checks && pr merge` going on before the required check, which had
    /// not started yet, has reported anything.
    #[test]
    fn a_required_check_that_has_not_reported_is_pending() {
        const LINT: &str = r#"{"id":1,"context":"ci/lint","status":"success"}"#;
        const BAD: &str = r#"{"id":1,"context":"ci/lint","status":"failure"}"#;
        let main = |enabled: bool, contexts: &str| {
            Canned::json(
                200,
                format!(
                    r#"{{"name":"main","protected":true,"enable_status_check":{enabled},"status_check_contexts":{contexts}}}"#
                ),
            )
        };
        let build = r#"["ci/build","ci/lint"]"#;
        let missing = vec!["ci/build (required, not reported yet)".to_owned()];
        let (code, _, pending) = checked("open", LINT, main(true, build));
        assert_eq!((code, pending), (8, missing.clone()));
        let (code, _, pending) = checked("open", "", main(true, build));
        assert_eq!((code, pending.len()), (8, 2), "{pending:?}");
        assert_eq!(checked("open", "", main(true, "[]")).0, 8, "at least one has to report");
        assert_eq!(checked("open", BAD, main(true, build)).0, 1, "a failure outranks it");
        assert_eq!(checked("open", LINT, main(true, r#"["ci/*"]"#)).0, 0);
        assert_eq!(checked("open", LINT, main(false, build)).0, 0, "the requirement is off");
        assert_eq!(checked("closed", LINT, main(true, build)).0, 0, "nothing left to require");

        let (code, said, _) = checked("open", LINT, Canned::json(403, r#"{"message":"no"}"#));
        assert_eq!(code, 0);
        assert!(said.contains(r#"the checks "main" requires could not be read"#), "{said}");
    }

    const MOVED: &str = "1111111111111111111111111111111111111111";

    /// `pr checks 7` with `args`, where poll `n` (from 1) sees the head and statuses `at(n)`, and
    /// `main` requires `contexts`. No head at all is a proxy without Forgejo behind it.
    fn forge(
        contexts: Option<&str>,
        at: impl Fn(usize) -> (&'static str, &'static str) + Clone + Send + Sync + 'static,
    ) -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (counted, head) = (polls.clone(), at.clone());
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/7", {
            move |_| {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let sha = head(n).0;
                if sha.is_empty() {
                    return Canned::json(404, "404 page not found\n");
                }
                Canned::json(
                    200,
                    format!(
                        r#"{{"number":7,"state":"open","head":{{"sha":"{sha}"}},"base":{{"ref":"main"}}}}"#
                    ),
                )
            }
        });
        let mut fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(
                200,
                format!(
                    r#"{{"name":"main","enable_status_check":{},"status_check_contexts":{}}}"#,
                    contexts.is_some(),
                    contexts.unwrap_or("[]")
                ),
            ),
        );
        for sha in [SHA, MOVED] {
            let (polls, at) = (polls.clone(), at.clone());
            let path = format!("/api/v1/repos/o/r/commits/{sha}/status");
            fake = testing::on_fn(fake, "GET", &path, move |_| {
                let (head, statuses) = at(polls.load(std::sync::atomic::Ordering::SeqCst));
                assert_eq!(head, sha, "the checks of a commit that is not the head");
                Canned::json(200, format!(r#"{{"sha":"{sha}","statuses":{statuses}}}"#))
            });
        }
        std::sync::Arc::new(fake)
    }

    fn ran(args: &[&str], contexts: Option<&str>, statuses: &'static str) -> (i32, String) {
        let argv = [&["pr", "checks", "7", "-R", "o/r"], args].concat();
        let fake = forge(contexts, move |_| (SHA, statuses));
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        (result.map_or_else(|e| e.exit_code(), |()| 0), out)
    }

    #[test]
    fn required_is_about_the_required_checks_alone() {
        const LINT: &str = r#"[{"id":1,"context":"lint","status":"failure"}]"#;
        let (code, out) = ran(&["--required"], Some(r#"["ci/*"]"#), LINT);
        assert_eq!(code, 8);
        assert!(out.contains("ci/*\tpending") && !out.contains("lint"), "{out}");
        assert_eq!(ran(&[], Some(r#"["ci/*"]"#), LINT).0, 1);

        // Nothing required is a pass, in the document as in the exit code.
        assert_eq!(ran(&["--required"], None, LINT), (0, String::new()));
        let json = ["--required", "--json", "state,statuses,total_count"];
        let (code, out) = ran(&json, None, LINT);
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(code, 0);
        assert_eq!(doc, serde_json::json!({"state": "success", "statuses": [], "total_count": 0}));
    }

    /// Bug this prevents: `pr checks --required && pr merge` merging because the rule could not
    /// be read.
    #[test]
    fn required_checks_that_cannot_be_read_are_an_error() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(
                200,
                format!(
                    r#"{{"number":5,"state":"open","head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
                ),
            ),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(403, r#"{"message":"no"}"#),
        );
        let argv = ["pr", "checks", "5", "-R", "o/r", "--required"];
        let (result, _) =
            testing::run_captured(&argv, std::sync::Arc::new(fake), testing::checkout);
        assert_eq!(result.unwrap_err().exit_code(), 1);
    }

    /// A watch of pull request 7 for `timeout`, and what it said.
    async fn watch(
        fake: std::sync::Arc<forgejo_core::http::FakeTransport>,
        scope: Scope,
        timeout: &str,
    ) -> (Result<Ended>, Vec<String>) {
        let api = testing::api(fake);
        let slug = RepoSlug::new("o", "r");
        let mut watched = Watched { scope, was_open: true, ..Watched::of(&api, &slug, 7) };
        let interval: Interval = "5".parse().unwrap();
        let ticker = Ticker::start(interval, timeout.parse().unwrap()).unwrap();
        let mut said = Vec::new();
        let ended = watched.watch(ticker, interval, |line| said.push(line.to_owned())).await;
        (ended, said)
    }

    /// Bugs this prevents: a watch passing right after a push, before any check has registered,
    /// and one that goes on to report the checks of a commit that is no longer the head.
    #[tokio::test(start_paused = true)]
    async fn a_watch_waits_for_the_first_check_and_follows_the_head() {
        let fake = forge(None, |n| match n {
            1 => (SHA, "[]"),
            2 => (SHA, r#"[{"id":1,"context":"ci","status":"pending"}]"#),
            3 => (MOVED, r#"[{"id":2,"context":"ci","status":""}]"#),
            _ => (MOVED, r#"[{"id":3,"context":"ci","status":"success"}]"#),
        });
        let (ended, said) = watch(fake, Scope::All, "0").await;
        let ended = ended.unwrap();
        assert!(ended.timed_out.is_none());
        let last = ended.last.unwrap();
        assert_eq!((last.sha.as_str(), last.checks.verdict()), (MOVED, Verdict::Passed));
        assert_eq!(
            said,
            [
                "no check has reported on f36d1a7 yet; waiting for one",
                "ci: pending",
                "the head moved to 1111111; following it",
                "ci: pending → success",
            ]
        );
    }

    /// Bug this prevents: a watch started while Forgejo restarts ending as though there were no
    /// such pull request, which was read a moment before.
    #[tokio::test(start_paused = true)]
    async fn a_watch_whose_first_look_meets_a_restart_goes_on() {
        let passed = r#"[{"id":1,"context":"ci","status":"success"}]"#;
        let fake = forge(None, move |n| if n == 1 { ("", "[]") } else { (SHA, passed) });
        let ended = watch(fake, Scope::All, "0").await.0.unwrap();
        assert_eq!(ended.last.unwrap().checks.verdict(), Verdict::Passed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_stops_at_the_first_failure_that_counts() {
        const ONE_FAILED: &str = r#"[{"id":1,"context":"lint","status":"failure"},
            {"id":2,"context":"ci/build","status":"pending"}]"#;
        let of = async |scope| {
            let fake = forge(Some(r#"["ci/*"]"#), |_| (SHA, ONE_FAILED));
            watch(fake, scope, "20").await.0.unwrap()
        };
        assert_eq!(of(Scope::All).await.last.unwrap().checks.verdict(), Verdict::Failed);
        let ended = of(Scope::Required).await;
        assert_eq!(ended.timed_out, Some(Duration::from_secs(20)));
        assert_eq!(ended.last.unwrap().checks.pending(), ["ci/build"]);

        // Nothing required: there is nothing to wait for.
        let fake = forge(None, |_| (SHA, ONE_FAILED));
        assert!(watch(fake, Scope::Required, "20").await.0.unwrap().timed_out.is_none());
    }

    #[test]
    fn a_watch_that_times_out_shows_the_checks_and_how_to_go_on() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let words = ["x", "--watch", "--timeout", "90", "--required"];
        let args = <Harness as clap::Parser>::try_parse_from(words).unwrap().args;
        let found = common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: PullRequest { number: 7.into(), ..PullRequest::default() },
        };
        let ended = Ended { last: None, timed_out: Some(Duration::from_secs(90)), failed: None };
        let e = timed_out(&args, &found, &ended);
        assert_eq!(e.exit_code(), 8);
        let ErrorKind::StillPending { resume, .. } = e.kind() else { panic!("{e:?}") };
        let resume = resume.to_string();
        assert_eq!(resume, "fjo pr checks 7 -R o/r --required --watch -i 5s --timeout 1m30s");
        testing::assert_pasteable(&resume);

        let (code, out) = ran(
            &["--watch", "-i", "1", "--timeout", "1"],
            None,
            r#"[{"id":1,"context":"ci","status":"pending"}]"#,
        );
        assert_eq!(code, 8);
        assert!(out.contains("ci\tpending"), "{out}");
    }

    fn rendered(e: &Error) -> String {
        forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
    }

    /// Bug this prevents: `pr checks --watch && pr merge` merging commits pushed while it waited,
    /// which nobody looked at. With the head named, the push ends the wait.
    #[test]
    fn a_push_ends_a_watch_that_is_for_one_head() {
        const PASSED: &str = r#"[{"id":1,"context":"ci","status":"success"}]"#;
        const WAITS: &str = r#"[{"id":1,"context":"ci","status":"pending"}]"#;
        let run = |flags: &[&str], fake| {
            let argv = [&["pr", "checks", "7", "-R", "o/r"], flags].concat();
            testing::run_captured(&argv, fake, testing::checkout)
        };
        for head in [SHA, "current"] {
            let pushed = forge(None, |n| if n < 3 { (SHA, WAITS) } else { (MOVED, PASSED) });
            let flags = ["--watch", "-i", "1", "--match-head-commit", head];
            let e = run(&flags, pushed).0.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
            let said = rendered(&e);
            assert!(said.contains("its head was f36d1a7 and is 1111111 now"), "{said}");
        }
        // Not the one looked at to begin with, with or without a wait.
        for flags in
            [&["--match-head-commit", MOVED][..], &["--match-head-commit", MOVED, "--watch"]]
        {
            let e = run(flags, forge(None, |_| (SHA, PASSED))).0.unwrap_err();
            assert_eq!(e.exit_code(), 1, "{e}");
        }
        let flags = ["--watch", "--match-head-commit", "current", "--json", "sha"];
        let (result, out) = run(&flags, forge(None, |_| (SHA, PASSED)));
        result.unwrap();
        assert!(out.contains(SHA), "{out}");
    }

    /// Bug this prevents: a wait that goes on for checks nobody needs any more, or passes for a pull
    /// request that is closed.
    #[tokio::test]
    async fn a_watch_ends_when_the_pull_request_does() {
        let slug = RepoSlug::new("o", "r");
        let api = testing::api(std::sync::Arc::new(testing::transport()));
        let open = Watched { was_open: true, ..Watched::of(&api, &slug, 7) };
        let pr = |state: &str, merged: bool| -> PullRequest {
            let pr = serde_json::json!({"number": 7, "state": state, "merged": merged});
            serde_json::from_value(pr).unwrap()
        };
        let why = |w: &Watched<'_>, pr| w.over(&pr, None).map(|e| (e.exit_code(), rendered(&e)));
        let (code, said) = why(&open, pr("closed", true)).unwrap();
        assert!(code == 1 && said.contains("#7 was merged while its checks ran"), "{said}");
        let (_, said) = why(&open, pr("closed", false)).unwrap();
        assert!(said.contains("closed without a merge"), "{said}");
        assert_eq!(why(&open, pr("open", false)), None);
        // One that was over before is looked at all the same.
        let before = Watched::of(&api, &slug, 7);
        assert_eq!(why(&before, pr("closed", true)), None);
    }

    #[test]
    fn how_to_watch_is_only_for_a_watch() {
        for flags in [&["-i", "3"][..], &["--timeout", "60"], &["--web", "--watch"]] {
            let argv = [&["fjo", "pr", "checks", "7"], flags].concat();
            let e = crate::cli::command().try_get_matches_from(&argv).expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{argv:?}");
        }
    }

    /// Bug this prevents — the reported one. `fjo pr status --json state` fetched the combined
    /// commit status and then threw it away: the machine path prints the pull request alone, and
    /// the status only ever reaches the human table. `pr status --json` is exactly the shape a
    /// script polls in a loop, so that was a wasted request once a second.
    #[tokio::test]
    async fn the_machine_path_does_not_fetch_checks_it_will_not_print() {
        let head = forgejo_model::PrBranchInfo {
            sha: SHA.to_owned(),
            ..forgejo_model::PrBranchInfo::default()
        };
        let found = common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: forgejo_model::PullRequest {
                number: forgejo_core::types::ids::IssueIndex::new(42),
                head: Some(head),
                ..forgejo_model::PullRequest::default()
            },
        };
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            &format!("/api/v1/repos/them/proj/commits/{SHA}/status"),
            forgejo_core::http::transport::Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[]}}"#),
            ),
        ));
        let api = testing::api_at(testing::EXAMPLE, fake.clone());

        assert!(status_for(&api, &found, false).await.is_none());
        assert_eq!(fake.call_count(), 0, "--json must not pay for checks: {:?}", fake.calls());

        // ...and the human table still gets them, in one request.
        assert!(status_for(&api, &found, true).await.is_some());
        assert_eq!(fake.call_count(), 1);
        assert_eq!(fake.calls()[0].path, format!("/api/v1/repos/them/proj/commits/{SHA}/status"));
    }
}
