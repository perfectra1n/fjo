//! `fjo ci` (and the run/job references and hints it brought to `fjo run` and `fjo pr checks`)
//! driven against runs that really executed.
//!
//! On Forgejo:
//!
//! Every test here pushes a workflow to a repository of its own, lets the shared host-mode
//! forgejo-runner (see `fjo_itest::runner`) execute it, and then asserts on what a user would see.
//! The waits are done out of band, through the API, so a test does not depend on the command it
//! is testing to know when to start looking.
//!
//! On Gitea:
//!
//! Every test here pushes a workflow to a repository of its own, lets the shared host-mode
//! act_runner (see `gea_itest::runner`) execute it, and then asserts on what a user would see.
//! The waits are done out of band, through the API, so a test does not depend on the command it
//! is testing to know when to start looking.
//!
//! On Forgejo:
//!
//! Exit codes are asserted exactly, because they are the interface a script reads: 0 passed,
//! 1 failed (`CiFailed`), 2 usage, 8 still running (`CiPending`).
//!
//! On Gitea:
//!
//! Exit codes are asserted exactly, because they are the interface a script reads: 0 passed,
//! 1 failed (`CiFailed`), 2 usage, 8 still running (`CiPending`) or no run ever appeared
//! (`CiNoRuns`).
//!
//! Job logs contain each step's command text as well as its output, so the markers asserted on
//! are printed in two halves (`echo_unseen`): a marker in the log proves the step ran, not merely
//! that the log quoted the script.
//!
//! On Forgejo:
//!
//! Where Forgejo differs from the Gitea these tests were translated from, the test says so and
//! asserts the Forgejo behaviour — the premise, not just the command — so a server release that
//! changes it fails here rather than quietly invalidating what `fjo ci` assumes. Those are: a
//! `pull_request` run's ref is the pull request (`prettyref` `#<n>`); and a run URL carries the
//! run number and a job URL the job's position. Forgejo v16 had no rerun route at all; v17 added
//! one for a run and one for a job, but none for "the failed jobs", which `fjo ci rerun` and
//! `fjo run rerun --failed` therefore build from per-job reruns (driven at the end of this file).

#[cfg(feature = "forgejo")]
use fjo_itest as itest;
use forge_core::identity::TOOL;
use forge_core::{tool, tool_upper};
#[cfg(feature = "gitea")]
use gea_itest as itest;

use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(feature = "forgejo")]
use itest::runner::{WORKFLOW_DIR, echo_unseen, unique_marker, workflow_yaml};

#[cfg(feature = "gitea")]
use itest::runner::{echo_unseen, unique_marker, workflow_yaml};
use itest::{Instance, TestRepo, commit_and_push, cover, git, instance_or_skip, runner_or_skip};
use serde_json::Value;

/// On Forgejo:
///
/// Measured at ~2 s from push to finished on a warm runner; the rest is headroom for a loaded
/// machine, kept under nextest's per-test kill so a stuck run fails here with what was seen.
///
/// On Gitea:
///
/// Measured at ~3 s from push to `completed` on a warm runner; the rest is headroom for a loaded
/// machine, kept under nextest's per-test kill so a stuck run fails here with what was seen.
const RUN_DEADLINE: Duration = Duration::from_secs(90);

/// A repository with one workflow pushed to `branch`, and a checkout of it.
struct Pushed {
    repo: TestRepo<'static>,
    /// Holds the checkout alive.
    _dir: tempfile::TempDir,
    clone: PathBuf,
    branch: String,
    sha: String,
}

impl Pushed {
    #[cfg(feature = "forgejo")]
    fn new(
        inst: &'static Instance,
        prefix: &str,
        branch: &str,
        on: &str,
        jobs: &[(&str, &str)],
    ) -> Self {
        let repo = TestRepo::create_initialized(inst, prefix);
        let dir = tempfile::tempdir().expect("a scratch directory");
        let clone = dir.path().join("clone");
        repo.clone_to(&clone);
        std::fs::create_dir_all(clone.join(WORKFLOW_DIR)).expect("create the workflow dir");
        commit_and_push(
            &clone,
            branch,
            &format!("{WORKFLOW_DIR}/ci.yml"),
            &workflow_yaml(on, jobs),
            "Add CI",
        );
        let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        Self { repo, _dir: dir, clone, branch: branch.to_owned(), sha }
    }
    #[cfg(feature = "gitea")]
    fn new(
        inst: &'static Instance,
        prefix: &str,
        branch: &str,
        on: &str,
        jobs: &[(&str, &str)],
    ) -> Self {
        let repo = TestRepo::create_initialized(inst, prefix);
        let dir = tempfile::tempdir().expect("a scratch directory");
        let clone = dir.path().join("clone");
        repo.clone_to(&clone);
        std::fs::create_dir_all(clone.join(".github/workflows")).expect("create the workflow dir");
        commit_and_push(
            &clone,
            branch,
            ".github/workflows/ci.yml",
            &workflow_yaml(on, jobs),
            "Add CI",
        );
        let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        Self { repo, _dir: dir, clone, branch: branch.to_owned(), sha }
    }

    fn slug(&self) -> String {
        self.repo.slug()
    }

    /// Wait for `at_least` runs on the pushed commit to finish — **and every job of each** —
    /// panicking with the runner's logs when they do not. The jobs matter on Forgejo, whose run
    /// reads `failure` while its other jobs are still running.
    #[cfg(feature = "forgejo")]
    fn wait(&self, at_least: usize, runner: &itest::runner::RunnerGuard<'_>) -> Vec<Value> {
        let fail = |e: String| panic!("{e}\nrunner logs:\n{}", runner.logs());
        let runs = self
            .repo
            .wait_for_runs_finished(&self.sha, at_least, RUN_DEADLINE)
            .unwrap_or_else(fail);
        for run in &runs {
            self.repo.wait_for_jobs_finished(id_of(run), RUN_DEADLINE).unwrap_or_else(fail);
        }
        // Re-read: a run's own fields (its duration) settle after its last job.
        self.repo.wait_for_runs_finished(&self.sha, at_least, RUN_DEADLINE).unwrap_or_else(fail)
    }

    /// Wait for `at_least` runs on the pushed commit to complete, panicking with the runner's
    /// logs when they do not.
    #[cfg(feature = "gitea")]
    fn wait(&self, at_least: usize, runner: &itest::runner::RunnerGuard<'_>) -> Vec<Value> {
        self.repo
            .wait_for_runs_completed(&self.sha, at_least, RUN_DEADLINE)
            .unwrap_or_else(|e| panic!("{e}\nrunner logs:\n{}", runner.logs()))
    }

    /// The run as the API has it now.
    #[cfg(feature = "gitea")]
    fn run(&self, id: i64) -> Value {
        let (code, body) = self.repo.api("GET", &format!("actions/runs/{id}"), None);
        assert_eq!(code, 200, "reading run {id}: {body}");
        serde_json::from_str(&body).expect("a run")
    }

    /// The run's jobs as the API has them now.
    #[cfg(feature = "forgejo")]
    fn jobs(&self, id: i64) -> Vec<Value> {
        let (code, body) = self.repo.api("GET", &format!("actions/runs/{id}/jobs"), None);
        assert_eq!(code, 200, "listing run {id}'s jobs: {body}");
        // A bare array on Forgejo, not Gitea's `{total_count, jobs}`.
        serde_json::from_str(&body).expect("a job list")
    }

    /// The run's jobs as the API has them now.
    #[cfg(feature = "gitea")]
    fn jobs(&self, id: i64) -> Vec<Value> {
        let (code, body) = self.repo.api("GET", &format!("actions/runs/{id}/jobs"), None);
        assert_eq!(code, 200, "listing run {id}'s jobs: {body}");
        let v: Value = serde_json::from_str(&body).expect("a job list");
        v["jobs"].as_array().cloned().unwrap_or_default()
    }
}

