//! Acting on several targets with one command: `close`, `reopen` and `delete` across the groups.
//!
//! The contract, in the order a command meets it:
//!
//! 1. **Check every target before changing any** ([`Plan::resolve`]). A typo in the third of
//!    three issue numbers must not leave the first two closed and the user working out which.
//!    When any check fails, nothing is written and every failed check is reported together. A
//!    check every later one would fail too stops the checks, as in step 3.
//! 2. **Confirm once** ([`Plan::confirm`]), naming each target, rather than asking three times.
//! 3. **Act on each in order** ([`Plan::run`]). A failure does not stop the rest, because they
//!    were all checked and each is independent; it is listed once, with its reason, in the error
//!    at the end (step 5), not on stderr as it happens as well. A failure every later target
//!    would meet too ([`Error::stops_a_batch`]: the token refused, the instance not reached, a
//!    gateway before it failing, the rate limit) stops the batch instead. A 403 or a plain 500
//!    does not: either can be about the one object a target named. When it stops, what was
//!    done is printed, the failures before it and the targets not tried are said on stderr, and
//!    that error is the command's answer, under its own exit code. Ctrl-C while a target is
//!    being acted on is not such a failure: it ends the process there and then, and nothing
//!    after it is printed.
//!    A write that a dry run withheld is no failure: the preview goes on to the next target. It
//!    does end that target's own steps, so the first one is the command's answer when nothing
//!    failed, and the report says that later steps are not shown.
//! 4. **Print one document**: under `--json`, `--jq`, `--template` or `--csv`, what each target
//!    printed is printed once the last is done, as **one array**, in order, through the same
//!    pipeline (`--jq '.[].number'` sees the array). A script reads one JSON document, as it does
//!    from a list, rather than one per target. The human view is printed as each target goes.
//!    A document that waits is announced by one line on stderr when its target is done.
//!    One that cannot be printed (a `--jq` that fails on the array) is a step that failed after
//!    the targets were done, never the usage error it would have been before.
//!    Under `--dry-run`, when any target's write was withheld no array is printed: the dry-run
//!    report is the output.
//! 5. **Fail if any failed**: [`ErrorKind::TargetsFailed`], listing each failure, after the
//!    array of what succeeded. Its exit code is the one the failures share (three missing issues
//!    exit 5, as one does), or 1 when they differ. When the array cannot be written (a closed
//!    pipe), that is said on stderr beside this error, never in its place.
//!
//! With exactly one target every step is what the command did before it took several: the
//! confirmation is the same fragment, the output is the same (its document, not an array of
//! one), and a failure is that target's own error, so `fjo issue delete 9` on a missing issue
//! still exits 5 and still names issue 9. "One target" is one *typed*: two names for one target
//! (`issue delete 1 '#1'`) are acted on once but still print an array, since a script that typed
//! several reads one; the counts in a failure are of the targets acted on.

use std::fmt::Display;

use forgejo_core::error::{Batch, Error, ErrorKind, Result, StepFailure, TargetsPhase};

use super::emit::{held, unprinted};
use super::interact::{self, Action};
use crate::args::YesArg;

/// Targets that have all been checked, waiting to be confirmed and acted on.
#[derive(Debug)]
pub struct Plan<T> {
    targets: Vec<Target<T>>,
    /// How many targets were typed, before two names for one were merged: what decides between
    /// one target's own output and error and the several-target contract, since a user who typed
    /// several reads an array whatever they named.
    typed: usize,
}

/// One checked target, with the name the user gave it, for the failure report.
#[derive(Debug)]
struct Target<T> {
    label: String,
    value: T,
}

impl<T> Plan<T> {
    /// Check every raw target with `resolve`, before anything is written.
    ///
    /// All of them are checked even after one fails, so the error lists every bad target at
    /// once. With one target its own error is returned unchanged; with several, the failures
    /// become [`ErrorKind::TargetsFailed`] ([`TargetsPhase::Check`]: nothing was changed), each
    /// named by the raw target's `Display`. A failure every later check would meet too
    /// ([`Error::stops_a_batch`]) stops the checks there and is the answer, under its own exit
    /// code, as it is while acting: the checks that failed before it and the targets not checked
    /// are said on stderr.
    ///
    /// Two raw targets that resolve to one thing (`key` gives what a resolved target *is*: an
    /// id, not the text typed) are acted on once, in first-seen order, with a note on stderr.
    /// Acting twice would fail the second time on what the first already did. A target typed
    /// twice is checked once, and when that check fails it is one failure, counted once.
    pub async fn resolve<R: Display, K: PartialEq>(
        raw: &[R],
        resolve: impl AsyncFnMut(&R) -> Result<T>,
        key: impl Fn(&T) -> K,
    ) -> Result<Self> {
        Self::resolve_reporting(raw, resolve, key, &mut |line| super::warn(line)).await
    }