/// The `ok` + `bad` pair every failing test uses: `ok` prints its marker and passes, `bad` prints
/// its marker and exits 1.
fn ok_and_bad(marker_ok: &str, marker_bad: &str) -> [(String, String); 2] {
    [
        ("ok".to_owned(), echo_unseen(marker_ok)),
        ("bad".to_owned(), format!("{}\nexit 1", echo_unseen(marker_bad))),
    ]
}

fn as_refs(jobs: &[(String, String)]) -> Vec<(&str, &str)> {
    jobs.iter().map(|(n, s)| (n.as_str(), s.as_str())).collect()
}

fn id_of(run: &Value) -> i64 {
    run["id"].as_i64().unwrap_or_else(|| panic!("a run id: {run}"))
}

/// Open a pull request from `branch` into `main` over the API, and answer its number.
fn open_pr(repo: &TestRepo<'_>, branch: &str) -> i64 {
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"CI for {branch}","head":"{branch}","base":"main"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    let pr: Value = serde_json::from_str(&body).expect("a pull request");
    pr["number"].as_i64().expect("a pull request number")
}

/// Bug this prevents: `fjo ci` getting the verdict, the failing job or the next step wrong on a
/// real failed run — exactly what the porcelain exists to say.
///
/// One push, one run, one job passing and one failing. Every `fjo ci` subcommand is driven over
/// it: `watch` must exit 1 once finished; `status` must exit 1, name `bad` and the run id, and end
/// with `next: fjo ci logs <branch>`; `--json` must decode and keep the exit code; `logs` must
/// print the failing job's output and *only* that. The advice on stderr must name `fjo ci rerun`
/// for the same target, and following it must rerun `bad` and leave `ok` alone.
#[cfg(feature = "forgejo")]
#[test]
fn a_failed_push_run_is_reported_and_logged_through_fjo_ci() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "ci watch", "ci logs", "ci rerun"],
        hits: [
            "ListActionRuns", "ListActionRunJobs", "repoGetBranch", "repoListPullRequests",
            "repoGetActionJobLogs", "repoGetActionJob", "repoRerunActionJob",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("ci-ok"), unique_marker("ci-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-fail", "feature-fail", "[push]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let runs = p.wait(1, runner);
    assert_eq!(runs.len(), 1, "one push, one workflow: {runs:?}");
    let id = id_of(&runs[0]);

    inst.cli(["ci", "watch", &branch, "-i", "1", "-R", &slug])
        .assert_code(1, "fjo ci watch on a finished, failed run");

    for argv in [vec!["ci", branch.as_str()], vec!["ci", "status", branch.as_str()]] {
        let status = inst.cli(argv.iter().copied().chain(["-R", &slug]));
        status.assert_code(1, "fjo ci on a failed run");
        let out = &status.stdout;
        assert!(out.contains(&format!("run {id}")), "the run id is named:\n{out}");
        assert!(
            out.lines().any(|l| l.contains('✗') && l.trim_start().contains("bad")),
            "the failing job is named under its run:\n{out}"
        );
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("✗ ok")),
            "the passing job is not listed as failed:\n{out}"
        );
        assert!(
            out.contains(&format!("next: fjo ci logs {branch}")),
            "the next command is the failed job's logs:\n{out}"
        );
        // The rerun advice names the command that reruns exactly what failed, for this target.
        let err = &status.stderr;
        assert!(err.contains(&format!("fjo ci rerun {branch} -R {slug}")), "{err}");
    }

    let json = inst.cli(["ci", &branch, "--json", "id,status", "-R", &slug]);
    json.assert_code(1, "fjo ci --json keeps the exit code");
    let v = json.json();
    let arr = v.as_array().unwrap_or_else(|| panic!("--json prints the runs as an array: {v}"));
    assert_eq!(arr.len(), 1, "{v}");
    assert_eq!(arr[0]["id"], id, "{v}");
    assert_eq!(arr[0]["status"], "failure", "{v}");

    let logs = inst.cli(["ci", "logs", &branch, "-R", &slug]);
    logs.assert_ok("fjo ci logs").assert_says(&marker_bad);
    assert!(
        !logs.stdout.contains(&marker_ok) && !logs.stderr.contains(&marker_ok),
        "only the failed job's log is printed, but it contains {marker_ok}:\n{}",
        logs.stdout
    );
    assert!(logs.stdout.contains(&format!("ci.yml / bad (run {id}, job ")), "{}", logs.stdout);

    // And the advice works: `ci rerun` reruns `bad` and only `bad`, then names the watch.
    let rerun = inst.cli(["ci", "rerun", &branch, "-R", &slug]);
    rerun.assert_ok("fjo ci rerun on a failed run");
    assert!(rerun.stderr.contains(&format!("reran bad of ci.yml (run {id})")), "{}", rerun.stderr);
    assert!(
        rerun.stdout.contains(&format!("next: fjo ci watch {branch} -R {slug}")),
        "{}",
        rerun.stdout
    );
    let after = wait_for_jobs(&p, id, runner, "bad's second attempt", |jobs| {
        attempt_of(jobs, "bad") == 2 && attempt_of(jobs, "ok") == 1
    });
    assert_eq!(status_of(&after, "bad"), "failure", "bad fails again by design: {after:?}");
}

/// Bug this prevents: `gea ci` getting the verdict, the failing job or the next step wrong on a
/// real failed run — exactly what the porcelain exists to say.
///
/// One push, one run, one job passing and one failing. Every `gea ci` subcommand is driven over
/// it: `watch` must exit 1 once finished; `status` must exit 1, name `bad` and the run id, and end
/// with `next: gea ci logs <branch>`; `--json` must decode and keep the exit code; `logs` must
/// print the failing job's output and *only* that; and `rerun` must make the server actually start
/// the failed job again, which is checked through the API rather than through `gea`.
#[cfg(feature = "gitea")]
#[test]
fn a_failed_push_run_is_reported_logged_and_rerun_through_gea_ci() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "ci watch", "ci logs", "ci rerun"],
        hits: [
            "getWorkflowRuns", "listWorkflowRunJobs", "repoGetBranch", "repoListPullRequests",
            "downloadActionsRunJobLogs", "rerunFailedWorkflowRun",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("ci-ok"), unique_marker("ci-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-fail", "feature-fail", "[push]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let runs = p.wait(1, runner);
    assert_eq!(runs.len(), 1, "one push, one workflow: {runs:?}");
    let id = id_of(&runs[0]);

    inst.cli(["ci", "watch", &branch, "-i", "1", "-R", &slug])
        .assert_code(1, "gea ci watch on a finished, failed run");

    for argv in [vec!["ci", branch.as_str()], vec!["ci", "status", branch.as_str()]] {
        let status = inst.cli(argv.iter().copied().chain(["-R", &slug]));
        status.assert_code(1, "gea ci on a failed run");
        let out = &status.stdout;
        assert!(out.contains(&format!("run {id}")), "the run id is named:\n{out}");
        assert!(
            out.lines().any(|l| l.contains('✗') && l.trim_start().contains("bad")),
            "the failing job is named under its run:\n{out}"
        );
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("✗ ok")),
            "the passing job is not listed as failed:\n{out}"
        );
        assert!(
            out.contains(&format!("next: gea ci logs {branch}")),
            "the next command is the failed job's logs:\n{out}"
        );
    }

    let json = inst.cli(["ci", &branch, "--json", "id,conclusion", "-R", &slug]);
    json.assert_code(1, "gea ci --json keeps the exit code");
    let v = json.json();
    let arr = v.as_array().unwrap_or_else(|| panic!("--json prints the runs as an array: {v}"));
    assert_eq!(arr.len(), 1, "{v}");
    assert_eq!(arr[0]["id"], id, "{v}");
    assert_eq!(arr[0]["conclusion"], "failure", "{v}");

    let logs = inst.cli(["ci", "logs", &branch, "-R", &slug]);
    logs.assert_ok("gea ci logs").assert_says(&marker_bad);
    assert!(
        !logs.stdout.contains(&marker_ok) && !logs.stderr.contains(&marker_ok),
        "only the failed job's log is printed, but it contains {marker_ok}:\n{}",
        logs.stdout
    );
    assert!(logs.stdout.contains(&format!("ci.yml / bad (run {id}, job ")), "{}", logs.stdout);

    let bad_job = |p: &Pushed| {
        p.jobs(id)
            .into_iter()
            .find(|j| j["name"] == "bad")
            .unwrap_or_else(|| panic!("run {id} has no job named bad"))
    };
    let before = bad_job(&p);
    let attempt_before = p.run(id)["run_attempt"].as_i64();

    let rerun = inst.cli(["ci", "rerun", &branch, "-R", &slug]);
    rerun.assert_ok("gea ci rerun");
    assert!(
        rerun.stderr.contains(&format!("reran failed jobs of ci.yml (run {id})")),
        "{}",
        rerun.stderr
    );
    assert!(rerun.stdout.contains(&format!("next: gea ci watch {branch}")), "{}", rerun.stdout);

    // The server really started the failed job again: a new attempt, or the job is no longer the
    // finished one we read before. Polled, because a fast runner can finish the rerun at once.
    let deadline = Instant::now() + RUN_DEADLINE;
    loop {
        let run = p.run(id);
        let attempt_now = run["run_attempt"].as_i64();
        let job = bad_job(&p);
        let moved = attempt_now > attempt_before
            || job["id"] != before["id"]
            || job["status"] != "completed"
            || job["started_at"] != before["started_at"]
            || run["status"] != "completed";
        if moved {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "gea ci rerun exited 0 but run {id} never started again: {run}\njob: {job}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let after = p.wait(1, runner);
    let run = p.run(id);
    assert_eq!(run["status"], "completed", "{after:?}");
    assert_eq!(run["conclusion"], "failure", "the rerun fails again, as written: {run}");
    // The passing job was not rerun: only the failed jobs were asked for.
    let ok_now = p.jobs(id).into_iter().find(|j| j["name"] == "ok").expect("job ok");
    assert_eq!(ok_now["conclusion"], "success", "{ok_now}");
}

/// Bug this prevents: an all-green commit reading as anything but green — a stray `next:` line, or
/// `fjo ci logs` exiting non-zero because there was nothing to print.
#[test]
fn an_all_green_run_exits_zero_with_no_next_step_and_no_logs_to_print() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    #[cfg(feature = "forgejo")]
    cover!(
        porcelain: ["ci status", "ci logs"],
        hits: ["ListActionRuns", "repoGetBranch", "repoListPullRequests"],
    );
    #[cfg(feature = "gitea")]
    cover!(
        porcelain: ["ci status", "ci logs"],
        hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"],
    );
    let marker = unique_marker("green");
    let p =
        Pushed::new(inst, "ci-green", "feature-green", "[push]", &[("ok", &echo_unseen(&marker))]);
    let (slug, branch) = (p.slug(), p.branch.clone());
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    #[cfg(feature = "forgejo")]
    assert_eq!(runs[0]["status"], "success", "{runs:?}");
    #[cfg(feature = "gitea")]
    assert_eq!(runs[0]["conclusion"], "success", "{runs:?}");

    let status = inst.cli(["ci", &branch, "-R", &slug]);
    status.assert_ok(concat!(tool!(), " ci on a green run"));
    assert!(status.stdout.contains(&format!("run {id}")), "{}", status.stdout);
    assert!(status.stdout.contains("success"), "{}", status.stdout);
    assert!(!status.stdout.contains("next:"), "nothing to do next when green:\n{}", status.stdout);

    let logs = inst.cli(["ci", "logs", &branch, "-R", &slug]);
    logs.assert_ok(concat!(tool!(), " ci logs with nothing failed"));
    assert!(logs.stdout.is_empty(), "no log is printed when nothing failed:\n{}", logs.stdout);
    let short = &p.sha[..7];
    assert!(
        logs.stderr.contains(&format!("no job failed for {short}; --all prints every job")),
        "the nothing-failed note is on stderr even when piped:\n{}",
        logs.stderr
    );

    // And --all does print the green job, so the empty default above means "filtered", not
    // "could not read".
    inst.cli(["ci", "logs", &branch, "--all", "-R", &slug])
        .assert_ok(concat!(tool!(), " ci logs --all"))
        .assert_says(&marker);
}