    /// [`Plan::resolve`], with the note about a merged duplicate and the lines a stopped check
    /// says sent to `report`.
    async fn resolve_reporting<R: Display, K: PartialEq>(
        raw: &[R],
        mut resolve: impl AsyncFnMut(&R) -> Result<T>,
        key: impl Fn(&T) -> K,
        report: &mut dyn FnMut(&str),
    ) -> Result<Self> {
        let single = raw.len() == 1;
        let mut targets: Vec<Target<T>> = Vec::with_capacity(raw.len());
        let mut failed: Vec<(String, StepFailure)> = Vec::new();
        let merged = |first: &str, label: &str| {
            format!("`{first}` and `{label}` name the same target; acting on it once")
        };
        for (i, r) in raw.iter().enumerate() {
            let label = r.to_string();
            // Typed again: checked already, so it is not checked twice, and a failed one is
            // listed and counted once.
            if failed.iter().any(|(f, _)| *f == label) {
                continue;
            }
            if let Some(first) = targets.iter().find(|t| t.label == label) {
                report(&merged(&first.label, &label));
                continue;
            }
            match resolve(r).await {
                Ok(value) => {
                    let id = key(&value);
                    match targets.iter().find(|t| key(&t.value) == id) {
                        Some(first) => report(&merged(&first.label, &label)),
                        None => targets.push(Target { label, value }),
                    }
                }
                Err(e) if single => return Err(e),
                // Every check after it would fail the same way: it is the answer, as it is while
                // acting, and the checks that failed before it are said, since nothing else
                // lists them now.
                Err(e) if e.stops_a_batch() => {
                    // A later name for a target already checked was not left untried.
                    let rest: Vec<String> = raw[i + 1..]
                        .iter()
                        .map(ToString::to_string)
                        .filter(|r| !targets.iter().any(|t| t.label == *r))
                        .collect();
                    return Err(stopped(report, failed, &rest, label, e));
                }
                Err(e) => failed.push((label, StepFailure::from(&e))),
            }
        }
        if failed.is_empty() {
            Ok(Self { targets, typed: raw.len() })
        } else {
            // The targets as they would have been acted on: two names for one are one, as
            // `run` counts them.
            let total = targets.len() + failed.len();
            let phase = TargetsPhase::Check;
            Err(Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry: vec![] }))
        }
    }

    /// What was checked, in order.
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.targets.iter().map(|t| &t.value)
    }

    /// The one confirmation for every target: `describe` gives each one's fragment
    /// (`"delete webhook 4"`), exactly as the command worded it for a single target.
    ///
    /// `--yes`, a dry run and the no-prompt refusal behave as [`interact::confirm`] says.
    pub fn confirm(&self, yes: YesArg, describe: impl Fn(&T) -> String) -> Result<()> {
        match self.targets.as_slice() {
            [] => Ok(()),
            [one] => interact::confirm(yes, Action::Fragment(&describe(&one.value))),
            several => {
                let each: Vec<String> = several.iter().map(|t| describe(&t.value)).collect();
                interact::confirm(yes, Action::Several(&each))
            }
        }
    }

    /// Act on each target in order; `act` makes the change and prints what the command prints
    /// for it. With several targets, the documents `act` prints through [`Emit`](super::Emit)
    /// are printed as one array after the last ([`held`]).
    ///
    /// One closure rather than an act and a report, because both need the command's context
    /// (its client to act, its output to report) and two closures cannot hold it at once.
    pub async fn run(self, act: impl AsyncFnMut(T) -> Result<()>) -> Result<()> {
        self.run_reporting(&mut |line| super::warn(line), act).await
    }

    /// [`Plan::run`], with the lines said when a batch stops sent to `report` rather than stderr.
    async fn run_reporting(
        self,
        report: &mut dyn FnMut(&str),
        mut act: impl AsyncFnMut(T) -> Result<()>,
    ) -> Result<()> {
        let total = self.targets.len();
        let mut targets = self.targets.into_iter();
        if self.typed == 1 {
            return match targets.next() {
                Some(only) => act(only.value).await,
                None => Ok(()),
            };
        }
        let holding = held::hold();
        let mut failed: Vec<(String, StepFailure)> = Vec::new();
        let mut done: Vec<String> = Vec::new();
        let mut withheld: Option<Error> = None;
        while let Some(Target { label, value }) = targets.next() {
            let held = holding.len();
            match act(value).await {
                Ok(()) => {
                    // Its document is printed after the last target. A command stopped before
                    // then (Ctrl-C, a job's time limit) has at least said what it did.
                    if holding.len() > held {
                        report(&format!("done: {label}"));
                    }
                    done.push(label);
                }
                // What the preview asked for; the dry-run report lists it.
                Err(e) if forgejo_core::dry_run::withheld(&e) => {
                    withheld.get_or_insert(e);
                }
                // Every target after it would meet it too: what was done is printed, what failed
                // before it (listed nowhere else now) and what was not tried are said, and it is
                // the command's answer.
                Err(e) if e.stops_a_batch() => {
                    settle(holding, withheld.is_some(), report);
                    let rest: Vec<String> = targets.map(|t| t.label).collect();
                    return Err(stopped(report, failed, &rest, label, e));
                }
                // Listed once, with its reason, in the error at the end.
                Err(e) => failed.push((label, StepFailure::from(&e))),
            }
        }
        if failed.is_empty() {
            settle_or_fail(holding, withheld.is_some()).map_err(|e| {
                let what = format!("all {total} targets are done");
                unprinted(e, what, done)
            })?;
            withheld.map_or(Ok(()), Err)
        } else {
            settle(holding, withheld.is_some(), report);
            let phase = TargetsPhase::Act;
            Err(Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry: vec![] }))
        }
    }
}