/// Bug this prevents — the one the design exists for: CI that ran only as `pull_request` reading
/// as "CI never ran".
///
/// Forgejo files a `pull_request` run under the pull request rather than its branch (its
/// `prettyref` is `#<n>`), so `fjo run list --ref refs/heads/<branch>` cannot find it. `fjo ci`
/// finds runs by commit instead; here the same commit has a `push` run and a `pull_request` run,
/// and both `fjo ci <pr>` and `fjo ci <branch>` must show the `pull_request` one. The contrast is
/// asserted too, so this test fails if Forgejo ever starts filing those runs under their branch
/// and the premise stops holding.
#[cfg(feature = "forgejo")]
#[test]
fn a_pull_request_run_with_no_branch_is_found_by_pr_number_and_by_branch() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "run list"],
        hits: [
            "ListActionRuns", "repoGetPullRequest", "repoListPullRequests", "ListActionRunJobs",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("pr-ok"), unique_marker("pr-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-pr", "feature-pr", "[push, pull_request]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let pr = open_pr(&p.repo, &branch).to_string();
    let runs = p.wait(2, runner);
    let pr_run = runs
        .iter()
        .find(|r| r["event"] == "pull_request")
        .unwrap_or_else(|| panic!("opening the pull request started a pull_request run: {runs:?}"));
    let pr_run_id = id_of(pr_run);
    assert_eq!(
        pr_run["prettyref"],
        format!("#{pr}"),
        "the premise: Forgejo files a pull_request run under the pull request: {pr_run}"
    );

    for target in [pr.as_str(), &format!("#{pr}"), branch.as_str()] {
        let found = inst.cli(["ci", target, "--json", "id,event,prettyref", "-R", &slug]);
        found.assert_code(1, &format!("fjo ci {target} on a failed pull request"));
        let v = found.json();
        let listed = v.as_array().unwrap_or_else(|| panic!("an array: {v}"));
        let hit = listed
            .iter()
            .find(|r| r["event"] == "pull_request")
            .unwrap_or_else(|| panic!("fjo ci {target} lost the pull_request run: {v}"));
        assert_eq!(hit["id"], pr_run_id, "{v}");
        assert_eq!(hit["prettyref"], format!("#{pr}"), "it is the branchless run: {v}");
        assert!(listed.iter().any(|r| r["event"] == "push"), "and the push run is kept: {v}");

        let human = inst.cli(["ci", target, "-R", &slug]);
        human.assert_code(1, &format!("fjo ci {target}"));
        assert!(human.stdout.starts_with(&format!("PR #{pr} ")), "{}", human.stdout);
        assert!(human.stdout.contains(&format!("run {pr_run_id}")), "{}", human.stdout);
        assert!(human.stdout.contains("ci.yml (pull_request)"), "{}", human.stdout);
    }

    // The contrast: the ref filter finds no pull_request run, and says where to look instead.
    let full_ref = format!("refs/heads/{branch}");
    let listed = inst.cli([
        "run",
        "list",
        "--ref",
        &full_ref,
        "--event",
        "pull_request",
        "--json",
        "id",
        "-R",
        &slug,
    ]);
    listed.assert_ok("fjo run list --ref --event pull_request");
    assert_eq!(listed.json(), serde_json::json!([]), "the ref filter cannot see it");
    // The pointer at `fjo ci` is a warning — it changes how the empty list should be read — so a
    // pipe gets it too.
    let piped =
        inst.cli(["run", "list", "--ref", &full_ref, "--event", "pull_request", "-R", &slug]);
    piped.assert_ok("fjo run list --ref, piped");
    assert!(piped.stdout.trim().is_empty(), "nothing listed:\n{}", piped.stdout);
    assert!(
        piped.stderr.contains(&format!("`fjo ci {branch}` finds them by commit")),
        "the empty listing points at fjo ci:\n{}",
        piped.stderr
    );
    // And a short ref, which Forgejo matches against nothing at all, is called out.
    let short = inst.cli(["run", "list", "--ref", &branch, "-R", &slug]);
    short.assert_ok("fjo run list --ref <short>");
    assert!(
        short.stdout.trim().is_empty(),
        "measured: a short ref matches no run:\n{}",
        short.stdout
    );
    assert!(
        short.stderr.contains(&format!("did you mean `--ref refs/heads/{branch}`?")),
        "{}",
        short.stderr
    );
}

/// Bug this prevents — the one the design exists for: CI that ran only as `pull_request` reading
/// as "CI never ran".
///
/// Gitea files a `pull_request` run under no branch (its `head_branch` is empty), so
/// `gea run list --branch` cannot find it. `gea ci` finds runs by commit instead; here the same
/// commit has a `push` run and a `pull_request` run, and both `gea ci <pr>` and `gea ci <branch>`
/// must show the `pull_request` one. The contrast is asserted too, so this test fails if Gitea
/// ever starts filing those runs under their branch and the premise stops holding.
#[cfg(feature = "gitea")]
#[test]
fn a_pull_request_run_with_no_branch_is_found_by_pr_number_and_by_branch() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["ci status", "run list"],
        hits: [
            "getWorkflowRuns", "repoGetPullRequest", "repoListPullRequests",
            "listWorkflowRunJobs",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("pr-ok"), unique_marker("pr-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-pr", "feature-pr", "[push, pull_request]", &as_refs(&jobs));
    let (slug, branch) = (p.slug(), p.branch.clone());
    let pr = open_pr(&p.repo, &branch).to_string();
    let runs = p.wait(2, runner);
    let pr_run = runs
        .iter()
        .find(|r| r["event"] == "pull_request")
        .unwrap_or_else(|| panic!("opening the pull request started a pull_request run: {runs:?}"));
    let pr_run_id = id_of(pr_run);
    assert!(
        pr_run["head_branch"].as_str().unwrap_or_default().is_empty(),
        "the premise: Gitea files a pull_request run under no branch: {pr_run}"
    );

    for target in [pr.as_str(), &format!("#{pr}"), branch.as_str()] {
        let found = inst.cli(["ci", target, "--json", "id,event,head_branch", "-R", &slug]);
        found.assert_code(1, &format!("gea ci {target} on a failed pull request"));
        let v = found.json();
        let listed = v.as_array().unwrap_or_else(|| panic!("an array: {v}"));
        let hit = listed
            .iter()
            .find(|r| r["event"] == "pull_request")
            .unwrap_or_else(|| panic!("gea ci {target} lost the pull_request run: {v}"));
        assert_eq!(hit["id"], pr_run_id, "{v}");
        assert!(
            hit["head_branch"].as_str().unwrap_or_default().is_empty(),
            "it is the branchless run: {v}"
        );
        assert!(listed.iter().any(|r| r["event"] == "push"), "and the push run is kept: {v}");

        let human = inst.cli(["ci", target, "-R", &slug]);
        human.assert_code(1, &format!("gea ci {target}"));
        assert!(human.stdout.starts_with(&format!("PR #{pr} ")), "{}", human.stdout);
        assert!(human.stdout.contains(&format!("run {pr_run_id}")), "{}", human.stdout);
        assert!(human.stdout.contains("ci.yml (pull_request)"), "{}", human.stdout);
    }

    // The contrast: the branch filter finds no pull_request run, and says where to look instead.
    let listed = inst.cli([
        "run",
        "list",
        "--branch",
        &branch,
        "--event",
        "pull_request",
        "--json",
        "id",
        "-R",
        &slug,
    ]);
    listed.assert_ok("gea run list --branch --event pull_request");
    assert_eq!(listed.json(), serde_json::json!([]), "the branch filter cannot see it");
    let piped =
        inst.cli(["run", "list", "--branch", &branch, "--event", "pull_request", "-R", &slug]);
    piped.assert_ok("gea run list --branch, piped");
    assert!(piped.stdout.trim().is_empty(), "nothing listed:\n{}", piped.stdout);
    // The pointer at `gea ci` is a support::note, which only a terminal gets.
    let tty = inst.cli_env(
        std::path::Path::new("."),
        &[("GEA_FORCE_TTY", "true")],
        ["run", "list", "--branch", &branch, "--event", "pull_request", "-R", &slug],
    );
    tty.assert_ok("gea run list --branch, on a terminal");
    assert!(
        tty.stderr.contains(&format!("`gea ci {branch}` finds them by commit")),
        "the empty listing points at gea ci:\n{}",
        tty.stderr
    );
}

/// Bug this prevents: run and job references that parse in a unit test but address the wrong
/// thing on a real server — ids are instance-global while run numbers are per repository, so the
/// two collide in exactly the way the fallback exists for.
///
/// On Forgejo:
///
/// `#N`, the run's own web URL (which on Forgejo carries the **number**) and a bare number that
/// is not an id of this repository must all land on the same run, the last with a note saying it
/// fell back. `--job` must pick a job by exact name and refuse a substring two jobs share, naming
/// both with their ids. And the `target_url` of a commit status Actions posted — path-only, with
/// the job's **position** — must print that one job's log.
///
/// On Gitea:
///
/// `#N`, the run's own web URL and a bare number that is not an id of this repository must all
/// land on the same run, the last with a note saying it fell back. `--job` must pick a job by
/// exact name and refuse a substring two jobs share, naming both with their ids.
#[test]
fn run_view_and_logs_accept_numbers_urls_and_job_names() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    #[cfg(feature = "forgejo")]
    cover!(
        porcelain: ["run view", "run logs"],
        hits: [
            "ActionRun", "ListActionRuns", "ListActionRunJobs", "repoGetActionJobLogs",
            "repoListStatusesByRef",
        ],
    );
    #[cfg(feature = "gitea")]
    cover!(
        porcelain: ["run view", "run logs"],
        hits: ["GetWorkflowRun", "getWorkflowRuns", "listWorkflowRunJobs", "downloadActionsRunJobLogs"],
    );
    let (ma, mb, mbad) =
        (unique_marker("lint-a"), unique_marker("lint-b"), unique_marker("refs-bad"));
    let p = Pushed::new(
        inst,
        "ci-refs",
        "main",
        "[push]",
        &[
            ("lint-a", &echo_unseen(&ma)),
            ("lint-b", &echo_unseen(&mb)),
            ("bad", &format!("{}\nexit 1", echo_unseen(&mbad))),
        ],
    );
    let slug = p.slug();
    let runs = p.wait(1, runner);
    let run = &runs[0];
    let id = id_of(run);
    #[cfg(feature = "forgejo")]
    let number = run["index_in_repo"].as_i64().expect("a run number");
    #[cfg(feature = "gitea")]
    let number = run["run_number"].as_i64().expect("a run number");
    let url = run["html_url"].as_str().expect("an html_url").to_owned();
    // The premise the URL form is built on, measured: the URL carries the number, not the id.
    #[cfg(feature = "forgejo")]
    assert!(url.ends_with(&format!("/actions/runs/{number}")), "{url} for run {id} #{number}");

    #[cfg(feature = "forgejo")]
    let view =
        |what: &str| inst.cli(["run", "view", what, "--json", "id,index_in_repo", "-R", &slug]);

    #[cfg(feature = "gitea")]
    let view = |what: &str| inst.cli(["run", "view", what, "--json", "id,run_number", "-R", &slug]);
    let by_number = view(&format!("#{number}"));
    assert_eq!(by_number.assert_ok(concat!(tool!(), " run view #N")).json()["id"], id, "#{number}");
    let by_url = view(&url);
    assert_eq!(by_url.assert_ok(concat!(tool!(), " run view <url>")).json()["id"], id, "{url}");

    // A bare number is an id first. Ids are instance-global and this run is one of many the suite
    // makes, so its number (1) is usually not also its id; when it is (this was the instance's
    // first run), the bare form simply resolves by id and there is no fallback to observe, so the
    // note is asserted only otherwise, and the skip is said out loud. A different run of *this*
    // repository can never hold id `number`: this repository has one run.
    let bare = view(&number.to_string());
    assert_eq!(
        bare.assert_ok(concat!(tool!(), " run view <bare number>")).json()["id"],
        id,
        "bare {number}"
    );
    if id == number {
        eprintln!("run {id} is also #{number}; the id-miss fallback cannot be observed this time");
    } else {
        assert!(
            bare.stderr
                .contains(&format!("note: no run has id {number}; using run #{number} (id {id})")),
            "the id miss falls back to the run number, and says so:\n{}",
            bare.stderr
        );
    }

    let logs = inst.cli(["run", "logs", &id.to_string(), "--job", "bad", "-R", &slug]);
    logs.assert_ok(concat!(tool!(), " run logs --job bad")).assert_says(&mbad);
    assert!(!logs.stdout.contains(&ma) && !logs.stdout.contains(&mb), "{}", logs.stdout);

    let exact = inst.cli(["run", "logs", &id.to_string(), "--job", "lint-b", "-R", &slug]);
    exact.assert_ok(concat!(tool!(), " run logs --job lint-b")).assert_says(&mb);
    assert!(!exact.stdout.contains(&ma), "an exact name picks one job:\n{}", exact.stdout);

    let jobs = p.jobs(id);
    let job_id = |name: &str| {
        jobs.iter()
            .find(|j| j["name"] == name)
            .and_then(|j| j["id"].as_i64())
            .unwrap_or_else(|| panic!("no job {name}: {jobs:?}"))
    };
    // A pasted job URL, as Forgejo hands them out: the `target_url` of the commit status the
    // `lint-b` job posted. Path-only, and `…/jobs/<position>` — not the job's id.
    #[cfg(feature = "forgejo")]
    let (code, body) = p.repo.api("GET", &format!("commits/{}/statuses", p.sha), None);
    #[cfg(feature = "forgejo")]
    assert_eq!(code, 200, "{body}");
    #[cfg(feature = "forgejo")]
    let statuses: Vec<Value> = serde_json::from_str(&body).expect("statuses");
    #[cfg(feature = "forgejo")]
    let job_url = statuses
        .iter()
        .find(|s| s["context"].as_str().is_some_and(|c| c.contains("lint-b")))
        .and_then(|s| s["target_url"].as_str())
        .unwrap_or_else(|| panic!("lint-b posted a status: {body}"))
        .to_owned();
    #[cfg(feature = "forgejo")]
    assert!(job_url.starts_with('/'), "measured: Actions statuses are path-only: {job_url}");
    #[cfg(feature = "forgejo")]
    let position = jobs.iter().position(|j| j["name"] == "lint-b").expect("lint-b");
    #[cfg(feature = "forgejo")]
    assert!(
        job_url.ends_with(&format!("/jobs/{position}")),
        "measured: a job is linked by its position ({position}), not its id ({}): {job_url}",
        job_id("lint-b")
    );
    // A pasted job URL — the job's own `html_url`, `…/runs/<id>/jobs/<job id>` — means that job.
    #[cfg(feature = "gitea")]
    let job_url = jobs
        .iter()
        .find(|j| j["name"] == "lint-b")
        .and_then(|j| j["html_url"].as_str())
        .expect("lint-b has an html_url")
        .to_owned();
    let by_job_url = inst.cli(["run", "logs", &job_url, "-R", &slug]);
    by_job_url.assert_ok(concat!(tool!(), " run logs <job url>")).assert_says(&mb);
    assert!(
        !by_job_url.stdout.contains(&ma) && !by_job_url.stdout.contains(&mbad),
        "a job URL prints that job only ({job_url}):\n{}",
        by_job_url.stdout
    );

    let ambiguous = inst.cli(["run", "logs", &id.to_string(), "--job", "lint", "-R", &slug]);
    ambiguous.assert_code(2, "an ambiguous --job");
    for name in ["lint-a", "lint-b"] {
        ambiguous.assert_says(&format!("{name} (id {})", job_id(name)));
    }
    assert!(!ambiguous.stdout.contains(&ma), "nothing is printed for a refused --job");
}

/// Bug this prevents: `fjo pr checks` reporting a red pull request without saying how to see
/// why. Piped, as here, the summary and `next:` hint go to stderr so stdout stays TSV.
#[cfg(feature = "forgejo")]
#[test]
fn pr_checks_on_a_failing_pull_request_exits_1_and_points_at_fjo_ci_logs() {
    pr_checks_on_a_failing_pull_request_exits_1_and_points_at_the_cli_ci_logs();
}

#[cfg(feature = "gitea")]
#[test]
fn pr_checks_on_a_failing_pull_request_exits_1_and_points_at_gea_ci_logs() {
    pr_checks_on_a_failing_pull_request_exits_1_and_points_at_the_cli_ci_logs();
}

fn pr_checks_on_a_failing_pull_request_exits_1_and_points_at_the_cli_ci_logs() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    #[cfg(feature = "forgejo")]
    cover!(
        porcelain: ["pr checks", "ci logs"],
        hits: [
            "repoGetPullRequest", "repoGetCombinedStatusByRef", "ListActionRuns",
            "ListActionRunJobs", "repoGetActionJobLogs",
        ],
    );
    #[cfg(feature = "gitea")]
    cover!(
        porcelain: ["pr checks", "ci logs"],
        hits: [
            "repoGetPullRequest", "repoGetCombinedStatusByRef", "getWorkflowRuns",
            "listWorkflowRunJobs", "downloadActionsRunJobLogs",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("chk-ok"), unique_marker("chk-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-checks", "feature-checks", "[pull_request]", &as_refs(&jobs));
    let slug = p.slug();
    let pr = open_pr(&p.repo, &p.branch).to_string();
    p.wait(1, runner);

    let checks = inst.cli(["pr", "checks", &pr, "-R", &slug]);
    checks.assert_code(1, concat!(tool!(), " pr checks on a failing pull request"));
    assert!(checks.stdout.contains("fail"), "{}", checks.stdout);
    assert!(
        !checks.stdout.contains("next:"),
        "stdout stays pure TSV when piped:\n{}",
        checks.stdout
    );
    assert!(
        checks.stderr.contains(&format!("next: {TOOL} ci logs {pr}")),
        "the hint names the next command:\n{}",
        checks.stderr
    );

    // And the hint works as printed.
    inst.cli(["ci", "logs", &pr, "-R", &slug])
        .assert_ok(concat!("the hinted ", tool!(), " ci logs"))
        .assert_says(&marker_bad);
}

/// Bug this prevents: `fjo ci` with no target resolving "here" to the wrong commit — the local
/// HEAD instead of what the server ran CI on — or doing so silently.
#[cfg(feature = "forgejo")]
#[test]
fn bare_fjo_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead() {
    bare_the_cli_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead();
}

#[cfg(feature = "gitea")]
#[test]
fn bare_gea_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead() {
    bare_the_cli_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead();
}

fn bare_the_cli_ci_in_a_checkout_shows_the_branch_and_warns_when_local_head_is_ahead() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    #[cfg(feature = "forgejo")]
    cover!(
        porcelain: ["ci status"],
        hits: ["ListActionRuns", "repoGetBranch", "repoListPullRequests"],
    );
    #[cfg(feature = "gitea")]
    cover!(
        porcelain: ["ci status"],
        hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"],
    );
    let p = Pushed::new(inst, "ci-here", "feature-here", "[push]", &[("ok", "true")]);
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);

    let here = inst.cli_in(&p.clone, ["ci"]);
    here.assert_ok(concat!("bare ", tool!(), " ci in a checkout"));
    assert!(
        here.stdout.starts_with(&format!("branch {} at {}", p.branch, &p.sha[..7])),
        "{}",
        here.stdout
    );
    assert!(here.stdout.contains(&format!("run {id}")), "{}", here.stdout);
    assert!(!here.stderr.contains("local HEAD"), "in sync, so no warning:\n{}", here.stderr);

    // Commit without pushing: CI is still about the server's commit, and the user is told.
    std::fs::write(p.clone.join("local.txt"), "unpushed\n").expect("write a file");
    git(&p.clone, &["add", "-A"]);
    git(&p.clone, &["commit", "--quiet", "-m", "not pushed"]);
    let local = git(&p.clone, &["rev-parse", "--short=7", "HEAD"]).trim().to_owned();
    let ahead = inst.cli_in(&p.clone, ["ci"]);
    ahead.assert_ok(concat!("bare ", tool!(), " ci with an unpushed commit"));
    assert!(ahead.stdout.contains(&format!("at {}", &p.sha[..7])), "{}", ahead.stdout);
    assert!(
        ahead.stderr.contains(&format!(
            "note: local HEAD {local} is not what the server has for {} ({})",
            p.branch,
            &p.sha[..7]
        )),
        "the mismatch is warned about even when piped:\n{}",
        ahead.stderr
    );
}