/// `e`, which stopped a batch at `at`, carrying what became of each target for the JSON report,
/// once what it does not say has been said: each failure before it (listed nowhere
/// else now, since the stopping error is the answer), then the targets not tried. The one wording
/// for the checks, the writes and `fjo ci rerun`'s runs.
///
/// A target is not tried once, however often it was typed, and one that failed already or is
/// `at` itself is not among them.
pub(crate) fn stopped(
    report: &mut dyn FnMut(&str),
    mut failed: Vec<(String, StepFailure)>,
    rest: &[String],
    at: String,
    e: Error,
) -> Error {
    for (before, why) in &failed {
        let mut line = format!("failed: {before}: {}", why.reason);
        if let Some(said) = &why.server_message {
            line = format!("{line}: {said}");
        }
        // The stopping error's advice says nothing of a target that was partly done.
        if !why.finish.is_empty() {
            let finish: Vec<String> = why.finish.iter().map(|cmd| format!("`{cmd}`")).collect();
            line = format!("{line}; finish it with {}", finish.join(", then "));
        }
        report(&line);
    }
    let mut untried: Vec<&str> = Vec::with_capacity(rest.len());
    for r in rest {
        let seen = untried.contains(&r.as_str()) || failed.iter().any(|(f, _)| f == r);
        if !seen && *r != at {
            untried.push(r);
        }
    }
    if !untried.is_empty() {
        report(&format!(
            "not tried: {}, which would fail the same way as {at}",
            untried.join(", ")
        ));
    }
    let not_tried = untried.into_iter().map(str::to_owned).collect();
    failed.push((at, StepFailure::from(&e)));
    e.ending(Batch { failed, not_tried })
}

/// Print what the targets printed, as one array; or, when a dry run withheld any target's
/// write, nothing: the dry-run report is the output, and an array of only the targets that had
/// nothing to write would read as all that was acted on.
fn settle_or_fail(holding: held::Holding, withheld: bool) -> Result<()> {
    if withheld {
        drop(holding);
        return Ok(());
    }
    holding.print()
}