/// Bug this prevents: `fjo ci watch` returning while a run is still going — the one thing
/// `fjo ci watch && fjo pr merge` relies on it never doing.
#[test]
fn ci_watch_waits_for_a_running_job_and_reports_its_transition() {
    let inst = instance_or_skip!();
    let _runner = runner_or_skip!(inst);
    #[cfg(feature = "forgejo")]
    cover!(porcelain: ["ci watch"], hits: ["ListActionRuns", "repoGetBranch", "repoListPullRequests"]);
    #[cfg(feature = "gitea")]
    cover!(porcelain: ["ci watch"], hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"]);
    let marker = unique_marker("slow");
    let p = Pushed::new(
        inst,
        "ci-watch",
        "feature-slow",
        "[push]",
        &[("slow", &format!("sleep 5\n{}", echo_unseen(&marker)))],
    );
    let slug = p.slug();

    // On Forgejo:
    //
    // Straight after the push: the run is waiting, starting, or not even created yet — never done,
    // since its only step sleeps for 5 s.
    //
    // On Gitea:
    //
    // Straight after the push: the run is queued, starting, or not even created yet — never done,
    // since its only step sleeps for 5 s.
    let started = Instant::now();
    let watched = inst.cli_env(
        std::path::Path::new("."),
        &[(concat!(tool_upper!(), "_FORCE_TTY"), "true")],
        ["ci", "watch", &p.branch, "-i", "1", "-R", &slug],
    );
    let took = started.elapsed();
    watched.assert_ok(concat!(tool!(), " ci watch on a run that passes"));

    // The API agrees it was over by the time watch returned.
    let (code, body) = p.repo.api("GET", &format!("actions/runs?head_sha={}", p.sha), None);
    assert_eq!(code, 200, "{body}");
    let v: Value = serde_json::from_str(&body).expect("runs");
    let runs = v["workflow_runs"].as_array().cloned().unwrap_or_default();
    assert_eq!(runs.len(), 1, "{v}");
    #[cfg(feature = "forgejo")]
    assert_eq!(runs[0]["status"], "success", "watch returned before the run finished: {v}");
    #[cfg(feature = "gitea")]
    assert_eq!(runs[0]["status"], "completed", "watch returned before the run finished: {v}");
    #[cfg(feature = "gitea")]
    assert_eq!(runs[0]["conclusion"], "success", "{v}");
    assert!(took >= Duration::from_secs(4), "a 5 s job was watched in {took:?}");

    assert!(
        watched.stderr.lines().any(|l| l.starts_with("ci.yml: ") && l.ends_with("→ success")),
        "a status transition into success was printed:\n{}",
        watched.stderr
    );
    assert!(watched.stdout.contains("success"), "{}", watched.stdout);
    assert!(!watched.stdout.contains("next:"), "{}", watched.stdout);
}

/// Wait until every job of run `id` is finished and `want` holds over them, answering the jobs.
///
/// A rerun keeps the run, so "finished" alone would be satisfied by the attempt that already
/// finished before the rerun was asked for; only the attempt numbers moving say a rerun ran, and
/// the ones that did *not* move say what it left alone.
#[cfg(feature = "forgejo")]
fn wait_for_jobs(
    p: &Pushed,
    id: i64,
    runner: &itest::runner::RunnerGuard<'_>,
    what: &str,
    want: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let started = Instant::now();
    loop {
        let jobs = p.jobs(id);
        let finished = !jobs.is_empty()
            && jobs.iter().all(|j| j["status"].as_str().is_some_and(itest::runner::is_finished));
        if finished && want(&jobs) {
            return jobs;
        }
        assert!(
            started.elapsed() < RUN_DEADLINE,
            "after {RUN_DEADLINE:?}, run {id} never reached {what}: {jobs:?}\nrunner logs:\n{}",
            runner.logs()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Every job of run `id` finished an attempt later than `after`.
#[cfg(feature = "forgejo")]
fn wait_for_attempt(
    p: &Pushed,
    id: i64,
    after: i64,
    runner: &itest::runner::RunnerGuard<'_>,
) -> Vec<Value> {
    wait_for_jobs(p, id, runner, &format!("an attempt after {after} for every job"), |jobs| {
        jobs.iter().all(|j| j["attempt"].as_i64().is_some_and(|a| a > after))
    })
}

/// The named job's `attempt`, or 0 when it is not listed.
#[cfg(feature = "forgejo")]
fn attempt_of(jobs: &[Value], name: &str) -> i64 {
    jobs.iter().find(|j| j["name"] == name).and_then(|j| j["attempt"].as_i64()).unwrap_or(0)
}

/// The named job's status, or `""` when it is not listed.
#[cfg(feature = "forgejo")]
fn status_of<'a>(jobs: &'a [Value], name: &str) -> &'a str {
    jobs.iter().find(|j| j["name"] == name).and_then(|j| j["status"].as_str()).unwrap_or("")
}

/// Forgejo v17 added a single-job read that carries the job's steps, and reruns of a whole run
/// and of one job. v16 had none of the three (`POST …/runs/{id}/rerun` was a router 404).
///
/// Bug this prevents: three commands that answer an empty `204` or a plausible job object while
/// doing nothing. So the job read is checked against the step list the route documents —
/// `0` is "Set up job", the last is "Complete job", the workflow's own step in between — and each
/// rerun is proved by the job's `attempt` moving and the job finishing again, read out of band.
#[cfg(feature = "forgejo")]
#[test]
fn a_finished_job_can_be_read_with_its_steps_and_rerun_with_or_without_its_run() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(raw: ["repoGetActionJob", "RerunActionRun", "repoRerunActionJob"]);
    let marker = unique_marker("rerun");
    let p =
        Pushed::new(inst, "ci-rerun", "feature-rerun", "[push]", &[("ok", &echo_unseen(&marker))]);
    let (owner, name) = (p.repo.owner.clone(), p.repo.name.clone());
    let runs = p.wait(1, runner);
    let run_id = id_of(&runs[0]);
    let jobs = p.jobs(run_id);
    assert_eq!(jobs.len(), 1, "one job was pushed: {jobs:?}");
    let job_id = jobs[0]["id"].as_i64().unwrap_or_else(|| panic!("a job id: {jobs:?}"));
    let job_arg = job_id.to_string();

    let got = inst.cli(["raw", "repo", "get-action-job", &owner, &name, &job_arg]);
    got.assert_ok("fjo raw repo get-action-job");
    let job = got.json();
    assert_eq!(job["id"], job_id, "{job}");
    assert_eq!(job["run_id"], run_id, "{job}");
    assert_eq!(job["status"], "success", "{job}");
    assert!(
        job["html_url"].as_str().is_some_and(|u| u.contains(&format!("/{owner}/{name}/actions/"))),
        "the job links to its page: {job}"
    );
    let steps =
        job["steps"].as_array().unwrap_or_else(|| panic!("a finished job has steps: {job}"));
    assert!(steps.len() >= 3, "set-up, the workflow's step, complete: {steps:?}");
    assert_eq!((&steps[0]["number"], &steps[0]["name"]), (&0.into(), &"Set up job".into()));
    let last = steps.last().expect("checked non-empty above");
    assert_eq!(last["name"], "Complete job", "{steps:?}");
    assert_eq!(last["number"], steps.len() - 1, "steps are numbered by position: {steps:?}");
    let first_attempt = job["attempt"].as_i64().unwrap_or_else(|| panic!("an attempt: {job}"));

    inst.cli(["raw", "run", "rerun", &owner, &name, &run_id.to_string()])
        .assert_ok("fjo raw run rerun on a finished run");
    let rerun = wait_for_attempt(&p, run_id, first_attempt, runner);
    assert_eq!(rerun[0]["status"], "success", "the rerun ran the job again: {rerun:?}");
    let second_attempt = rerun[0]["attempt"].as_i64().expect("checked by the wait");

    let job_id = rerun[0]["id"].as_i64().unwrap_or_else(|| panic!("a job id: {rerun:?}"));
    inst.cli(["raw", "repo", "rerun-action-job", &owner, &name, &job_id.to_string()])
        .assert_ok("fjo raw repo rerun-action-job on a finished job");
    let again = wait_for_attempt(&p, run_id, second_attempt, runner);
    assert_eq!(again[0]["status"], "success", "the job rerun ran the job again: {again:?}");
}

/// `fjo run rerun` in all three of its scopes, on one run with a passing and a failing job.
///
/// Bug this prevents: a scope that reruns the wrong jobs. Each step is proved by the jobs'
/// `attempt` numbers: the job a scope names moves on, and the job it does not name keeps its
/// number — so `--failed` rerunning everything, or `--job` rerunning the run, fails here.
#[cfg(feature = "forgejo")]
#[test]
fn run_rerun_reruns_only_the_failed_jobs_one_job_or_the_whole_run() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(
        porcelain: ["run rerun"],
        hits: [
            "ActionRun", "ListActionRunJobs", "repoGetActionJob", "repoRerunActionJob",
            "RerunActionRun",
        ],
    );
    let (marker_ok, marker_bad) = (unique_marker("rr-ok"), unique_marker("rr-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "run-rerun", "feature-rerun-scopes", "[push]", &as_refs(&jobs));
    let slug = p.slug();
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    let run = id.to_string();
    let first = p.jobs(id);
    assert_eq!((attempt_of(&first, "ok"), attempt_of(&first, "bad")), (1, 1), "{first:?}");

    // What was rerun is a TTY-only note, so the attempts are the evidence, not stderr.
    inst.cli(["run", "rerun", &run, "--failed", "-R", &slug]).assert_ok("fjo run rerun --failed");
    wait_for_jobs(&p, id, runner, "--failed rerunning bad alone", |j| {
        attempt_of(j, "bad") == 2 && attempt_of(j, "ok") == 1
    });

    inst.cli(["run", "rerun", &run, "--job", "ok", "-R", &slug])
        .assert_ok("fjo run rerun --job ok");
    wait_for_jobs(&p, id, runner, "--job rerunning ok alone", |j| {
        attempt_of(j, "ok") == 2 && attempt_of(j, "bad") == 2
    });

    inst.cli(["run", "rerun", &run, "-R", &slug]).assert_ok("fjo run rerun, the whole run");
    let last = wait_for_jobs(&p, id, runner, "the whole run rerunning both jobs", |j| {
        attempt_of(j, "ok") == 3 && attempt_of(j, "bad") == 3
    });
    assert_eq!((status_of(&last, "ok"), status_of(&last, "bad")), ("success", "failure"));
}

/// Bug this prevents: `gea ci watch` on a commit no workflow ever ran on exiting 0, which
/// `gea ci watch && gea pr merge` reads as green. It must give up after `--appear-timeout` with
/// `CiNoRuns`, exit 8, and say why.
#[cfg(feature = "gitea")]
#[test]
fn ci_watch_on_a_branch_with_no_workflow_gives_up_with_exit_8() {
    let inst = instance_or_skip!();
    let _runner = runner_or_skip!(inst);
    cover!(porcelain: ["ci watch"], hits: ["getWorkflowRuns", "repoGetBranch", "repoListPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "ci-none");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "no-ci", "README.txt", "no workflow here\n", "No CI");
    let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let slug = repo.slug();

    let started = Instant::now();
    let watched =
        inst.cli(["ci", "watch", "no-ci", "--appear-timeout", "2", "-i", "1", "-R", &slug]);
    watched.assert_code(8, "gea ci watch on a commit no workflow ran on");
    assert!(started.elapsed() >= Duration::from_secs(2), "it waited out --appear-timeout");
    watched.assert_says(&format!("no Actions run appeared for commit {}", &sha[..7]));
    watched.assert_says(&format!("gea ci watch no-ci -R {slug} --appear-timeout"));
    assert!(!watched.stdout.contains("next:"), "{}", watched.stdout);

    // `gea ci status` on the same commit: an empty listing, which is success.
    inst.cli(["ci", "status", "no-ci", "-R", &slug])
        .assert_ok("gea ci status on a commit with no runs")
        .assert_says("no Actions runs for");
}

/// Bug this prevents: the raw Actions operations that only mean something on a run that has
/// executed — reruns, attempts, a single job — being wired to the wrong route or shape and
/// nobody noticing, because without a runner there was never a finished run to call them on.
#[cfg(feature = "gitea")]
#[test]
fn raw_rerun_attempt_and_job_operations_work_on_an_executed_run() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(raw: [
        "getWorkflowJob", "getWorkflowRunAttempt", "listWorkflowRunAttemptJobs",
        "rerunFailedWorkflowRun", "rerunWorkflowJob", "ActionsGetWorkflow",
    ]);
    let (marker_ok, marker_bad) = (unique_marker("raw-ok"), unique_marker("raw-bad"));
    let jobs = ok_and_bad(&marker_ok, &marker_bad);
    let p = Pushed::new(inst, "ci-raw", "main", "[push]", &as_refs(&jobs));
    let (owner, name) = (p.repo.owner.clone(), p.repo.name.clone());
    let runs = p.wait(1, runner);
    let id = id_of(&runs[0]);
    let rid = id.to_string();
    let jobs = p.jobs(id);
    let bad = jobs.iter().find(|j| j["name"] == "bad").expect("job bad").clone();
    let bad_id = bad["id"].as_i64().expect("a job id").to_string();

    let job =
        inst.cli(["raw", "job", "view", &owner, &name, &bad_id]).assert_ok("raw job view").json();
    assert_eq!(job["name"], "bad", "{job}");
    assert_eq!(job["conclusion"], "failure", "{job}");
    assert_eq!(job["run_id"], id, "{job}");

    let attempt = inst
        .cli(["raw", "run", "attempt", &owner, &name, &rid, "1"])
        .assert_ok("raw run attempt")
        .json();
    assert_eq!(attempt["id"], id, "attempt 1 is the run as it first ran: {attempt}");
    assert_eq!(attempt["conclusion"], "failure", "{attempt}");

    let attempt_jobs = inst
        .cli(["raw", "run", "attempt-jobs", &owner, &name, &rid, "1"])
        .assert_ok("raw run attempt-jobs")
        .json();
    let names: Vec<&str> = attempt_jobs["jobs"]
        .as_array()
        .unwrap_or_else(|| panic!("a job list: {attempt_jobs}"))
        .iter()
        .filter_map(|j| j["name"].as_str())
        .collect();
    assert!(names.contains(&"ok") && names.contains(&"bad"), "{attempt_jobs}");

    let wf = inst
        .cli(["raw", "workflow", "view", &owner, &name, "ci.yml"])
        .assert_ok("raw workflow view")
        .json();
    assert!(wf["path"].as_str().unwrap_or_default().ends_with("ci.yml"), "{wf}");

    // Rerun the failed jobs, wait it out, then rerun one job by id and wait that out too. Each
    // must start the run again, which the run's attempt counter records. A rerun makes a new
    // attempt with new job rows (measured: jobs 1 and 2 become 3 and 4), and the per-job rerun
    // route only knows the current attempt's jobs, so `bad`'s id is read again in between.
    let attempt_of = |p: &Pushed| p.run(id)["run_attempt"].as_i64().unwrap_or(0);
    let wait_new_attempt = |p: &Pushed, last: i64, what: &str| {
        let deadline = Instant::now() + RUN_DEADLINE;
        while attempt_of(p) <= last {
            assert!(
                Instant::now() < deadline,
                "{what} exited 0 but run {id} never got a new attempt: {}",
                p.run(id)
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        p.wait(1, runner);
        attempt_of(p)
    };
    let first = attempt_of(&p);
    assert_eq!(first, 1, "{}", p.run(id));
    inst.cli(["raw", "run", "rerun-failed", &owner, &name, &rid]).assert_ok("raw run rerun-failed");
    let second = wait_new_attempt(&p, first, "raw run rerun-failed");

    let bad_now = p
        .jobs(id)
        .into_iter()
        .find(|j| j["name"] == "bad")
        .and_then(|j| j["id"].as_i64())
        .expect("job bad in the new attempt")
        .to_string();
    assert_ne!(bad_now, bad_id, "a rerun gives the job a new row");
    inst.cli(["raw", "run", "rerun-job", &owner, &name, &rid, &bad_now])
        .assert_ok("raw run rerun-job");
    wait_new_attempt(&p, second, "raw run rerun-job");
}

/// Poll a run out of band until `done` accepts it, panicking with the last state and the
/// runner's logs when it never does.
#[cfg(feature = "gitea")]
fn wait_run(
    p: &Pushed,
    id: i64,
    runner: &itest::runner::RunnerGuard<'_>,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let started = Instant::now();
    loop {
        let run = p.run(id);
        if done(&run) {
            return run;
        }
        assert!(
            started.elapsed() < RUN_DEADLINE,
            "run {id} never {what}; last seen: {run}\nrunner logs:\n{}",
            runner.logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The id of the first run on the pushed commit, once the server has created it.
#[cfg(feature = "gitea")]
fn first_run(p: &Pushed, runner: &itest::runner::RunnerGuard<'_>) -> i64 {
    let started = Instant::now();
    loop {
        let (code, body) = p.repo.api("GET", &format!("actions/runs?head_sha={}", p.sha), None);
        assert_eq!(code, 200, "{body}");
        let v: Value = serde_json::from_str(&body).expect("runs");
        if let Some(run) = v["workflow_runs"].as_array().and_then(|r| r.first()) {
            return id_of(run);
        }
        assert!(
            started.elapsed() < RUN_DEADLINE,
            "no run appeared for {}\nrunner logs:\n{}",
            p.sha,
            runner.logs()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Bug this prevents: Gitea 28's whole-run controls reaching the wrong route or decoding the
/// wrong shape — the log archive in particular is declared with no schema and only
/// `produces: application/zip`, which is the combination that once made a sibling route print
/// nothing (see `response_type` in `overrides.toml`).
///
/// Cancel and force-cancel are each driven against a run whose only step sleeps far past the
/// test, so the run cannot have finished on its own; the cancellation is read back through the
/// API. Approval needs a run from a first-time fork contributor, which the harness cannot
/// produce, so it is driven against a finished run and must be *refused* — by the route, with a
/// 4xx that is not a 404, which is what proves the path and method are right.
#[cfg(feature = "gitea")]
#[test]
fn whole_run_controls_cancel_force_cancel_approve_and_download_logs() {
    let inst = instance_or_skip!();
    let runner = runner_or_skip!(inst);
    cover!(raw: [
        "getWorkflowRunLogs",
        "cancelWorkflowRun",
        "forceCancelWorkflowRun",
        "approveWorkflowRun",
    ]);

    let marker = unique_marker("archive");
    let done =
        Pushed::new(inst, "run-ctl", "feature-done", "[push]", &[("quick", &echo_unseen(&marker))]);
    let id = id_of(&done.wait(1, runner)[0]);
    let run = id.to_string();
    let (owner, name) = (done.repo.owner.as_str(), done.repo.name.as_str());

    let archive = done._dir.path().join("logs.zip");
    let archive_arg = archive.display().to_string();
    inst.cli(["raw", "repo", "get-workflow-run-logs", owner, name, &run, "--output", &archive_arg])
        .assert_ok("gea raw repo get-workflow-run-logs");
    let bytes = std::fs::read(&archive).expect("the archive was written");
    assert!(bytes.starts_with(b"PK\x03\x04"), "not a zip archive: {} bytes", bytes.len());

    let approved = inst.cli(["raw", "repo", "approve-workflow-run", owner, name, &run]);
    assert!(!approved.ok(), "a finished run needs no approval:\n{}", approved.stdout);
    assert!(
        approved.stderr.contains("HTTP 4") && !approved.stderr.contains("HTTP 404"),
        "the route should refuse the approval, not be missing:\n{}",
        approved.stderr
    );

    for (prefix, command) in
        [("run-cancel", "cancel-workflow-run"), ("run-force", "force-cancel-workflow-run")]
    {
        let slow = Pushed::new(inst, prefix, "feature-slow", "[push]", &[("slow", "sleep 600")]);
        let id = first_run(&slow, runner);
        let run = id.to_string();
        inst.cli(["raw", "repo", command, &slow.repo.owner, &slow.repo.name, &run])
            .assert_ok(&format!("gea raw repo {command}"));
        let after = wait_run(&slow, id, runner, "was cancelled", |r| r["status"] == "completed");
        assert_eq!(after["conclusion"], "cancelled", "{command} left the run {after}");
    }
}