/// [`settle_or_fail`] when the command already fails with another error: a write error (a closed
/// pipe) is said through `report` beside that error rather than in its place, so which targets
/// failed is never hidden by it.
fn settle(holding: held::Holding, withheld: bool, report: &mut dyn FnMut(&str)) {
    crate::exit::outlive_closed_pipes();
    if let Err(e) = settle_or_fail(holding, withheld) {
        report(&format!("could not print what the other targets printed: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_client::Api;
    use forgejo_core::dry_run::{DryRunLog, DryRunTransport};
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use forgejo_core::types::ids::IssueIndex;

    use super::*;
    use crate::cmd::support::testing::{self, BASE};
    use crate::cmd::support::{Emit, FieldTable, Prepared, Sink};
    use crate::global::GlobalOpts;
    use crate::output::Term;

    const ISSUE: &str = "/api/v1/repos/o/r/issues";

    fn issue(n: i64) -> Canned {
        Canned::json(200, format!(r#"{{"number":{n},"title":"issue {n}"}}"#))
    }

    /// A repository with issues 1 to 3, where `missing` is a 404 and deleting `refused` is a 409:
    /// a refusal about that one issue, which the next target may not meet.
    fn forge(missing: Option<i64>, refused: Option<i64>) -> Arc<FakeTransport> {
        let mut fake = testing::transport();
        for n in 1..=3 {
            let path = format!("{ISSUE}/{n}");
            let read = if Some(n) == missing {
                Canned::json(404, r#"{"message":"issue does not exist"}"#)
            } else {
                issue(n)
            };
            let delete = if Some(n) == refused {
                Canned::json(409, r#"{"message":"this issue is locked"}"#)
            } else {
                testing::empty()
            };
            fake = testing::on(testing::on(fake, "GET", &path, read), "DELETE", &path, delete);
        }
        Arc::new(fake)
    }

    fn numbers(ns: &[i64]) -> Vec<IssueIndex> {
        ns.iter().copied().map(IssueIndex::new).collect()
    }

    /// What `issue delete` does through a plan: check, act, report on stdout; the lines a stopped
    /// batch says go to `report` and the result is returned whole.
    async fn delete(api: &Api, raw: &[IssueIndex], emit: &mut Emit) -> (Result<()>, Vec<String>) {
        let plan = match Plan::resolve(
            raw,
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
        )
        .await
        {
            Ok(plan) => plan,
            Err(e) => return (Err(e), Vec::new()),
        };
        let mut lines = Vec::new();
        let result = plan
            .run_reporting(&mut |l| lines.push(l.to_owned()), async |issue| {
                api.issue().delete("o", "r", issue.number.get()).await?;
                emit.line(&format!("Deleted issue #{} ({})", issue.number, issue.title))
            })
            .await;
        (result, lines)
    }

    fn deletes(fake: &FakeTransport) -> Vec<String> {
        testing::requests(fake).into_iter().filter(|r| r.starts_with("DELETE")).collect()
    }

    /// Bug this prevents: deleting the targets before the bad one and then stopping, which
    /// leaves the user to work out what happened. One bad target means no write at all, and the
    /// error names it.
    #[tokio::test]
    async fn a_target_that_fails_its_check_stops_every_write() {
        let fake = forge(Some(2), None);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        let e = result.unwrap_err();
        assert!(deletes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        assert_eq!(buf.text(), "");
        assert!(lines.is_empty());
        let ErrorKind::TargetsFailed { phase, failed, total, .. } = e.kind() else {
            panic!("expected TargetsFailed, got {:?}", e.kind())
        };
        assert_eq!(*phase, TargetsPhase::Check, "nothing was changed");
        assert_eq!(*total, 3);
        assert_eq!(failed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["2"]);
        assert_eq!(e.exit_code(), 5, "every failure was a not-found");
    }

    /// Bug this prevents: stopping at the first failed write, so the third target, checked and
    /// independent, is never attempted. Each one is tried, each failure is listed in the error,
    /// and the command still fails.
    #[tokio::test]
    async fn a_failed_write_is_reported_and_the_rest_still_run() {
        let fake = forge(None, Some(2));
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        let e = result.unwrap_err();
        assert_eq!(deletes(&fake).len(), 3);
        assert_eq!(e.exit_code(), 1);
        assert!(lines.is_empty(), "each failure is listed once, in the error: {lines:?}");
        let report = format!(
            "stdout:\n{}\nstderr:\n{}\n\n{}",
            buf.text(),
            lines.join("\n"),
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never)
        );
        insta::assert_snapshot!(report);
    }

    /// With one target, nothing about the command changes: its own error (a 404 is exit 5, not
    /// `TargetsFailed`'s 1), and its own output when it works.
    #[tokio::test]
    async fn one_target_keeps_its_own_error_and_its_own_output() {
        let fake = forge(Some(2), Some(3));
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());

        let (missing, _) = delete(&api, &numbers(&[2]), &mut emit).await;
        let missing = missing.unwrap_err();
        assert_eq!(missing.exit_code(), 5, "{missing:?}");

        let (refused, lines) = delete(&api, &numbers(&[3]), &mut emit).await;
        assert!(matches!(refused.unwrap_err().kind(), ErrorKind::Conflict { .. }));
        assert!(lines.is_empty(), "a single failure is the error itself, not a report line");

        let (ok, _) = delete(&api, &numbers(&[1]), &mut emit).await;
        ok.unwrap();
        assert_eq!(buf.text(), "Deleted issue #1 (issue 1)\n");
    }

    /// `delete`, printing each deleted issue as `issue delete` does: its document under
    /// `--json`.
    async fn delete_printing(api: &Api, raw: &[IssueIndex], emit: &mut Emit) -> Result<()> {
        let plan = Plan::resolve(
            raw,
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |i| i.number,
        )
        .await?;
        plan.run_reporting(&mut |_| {}, async |issue| {
            api.issue().delete("o", "r", issue.number.get()).await?;
            emit.one_text(&issue, |_| format!("Deleted issue #{}\n", issue.number))
        })
        .await
    }

    const ISSUES: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_ISSUE);

    /// Bug this prevents: `issue delete 1 3 --json number` printing one document per target,
    /// two lines that are not one JSON document, so `| jq length` reads two inputs and a JSON
    /// parser stops after the first. Several targets print one array, in order.
    #[tokio::test]
    async fn several_targets_print_one_array() {
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number,title"), ISSUES, &Term::piped());
        delete_printing(&api, &numbers(&[1, 3]), &mut emit).await.unwrap();
        assert_eq!(
            buf.text(),
            "[{\"number\":1,\"title\":\"issue 1\"},{\"number\":3,\"title\":\"issue 3\"}]\n"
        );

        // One target: its document, as before it could take several.
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        delete_printing(&api, &numbers(&[2]), &mut emit).await.unwrap();
        assert_eq!(buf.text(), "{\"number\":2}\n");
    }

    /// Bug this prevents: `issue delete 1 '#1' --json number` printing one object, because the two
    /// names are one target once merged, so a script that typed several targets and reads an
    /// array gets an object. Array or object is decided by how many targets were typed.
    #[tokio::test]
    async fn two_names_for_one_target_still_print_an_array() {
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        let plan = Plan::resolve_reporting(
            &["1", "#1"],
            async |n: &&str| {
                let n: IssueIndex =
                    n.parse().map_err(|_| forgejo_core::error::usage("a number"))?;
                api.issue().get_issue("o", "r", n.get()).await
            },
            |issue| issue.number,
            &mut |_| {},
        )
        .await
        .unwrap();
        plan.run_reporting(&mut |_| {}, async |issue| {
            api.issue().delete("o", "r", issue.number.get()).await?;
            emit.one_text(&issue, |_| String::new())
        })
        .await
        .unwrap();
        assert_eq!(buf.text(), "[{\"number\":1}]\n");
        assert_eq!(deletes(&fake).len(), 1, "acted on once");

        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        delete_printing(&api, &numbers(&[3]), &mut emit).await.unwrap();
        assert_eq!(buf.text(), "{\"number\":3}\n");
    }

    /// `--jq` and `--template` run once, on the array, as they do on a list; and a group that
    /// prints through [`Emit::one`] (a milestone's table) is held the same way as one that prints
    /// through [`Emit::one_text`].
    #[tokio::test]
    async fn the_filter_sees_the_one_array() {
        let milestones = FieldTable::Model(forgejo_client::fields::FIELDS_MILESTONE);
        let globals = GlobalOpts { jq: Some(".[].title".into()), ..testing::json_globals("title") };
        let (mut emit, buf) = testing::buffered(&globals, milestones, &Term::piped());
        let titles = ["1.0", "2.0"];
        let plan = Plan::resolve(&titles, async |t: &&str| Ok((*t).to_owned()), Clone::clone)
            .await
            .unwrap();
        plan.run(async |title| {
            let milestone = forgejo_model::Milestone {
                title: title.clone(),
                ..forgejo_model::Milestone::default()
            };
            emit.one(&milestone, |t| {
                t.row([title]);
            })
        })
        .await
        .unwrap();
        assert_eq!(buf.text(), "1.0\n2.0\n");

        let globals = GlobalOpts { jq: Some("length".into()), ..testing::json_globals("number") };
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let (mut emit, buf) = testing::buffered(&globals, ISSUES, &Term::piped());
        delete_printing(&api, &numbers(&[1, 2, 3]), &mut emit).await.unwrap();
        assert_eq!(buf.text(), "3\n");
    }

    /// Bug this prevents: `--jq '.[].number + "x"'`, which only the array shows to be wrong,
    /// answering with a usage error's exit 2 once every target was deleted, as if nothing had
    /// been. And a command stopped before the array is printed having said nothing of what it
    /// did: each target whose document waits is named as it is done.
    #[tokio::test]
    async fn a_filter_that_fails_on_the_array_says_what_was_done() {
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let jq = Some(".[].number + \"x\"".into());
        let globals = GlobalOpts { jq, ..testing::json_globals("number") };
        let (mut emit, buf) = testing::buffered(&globals, ISSUES, &Term::piped());
        let plan =
            Plan::resolve(&numbers(&[1, 3]), async |n: &IssueIndex| Ok(*n), |n| *n).await.unwrap();
        let mut lines = Vec::new();
        let e = plan
            .run_reporting(&mut |l| lines.push(l.to_owned()), async |n| {
                api.issue().delete("o", "r", n.get()).await?;
                emit.one_text(&serde_json::json!({ "number": n.get() }), |_| String::new())
            })
            .await
            .unwrap_err();
        assert_eq!(deletes(&fake).len(), 2);
        assert_eq!(buf.text(), "");
        assert_eq!(lines, ["done: 1", "done: 3"]);
        assert_eq!(e.exit_code(), 1, "{e:?}");
        let ErrorKind::PartlyDone { done, failed, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(done, &["1", "3"]);
        assert!(failed[0].1.reason.contains("failed while running"), "{failed:?}");
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(text.contains("would repeat it"), "{text}");
    }

    /// A target that fails leaves the others' documents whole: the array of what succeeded is
    /// printed, then the command fails for the one that did not.
    #[tokio::test]
    async fn a_failed_target_leaves_the_array_of_the_rest() {
        let fake = forge(None, Some(2));
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        let e = delete_printing(&api, &numbers(&[1, 2, 3]), &mut emit).await.unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert_eq!(buf.text(), "[{\"number\":1},{\"number\":3}]\n");

        // Nothing printed at all when every target failed, rather than an empty array that reads
        // as "there was nothing to do".
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        let plan =
            Plan::resolve(&numbers(&[1, 3]), async |n: &IssueIndex| Ok(*n), |n| *n).await.unwrap();
        let e = plan
            .run_reporting(&mut |_| {}, async |n| {
                let refused: Result<()> = Err(forgejo_core::error::usage(format!("no {n}")));
                refused?;
                emit.one_text(&n, |_| String::new())
            })
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert_eq!(buf.text(), "");
    }

    /// Bug this prevents: a dry run of several targets ending at the first withheld write, or
    /// reporting it as a failure. A withheld write is what the preview asked for, so every target
    /// is previewed. It is still what each target stopped at: answered as done, the report said
    /// `"stopped_at_write": false` though a target's second write is never shown.
    #[tokio::test]
    async fn a_withheld_write_ends_its_target_and_not_the_batch() {
        let fake = forge(None, None);
        let log = DryRunLog::new();
        let api = Api::new(
            Client::builder(BASE, Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake.clone(), log.clone())))
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("test client"),
        );
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;

        assert!(forgejo_core::dry_run::withheld(&result.unwrap_err()));
        assert!(lines.is_empty());
        assert_eq!(buf.text(), "", "nothing was deleted, so nothing says it was");
        assert!(deletes(&fake).is_empty(), "a dry run sends no write");
        assert_eq!(log.entries().len(), 3, "every target's write is in the preview");
    }

    /// Bug this prevents: a refused token or a dead connection on the second of three targets
    /// sending the third anyway, to fail the same way, and the command exiting 1 instead of the
    /// 4 a script reads as "log in again". The batch stops there, after printing what was done
    /// and saying what failed before and what was not tried, and its answer is that error.
    #[tokio::test]
    async fn a_failure_every_target_would_meet_stops_the_rest() {
        let mut fake = testing::transport();
        for n in 1..=4 {
            let path = format!("{ISSUE}/{n}");
            let delete = match n {
                1 => Canned::json(409, r#"{"message":"this issue is locked"}"#),
                3 => Canned::json(401, r#"{"message":"token is required"}"#),
                _ => testing::empty(),
            };
            fake = testing::on(testing::on(fake, "GET", &path, issue(n)), "DELETE", &path, delete);
        }
        let fake = Arc::new(fake);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3, 4]), &mut emit).await;

        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e:?}");
        assert!(matches!(e.kind(), ErrorKind::TokenRejected { .. }), "{e:?}");
        assert_eq!(deletes(&fake).len(), 3, "4 is not sent: {:?}", deletes(&fake));
        assert_eq!(buf.text(), "Deleted issue #2 (issue 2)\n");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("failed: 1: "), "{lines:?}");
        assert_eq!(lines[1], "not tried: 4, which would fail the same way as 3");
        // Bug this prevents: FJO_ERROR_FORMAT=json giving a program the 401 alone, and none of
        // the targets it ended the command at or before.
        let report = &crate::exit::error_json(&e)["error"];
        assert_eq!(report["code"], 4);
        let failed = report["failed"].as_array().expect("a list");
        let of = |key: &str| failed.iter().map(|f| f[key].clone()).collect::<Vec<_>>();
        assert_eq!(of("target"), ["1", "3"]);
        assert_eq!(of("code"), [1, 4]);
        assert_eq!(failed[0]["server_message"], "this issue is locked");
        assert_eq!(failed[1]["request"], "DELETE /api/v1/repos/o/r/issues/3");
        assert_eq!(report["not_tried"], serde_json::json!(["4"]));
    }

    /// Bug this prevents: `release delete v1 v2 --cleanup-tag` whose tag `v1` was refused and which
    /// a 502 then stopped at `v2`, losing the command that deletes the tag: `v1` is not there to
    /// be named again.
    #[tokio::test]
    async fn a_target_partly_done_before_a_stop_keeps_its_finishing_commands() {
        let targets = ["v1", "v2"].map(str::to_owned);
        let plan = Plan::resolve(&targets, async |t: &String| Ok(t.clone()), String::clone).await;
        let mut lines = Vec::new();
        let e = plan
            .unwrap()
            .run_reporting(&mut |l| lines.push(l.to_owned()), async |tag| {
                if tag == "v2" {
                    let down = ErrorKind::ServerError { status: 502, server_message: "".into() };
                    return Err(Error::new(down));
                }
                let mut steps = crate::cmd::support::steps::Steps::default();
                steps.done("release v1 was deleted".to_owned());
                let refused = Error::new(ErrorKind::Forbidden { server_message: "no".into() });
                let finish = ["one", "two"].map(|cmd| crate::cmd::support::command(cmd).into());
                Err(steps.failed("delete the git tag v1".to_owned(), refused, finish))
            })
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 7, "{e:?}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("failed: v1: "), "{lines:?}");
        assert!(lines[0].ends_with("; finish it with `fjo one`, then `fjo two`"), "{lines:?}");
        let report = &crate::exit::error_json(&e)["error"]["failed"];
        assert_eq!(report[0]["finish"], serde_json::json!(["fjo one", "fjo two"]));
        assert_eq!(report[1]["finish"], serde_json::Value::Null);
    }

    /// Deleting issue 1 answering `status` with `body`, and issues 2 and 3 deleted: what a
    /// three-target `issue delete` sends, prints, says and answers.
    async fn first_of_three_answers(
        status: u16,
        body: &str,
    ) -> (Arc<FakeTransport>, Result<()>, String, Vec<String>) {
        let mut fake = testing::transport();
        for n in 1..=3 {
            let path = format!("{ISSUE}/{n}");
            let delete = if n == 1 { Canned::json(status, body) } else { testing::empty() };
            fake = testing::on(testing::on(fake, "GET", &path, issue(n)), "DELETE", &path, delete);
        }
        let fake = Arc::new(fake);
        let api = testing::api(fake.clone());
        let (mut emit, buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;
        (fake, result, buf.text(), lines)
    }

    /// Bug this prevents: a 403 or a 500 on one of several targets leaving the rest undone.
    /// Either can be about that one object (an issue the caller may not delete, one the server
    /// cannot handle), so the next target is tried, and the failure is listed in the error at
    /// the end, under its own exit code.
    #[tokio::test]
    async fn a_403_or_a_500_on_one_target_goes_on_to_the_rest() {
        for (status, body, exit) in
            [(403, r#"{"message":"you are not allowed to delete this issue"}"#, 1), (500, "{}", 7)]
        {
            let (fake, result, printed, lines) = first_of_three_answers(status, body).await;
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), exit, "{status}: {e:?}");
            let ErrorKind::TargetsFailed { failed, total, .. } = e.kind() else {
                panic!("{status}: {e:?}")
            };
            assert_eq!(*total, 3, "{status}");
            assert_eq!(failed.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["1"]);
            assert_eq!(deletes(&fake).len(), 3, "{status}: {:?}", deletes(&fake));
            assert_eq!(
                printed, "Deleted issue #2 (issue 2)\nDeleted issue #3 (issue 3)\n",
                "{status}"
            );
            assert_eq!(lines, Vec::<String>::new(), "{status}");
        }
    }

    /// Bug this prevents: a gateway failing before the instance (502, 503, 504) on the first of
    /// three targets sending the other two to meet it too, and the command exiting 1 instead of
    /// that error's own code. It stops the batch, as a refused token does.
    #[tokio::test]
    async fn a_gateway_failing_stops_the_rest() {
        for (status, body) in [(502, "bad gateway"), (503, "{}"), (504, "gateway timeout")] {
            let (fake, result, printed, lines) = first_of_three_answers(status, body).await;
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 7, "{status}: {e:?}");
            assert_eq!(deletes(&fake).len(), 1, "{status}: {:?}", deletes(&fake));
            assert_eq!(printed, "", "{status}");
            assert_eq!(lines, ["not tried: 2, 3, which would fail the same way as 1"], "{status}");
        }
    }

    /// A repository where reading issue `n` answers `reads[n]`, and every other issue is there.
    fn reading(reads: &[(i64, Canned)]) -> Arc<FakeTransport> {
        let mut fake = testing::transport();
        for n in 1..=9 {
            let path = format!("{ISSUE}/{n}");
            let read =
                reads.iter().find(|(m, _)| *m == n).map_or_else(|| issue(n), |(_, c)| c.clone());
            fake = testing::on(
                testing::on(fake, "GET", &path, read),
                "DELETE",
                &path,
                testing::empty(),
            );
        }
        Arc::new(fake)
    }

    fn token_refused() -> Canned {
        Canned::json(401, r#"{"message":"token is required"}"#)
    }

    /// Bug this prevents: a revoked token on the first check sending a check for every other
    /// target, each refused the same way, and the command answering "3 of 3 targets failed"
    /// (exit 1) with a generic retry instead of the 401's own advice to log in again (exit 4).
    /// The check stops at it, as acting does, and it is the answer.
    #[tokio::test]
    async fn a_check_every_target_would_fail_stops_the_checks() {
        let fake = reading(&[(1, token_refused()), (2, token_refused()), (3, token_refused())]);
        let api = testing::api(fake.clone());
        let mut lines = Vec::new();
        let e = Plan::resolve_reporting(
            &numbers(&[1, 2, 3]),
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
            &mut |l| lines.push(l.to_owned()),
        )
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e:?}");
        assert!(matches!(e.kind(), ErrorKind::TokenRejected { .. }), "{e:?}");
        assert_eq!(testing::requests(&fake).len(), 1, "{:?}", testing::requests(&fake));
        assert_eq!(lines, ["not tried: 2, 3, which would fail the same way as 1"]);
    }

    /// Bug this prevents: `issue delete 9 1 2` with 9 missing and the token refused at 1
    /// answering with the missing 9 (exit 5) or a generic `TargetsFailed`, when the 401 is what
    /// every target meets. The 401 is the answer (exit 4); the 9 that failed before it is said,
    /// as acting says a failure before a stop.
    #[tokio::test]
    async fn a_stopping_check_after_a_failed_one_is_the_answer() {
        let missing = Canned::json(404, r#"{"message":"issue does not exist"}"#);
        let fake = reading(&[(9, missing), (1, token_refused())]);
        let api = testing::api(fake.clone());
        let mut lines = Vec::new();
        let e = Plan::resolve_reporting(
            &numbers(&[9, 1, 2]),
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
            &mut |l| lines.push(l.to_owned()),
        )
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e:?}");
        assert_eq!(testing::requests(&fake).len(), 2, "{:?}", testing::requests(&fake));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("failed: 9: "), "{lines:?}");
        assert!(lines[0].ends_with(": issue does not exist"), "what the server said: {lines:?}");
        assert_eq!(lines[1], "not tried: 2, which would fail the same way as 1");
    }

    /// Bug this prevents: `issue delete 4 9 1 4 9 1 2 2`, stopped by a refused token at 1, saying
    /// "not tried: 4, 9, 1, 2, 2": 4 was checked, 9 had already failed, 1 is what stopped it, and
    /// 2 was typed twice. Only what was neither checked nor failed is not tried, once each.
    #[tokio::test]
    async fn not_tried_lists_each_unchecked_target_once() {
        let missing = Canned::json(404, r#"{"message":"issue does not exist"}"#);
        let fake = reading(&[(9, missing), (1, token_refused())]);
        let api = testing::api(fake.clone());
        let mut lines = Vec::new();
        let e = Plan::resolve_reporting(
            &numbers(&[4, 9, 1, 4, 9, 1, 2, 2]),
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
            &mut |l| lines.push(l.to_owned()),
        )
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e:?}");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("failed: 9: "), "{lines:?}");
        assert_eq!(lines[1], "not tried: 2, which would fail the same way as 1");
    }

    /// Bug this prevents: a dry run over three targets, two of whose writes are withheld,
    /// printing an array of only the third, which reads as "one target was acted on". When any
    /// write was withheld the dry-run report is the output, and no array is printed.
    #[tokio::test]
    async fn a_dry_run_that_withheld_a_write_prints_no_partial_array() {
        let fake = forge(None, None);
        let log = DryRunLog::new();
        let api = Api::new(
            Client::builder(BASE, Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake.clone(), log.clone())))
                .retry(RetryPolicy::none())
                .probe_404(false)
                .build()
                .expect("test client"),
        );
        let (mut emit, buf) =
            testing::buffered(&testing::json_globals("number"), ISSUES, &Term::piped());
        let plan = Plan::resolve(&numbers(&[1, 2, 3]), async |n: &IssueIndex| Ok(*n), |n| *n)
            .await
            .unwrap();
        let result = plan
            .run(async |n| {
                // Issue 1 is already as asked: nothing to write, and its document printed.
                if n.get() != 1 {
                    api.issue().delete("o", "r", n.get()).await?;
                }
                emit.one_text(&serde_json::json!({ "number": n.get() }), |_| String::new())
            })
            .await;
        assert!(forgejo_core::dry_run::withheld(&result.unwrap_err()));
        assert_eq!(buf.text(), "", "the dry-run report is the output");
        assert_eq!(log.entries().len(), 2);
    }

    /// Bug this prevents: the held array failing to print (a closed pipe) and that write error
    /// being the command's answer, hiding which targets failed. The targets' failure is the
    /// answer, under its own exit code, and the write error is said beside it.
    #[tokio::test]
    async fn a_failed_print_does_not_hide_the_failed_targets() {
        let fake = forge(None, Some(2));
        let api = testing::api(fake.clone());
        let Prepared::Ready(emit) =
            Emit::prepare(&testing::json_globals("number"), ISSUES).expect("output flags")
        else {
            panic!("--json with fields prints documents")
        };
        let mut emit = emit.bind(&Term::piped()).to(Sink::ClosedPipe);
        let plan = Plan::resolve(&numbers(&[1, 2, 3]), async |n: &IssueIndex| Ok(*n), |n| *n)
            .await
            .unwrap();
        let mut lines = Vec::new();
        let e = plan
            .run_reporting(&mut |l| lines.push(l.to_owned()), async |n| {
                api.issue().delete("o", "r", n.get()).await?;
                emit.one_text(&serde_json::json!({ "number": n.get() }), |_| String::new())
            })
            .await
            .unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::TargetsFailed { .. }), "{e:?}");
        assert_eq!(e.exit_code(), 1);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[..2], ["done: 1", "done: 3"]);
        assert!(
            lines[2].starts_with("could not print what the other targets printed: "),
            "{lines:?}"
        );
    }

    /// Bug this prevents: `label delete bug Bug` or `issue delete 1 '#1'` deleting once and then
    /// failing on the second, already-deleted target, so a command that did what was asked exited
    /// 1. Targets are merged by what they resolve to, not by their text, and the merge is said.
    #[tokio::test]
    async fn two_names_for_one_target_act_once_with_a_note() {
        let fake = forge(None, None);
        let api = testing::api(fake.clone());
        let mut notes = Vec::new();
        let raw = ["1", "#1", "2"];
        let plan = Plan::resolve_reporting(
            &raw,
            async |n: &&str| {
                let n: IssueIndex =
                    n.parse().map_err(|_| forgejo_core::error::usage("a number"))?;
                api.issue().get_issue("o", "r", n.get()).await
            },
            |issue| issue.number,
            &mut |l| notes.push(l.to_owned()),
        )
        .await
        .unwrap();
        let mut acted = Vec::new();
        plan.run_reporting(&mut |_| {}, async |issue| {
            acted.push(issue.number.get());
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(acted, [1, 2], "first-seen order, each once");
        assert_eq!(notes, ["`1` and `#1` name the same target; acting on it once"]);
    }

    /// Bug this prevents: `issue delete 1 '#1' 2` with 2 missing saying "1 of 3 targets failed"
    /// after a check, and "1 of 2" after a write, for the same targets. Both count the targets
    /// as acted on, once each.
    #[tokio::test]
    async fn both_phases_count_two_names_for_one_target_once() {
        let fake = forge(Some(2), None);
        let api = testing::api(fake.clone());
        let raw = ["1", "#1", "2"];
        let e = Plan::resolve_reporting(
            &raw,
            async |n: &&str| {
                let n: IssueIndex =
                    n.parse().map_err(|_| forgejo_core::error::usage("a number"))?;
                api.issue().get_issue("o", "r", n.get()).await
            },
            |issue| issue.number,
            &mut |_| {},
        )
        .await
        .unwrap_err();
        let ErrorKind::TargetsFailed { total, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(*total, 2, "{e}");
    }

    /// Bug this prevents: `issue delete 9 9` with 9 missing saying "2 of 2 targets failed" and
    /// listing 9 twice, for one target. A failed check is counted and listed once per target as
    /// typed, and a target typed again is not checked again.
    #[tokio::test]
    async fn a_target_typed_twice_that_fails_its_check_is_one_failure() {
        let fake = forge(Some(2), None);
        let api = testing::api(fake.clone());
        let e = Plan::resolve_reporting(
            &numbers(&[2, 2, 1]),
            async |n: &IssueIndex| api.issue().get_issue("o", "r", n.get()).await,
            |issue| issue.number,
            &mut |_| {},
        )
        .await
        .unwrap_err();
        let ErrorKind::TargetsFailed { failed, total, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(failed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["2"]);
        assert_eq!(*total, 2, "{e}");
        assert_eq!(e.exit_code(), 5);
        assert_eq!(testing::requests(&fake).len(), 2, "{:?}", testing::requests(&fake));
    }

    /// Bug this prevents: each failure while acting printed twice, once as it happened and again
    /// in the error. The error is the one place a failure is listed, with its reason.
    #[tokio::test]
    async fn a_failed_write_is_listed_once() {
        let fake = forge(None, Some(2));
        let api = testing::api(fake.clone());
        let (mut emit, _buf) =
            testing::buffered(&GlobalOpts::default(), FieldTable::REPORTS, &testing::term());
        let (result, lines) = delete(&api, &numbers(&[1, 2, 3]), &mut emit).await;
        assert!(lines.is_empty(), "{lines:?}");
        let text = forgejo_core::error::render::render(
            &result.unwrap_err(),
            forgejo_core::error::render::Color::Never,
        );
        assert_eq!(text.matches("conflicts with the current state").count(), 1, "{text}");
    }

    /// Several targets are confirmed in one question naming each; a single target keeps the
    /// fragment the command always used.
    #[test]
    fn one_confirmation_names_every_target() {
        let one = Plan { targets: vec![Target { label: "4".into(), value: 4 }], typed: 1 };
        let e = one.confirm(YesArg::default(), |n| format!("delete webhook {n}")).unwrap_err();
        assert_eq!(e.to_string(), "delete webhook 4 is destructive; pass --yes to confirm");

        let two = Plan {
            targets: vec![
                Target { label: "4".into(), value: 4 },
                Target { label: "5".into(), value: 5 },
            ],
            typed: 2,
        };
        let e = two.confirm(YesArg::default(), |n| format!("delete webhook {n}")).unwrap_err();
        assert!(e.to_string().contains("delete webhook 4; delete webhook 5"), "{e}");
        assert!(two.confirm(YesArg { yes: true }, |n| format!("delete webhook {n}")).is_ok());
    }
}
