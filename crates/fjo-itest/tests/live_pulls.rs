//! Pull requests, against a real Forgejo.
//!
//! The pull request group is the one where a `FakeTransport` test proves the least. Almost
//! everything here is a *relationship between two server-side facts* that a mock decides for
//! itself: a review is refused unless somebody other than the author files it, a review request is
//! refused unless the named account can already see the repository, `refs/pull/<n>/head` exists
//! only because the server publishes it, a scheduled auto-merge is invisible except in what a
//! second cancel answers, and "this repository runs no CI" arrives as a shape
//! (`{"state":"","statuses":null}`) that nobody would think to write into a fixture.
//!
//! Deliberately not repeated here: `porcelain.rs` already covers `pr create --fill`,
//! `pr merge --squash -d`, and the machine-output path of `pr view`/`pr status`; `agit.rs` covers
//! the AGit flow end to end. This file picks up where those stop — reviews, review comments,
//! requested reviewers, files and diffs, the edit/close/reopen lifecycle, branch updates, and the
//! merge pre-checks.

use std::path::{Path, PathBuf};

use fjo_itest::{Instance, ScopedUser, TestRepo, commit_and_push, cover, git, instance_or_skip};

// ---------------------------------------------------------------------------------- the fixtures

/// A scratch directory that cleans up after itself, for the tests that need a git checkout.
///
/// Copied rather than shared with `porcelain.rs`: the isolation rule for this suite is one file per
/// group, and a four-line helper is cheaper than a shared module every group has to agree on.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("fjo-itest-pulls-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Commit to a branch that already exists, without moving it.
///
/// [`commit_and_push`] uses `git checkout -B`, which *resets* the named branch to wherever HEAD
/// happens to be — right for creating a topic branch off `main`, catastrophic for adding a commit
/// to `main` while standing on a topic branch, which is exactly what the update-branch test needs.
fn commit_on(dir: &Path, branch: &str, file: &str, contents: &str, message: &str) {
    git(dir, &["checkout", "--quiet", branch]);
    std::fs::write(dir.join(file), contents).expect("write a file in the clone");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
    git(dir, &["push", "--quiet", "origin", branch]);
}

/// Clone `repo`, put `file` on a new `branch` off `main`, push it, and open a pull request.
///
/// The pull request is opened over the API rather than with `fjo pr create`, on purpose: a test of
/// reviews must fail when reviews break, not when creation does. The one test that *is* about
/// creation drives the command instead.
fn open_pull_request(
    repo: &TestRepo<'_>,
    dir: &Path,
    branch: &str,
    file: &str,
    title: &str,
) -> i64 {
    repo.clone_to(dir);
    commit_and_push(dir, branch, file, "first line\n", &format!("add {file}"));
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{title}","head":"{branch}","base":"main","body":"seed"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    let pr: serde_json::Value = serde_json::from_str(&body).expect("a pull request");
    pr["number"].as_i64().expect("a pull request number")
}

/// A second account with write access to `repo`.
///
/// Both halves are needed and neither is optional. Forgejo refuses a review of your own pull
/// request with a 422, so there has to be somebody else; and it refuses a review *request* naming
/// an account that cannot see the repository, which every test repository here is (private), so
/// that somebody has to be a collaborator. A mock has no opinion about either.
fn collaborator(inst: &Instance, repo: &TestRepo<'_>, prefix: &str) -> ScopedUser {
    let user = inst
        .scoped_user(prefix, &["write:repository", "read:user"])
        .unwrap_or_else(|e| panic!("could not mint a second account for {prefix}: {e}"));
    let (code, body) =
        repo.api("PUT", &format!("collaborators/{}", user.name), Some(r#"{"permission":"write"}"#));
    assert!(
        (200..300).contains(&code),
        "could not add {} as a collaborator: HTTP {code}: {body}",
        user.name
    );
    user
}

/// Poll `f` until it answers `Some`, for at most twenty seconds.
///
/// Not every write Forgejo acknowledges is visible in every projection of it immediately: a pull
/// request's `head.sha` moves synchronously while the commit list served for it is recomputed by a
/// background job. Polling is the honest way to wait for that — a fixed sleep is flaky on a loaded
/// runner and wasted on an idle one, and dropping the assertion would leave the operation untested.
fn eventually<T>(what: &str, f: impl FnMut() -> Option<T>) -> T {
    fjo_itest::eventually(std::time::Duration::from_secs(20), f)
        .unwrap_or_else(|| panic!("waited twenty seconds for {what} and it never happened"))
}

/// The pull request, straight from the server.
fn pull(repo: &TestRepo<'_>, index: i64) -> serde_json::Value {
    let (code, body) = repo.api("GET", &format!("pulls/{index}"), None);
    assert_eq!(code, 200, "reading #{index} back: {body}");
    serde_json::from_str(&body).expect("a pull request")
}

/// Every review on the pull request, as `(id, state, dismissed)`.
fn reviews(repo: &TestRepo<'_>, index: i64) -> Vec<(i64, String, bool)> {
    let (code, body) = repo.api("GET", &format!("pulls/{index}/reviews"), None);
    assert_eq!(code, 200, "listing reviews on #{index}: {body}");
    let list: Vec<serde_json::Value> = serde_json::from_str(&body).expect("an array of reviews");
    list.iter()
        .map(|r| {
            (
                r["id"].as_i64().unwrap_or_default(),
                r["state"].as_str().unwrap_or_default().to_owned(),
                r["dismissed"].as_bool().unwrap_or_default(),
            )
        })
        .collect()
}

/// The logins currently asked for a review, sorted so an assertion does not depend on order.
fn requested_reviewers(repo: &TestRepo<'_>, index: i64) -> Vec<String> {
    let pr = pull(repo, index);
    let mut names: Vec<String> = pr["requested_reviewers"]
        .as_array()
        .map(|a| a.iter().filter_map(|u| u["login"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    names.sort();
    names
}

// ------------------------------------------------------------------------------ create and amend

/// `pr create -l/-r` is three calls that a mock would let disagree: create, resolve the label names
/// to ids, and then a *separate* `POST …/requested_reviewers`, because `CreatePullRequestOption`
/// has no reviewers field at all.
///
/// The reviewer half is the one only a server can judge. Forgejo answers 422 when the account named
/// cannot see the repository, so a fixture that returns 201 for any login would hide the single
/// most likely way for this to be wrong in the field.
///
/// `--draft` is checked for the same reason: Forgejo has no draft column, so the flag is
/// implemented as a `WIP:` title prefix and `draft` comes back *derived by the server* from the
/// title it stored. Asserting both together is what proves the prefix we chose is one the server
/// actually recognises.
#[test]
fn creating_a_pull_request_attaches_the_label_and_the_reviewer_it_was_given() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr create"], hits: ["repoCreatePullRequest", "repoCreatePullReviewRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-create");
    let scratch = Scratch::new("create");
    let reviewer = collaborator(inst, &repo, "prcreatrev");

    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "hello\n", "add f.txt");

    let (code, body) =
        repo.api("POST", "labels", Some(r#"{"name":"needs-eyes","color":"00ff00"}"#));
    assert_eq!(code, 201, "creating the label: {body}");

    inst.fjo_in(
        scratch.path(),
        [
            "pr",
            "create",
            "--title",
            "a reviewed change",
            "-b",
            "please look",
            "--draft",
            "-l",
            "needs-eyes",
            "-r",
            &reviewer.name,
            "-H",
            "feature",
            "-B",
            "main",
            "-R",
            &repo.slug(),
        ],
    )
    .assert_ok("fjo pr create with a label, a reviewer and --draft");

    // Out of band: the command printing a URL is not evidence that anything was attached.
    let pr = pull(&repo, 1);
    assert_eq!(
        pr["title"], "WIP: a reviewed change",
        "--draft is a title prefix and nothing else: {pr}"
    );
    assert_eq!(pr["draft"], true, "the server must derive draft from the prefix we wrote: {pr}");
    let labels: Vec<&str> = pr["labels"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(labels, ["needs-eyes"], "the label name was not resolved to an id: {pr}");
    assert_eq!(
        requested_reviewers(&repo, 1),
        std::slice::from_ref(&reviewer.name),
        "the second call, POST …/requested_reviewers, did not happen or was refused: {pr}"
    );
}

/// The whole write side of a pull request's life, each step read back from the server.
///
/// Two things here are only observable against a real instance. `fjo pr edit` builds its patch body
/// by hand because [`forgejo_model::EditPullRequestOption`] cannot express an absent field — its
/// `labels: Vec<i64>` serialises to `[]`, which Forgejo reads as *remove every label* — so an edit
/// of the title alone must leave the labels alone, and only the server can say whether it did.
/// And `pr close -c` posts the comment *before* the close, so that a failed close never loses the
/// explanation; the comment must therefore exist even though the two are separate calls.
#[test]
fn editing_closing_and_reopening_a_pull_request_leaves_everything_else_alone() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoCreatePullRequest", "repoGetPullRequest"]);
    cover!(
        porcelain: ["pr edit", "pr close", "pr reopen", "pr comment", "pr view"],
        hits: ["repoEditPullRequest", "repoGetPullRequest", "issueCreateComment", "issueGetComments"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-cycle");
    let scratch = Scratch::new("cycle");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "hello\n", "add f.txt");

    let (code, body) = repo.api("POST", "labels", Some(r#"{"name":"keep-me","color":"0000ff"}"#));
    assert_eq!(code, 201, "creating the label: {body}");

    // Created through the generated operation, so the raw layer is exercised on the same object
    // the porcelain then edits.
    let created = inst.fjo([
        "raw",
        "repo",
        "create-pull-request",
        "-R",
        &repo.slug(),
        "--title",
        "original title",
        "--head",
        "feature",
        "--base",
        "main",
        "--body",
        "original body",
    ]);
    created.assert_ok("fjo raw repo create-pull-request");
    let index = created.json()["number"].as_i64().expect("a pull request number");

    inst.fjo(["pr", "edit", &index.to_string(), "--add-label", "keep-me", "-R", &repo.slug()])
        .assert_ok("fjo pr edit --add-label");
    inst.fjo(["pr", "edit", &index.to_string(), "--title", "a better title", "-R", &repo.slug()])
        .assert_ok("fjo pr edit --title");

    let pr = pull(&repo, index);
    assert_eq!(pr["title"], "a better title", "the title edit did not land: {pr}");
    let labels: Vec<&str> = pr["labels"]
        .as_array()
        .map(|a| a.iter().filter_map(|l| l["name"].as_str()).collect())
        .unwrap_or_default();
    assert_eq!(
        labels,
        ["keep-me"],
        "editing only the title must not send an empty label list, which Forgejo reads as \
         'remove every label': {pr}"
    );
    assert_eq!(
        pr["body"], "original body",
        "the body was not touched and must have survived: {pr}"
    );

    inst.fjo([
        "pr",
        "comment",
        &index.to_string(),
        "-b",
        "a standalone remark",
        "-R",
        &repo.slug(),
    ])
    .assert_ok("fjo pr comment");

    inst.fjo(["pr", "close", &index.to_string(), "-c", "superseded, closing", "-R", &repo.slug()])
        .assert_ok("fjo pr close -c");

    let closed = pull(&repo, index);
    assert_eq!(closed["state"], "closed", "the close did not land: {closed}");
    assert_eq!(closed["merged"], false, "closing must not merge: {closed}");

    let (code, body) = repo.api("GET", &format!("issues/{index}/comments"), None);
    assert_eq!(code, 200, "{body}");
    let comments: Vec<serde_json::Value> = serde_json::from_str(&body).expect("an array");
    let bodies: Vec<&str> = comments.iter().filter_map(|c| c["body"].as_str()).collect();
    assert!(
        bodies.contains(&"a standalone remark"),
        "fjo pr comment did not reach the server: {bodies:?}"
    );
    assert!(
        bodies.contains(&"superseded, closing"),
        "the explanation is posted before the close so a failed close cannot lose it, so it must \
         be there once the close succeeded: {bodies:?}"
    );

    // The human path, which `porcelain.rs` deliberately does not exercise (it asserts the machine
    // one). `-c` is the display flag that decides whether the comments are fetched at all.
    let viewed = inst.fjo(["pr", "view", &index.to_string(), "-c", "-R", &repo.slug()]);
    viewed.assert_ok("fjo pr view -c");
    viewed.assert_says("a better title");
    viewed.assert_says("a standalone remark");

    inst.fjo(["pr", "reopen", &index.to_string(), "-R", &repo.slug()]).assert_ok("fjo pr reopen");
    assert_eq!(pull(&repo, index)["state"], "open", "the reopen did not land");
}

/// `fjo pr ready` is a title edit and nothing else, because Forgejo has no draft field and no
/// `ready` endpoint — a pull request is a draft when its title carries a work-in-progress prefix.
///
/// That makes the round trip the only real test: `--undo` writes `WIP:` and the server must answer
/// `draft: true` for it, and stripping it must flip the flag back. A mock returning a hand-written
/// `draft` would pass whichever prefix we invented, including one this instance does not recognise.
#[test]
fn closing_with_the_branch_already_deleted_is_not_a_failure() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr close"], hits: ["repoDeleteBranch", "repoGetBranch"]);
    let repo = TestRepo::create_initialized(inst, "pr-close-twice");
    let scratch = Scratch::new("closetwice");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "close me");
    let close = ["pr", "close", &index.to_string(), "-d", "-R", &repo.slug()];

    inst.fjo(close).assert_ok("fjo pr close -d");
    let (code, _) = repo.api("GET", "branches/feature", None);
    assert_eq!(code, 404, "-d should have removed the head branch");

    inst.fjo(close).assert_ok("fjo pr close -d, with the branch gone");
}

#[test]
fn the_work_in_progress_prefix_is_the_only_thing_that_makes_a_pull_request_a_draft() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr ready"], hits: ["repoEditPullRequest", "repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-ready");
    let scratch = Scratch::new("ready");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "ready or not");

    assert_eq!(pull(&repo, index)["draft"], false, "a plain title is not a draft");

    inst.fjo(["pr", "ready", &index.to_string(), "--undo", "-R", &repo.slug()])
        .assert_ok("fjo pr ready --undo");
    let drafted = pull(&repo, index);
    assert_eq!(drafted["title"], "WIP: ready or not", "--undo must write the prefix: {drafted}");
    assert_eq!(
        drafted["draft"], true,
        "the server must recognise the prefix this build writes, or `pr ready` is fiction: \
         {drafted}"
    );

    inst.fjo(["pr", "ready", &index.to_string(), "-R", &repo.slug()]).assert_ok("fjo pr ready");
    let ready = pull(&repo, index);
    assert_eq!(ready["title"], "ready or not", "the prefix was not stripped: {ready}");
    assert_eq!(ready["draft"], false, "stripping the prefix must clear the flag: {ready}");

    // Idempotent: a second `ready` has nothing to do and must not fail or mangle the title.
    inst.fjo(["pr", "ready", &index.to_string(), "-R", &repo.slug()])
        .assert_ok("fjo pr ready on a pull request that is already ready");
    assert_eq!(pull(&repo, index)["title"], "ready or not", "a no-op edit changed the title");
}

// --------------------------------------------------------------------------------- list and merge

/// `-s merged` and `-s closed` are filtered **client-side**, because Forgejo's `state` is only
/// `open`/`closed`/`all`: a merged pull request is a closed one with `merged: true`. Passing
/// `merged` through to the API would return an empty list with no error at all.
///
/// So this asserts both halves against one repository holding one of each: the raw operation
/// showing that the server's `closed` really does include the merged one, and the porcelain
/// showing that it splits them. A mock cannot produce that overlap because the overlap is the
/// server's opinion.
#[test]
fn listing_pull_requests_separates_merged_from_merely_closed() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoListPullRequests", "repoMergePullRequest", "repoPullRequestIsMerged"]);
    cover!(porcelain: ["pr list"], hits: ["repoListPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-list");
    let scratch = Scratch::new("list");

    let merged = open_pull_request(&repo, scratch.path(), "to-merge", "m.txt", "gets merged");
    git(scratch.path(), &["checkout", "--quiet", "main"]);
    commit_and_push(scratch.path(), "to-close", "c.txt", "closed\n", "add c.txt");
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(r#"{"title":"gets closed","head":"to-close","base":"main","body":"seed"}"#),
    );
    assert_eq!(code, 201, "{body}");
    let closed: i64 =
        serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
            .as_i64()
            .expect("a number");

    // Before the merge the merge probe is a 404, which the taxonomy maps to exit 5. That is the
    // control for the assertion after it: exit 0 afterwards would otherwise prove nothing.
    inst.fjo([
        "raw",
        "repo",
        "pull-request-is-merged",
        "-R",
        &repo.slug(),
        "--index",
        &merged.to_string(),
    ])
    .assert_code(5, "fjo raw repo pull-request-is-merged on an open pull request");

    inst.fjo([
        "raw",
        "repo",
        "merge-pull-request",
        "-R",
        &repo.slug(),
        "--index",
        &merged.to_string(),
        "--do",
        "squash",
    ])
    .assert_ok("fjo raw repo merge-pull-request --do squash");

    inst.fjo([
        "raw",
        "repo",
        "pull-request-is-merged",
        "-R",
        &repo.slug(),
        "--index",
        &merged.to_string(),
    ])
    .assert_ok("fjo raw repo pull-request-is-merged after merging");

    let (_, body) = repo.api("PATCH", &format!("pulls/{closed}"), Some(r#"{"state":"closed"}"#));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["state"],
        "closed",
        "{body}"
    );

    // The server's own view: `closed` covers both, which is precisely why `-s merged` cannot be
    // passed through.
    let raw_closed =
        inst.fjo(["raw", "repo", "list-pull-requests", "-R", &repo.slug(), "--state", "closed"]);
    raw_closed.assert_ok("fjo raw repo list-pull-requests --state closed");
    let mut server_side: Vec<i64> = raw_closed
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .filter_map(|p| p["number"].as_i64())
        .collect();
    server_side.sort_unstable();
    let mut both = [merged, closed];
    both.sort_unstable();
    assert_eq!(
        server_side, both,
        "the API's `closed` must include the merged pull request; if it ever stops doing so, \
         `pr list -s merged` silently returns nothing"
    );

    let merged_rows =
        inst.fjo(["pr", "list", "-s", "merged", "-R", &repo.slug(), "--json", "number,title"]);
    merged_rows.assert_ok("fjo pr list -s merged");
    assert_eq!(
        numbers(&merged_rows.json()),
        [merged],
        "-s merged must keep only the merged one: {}",
        merged_rows.stdout
    );

    let closed_rows =
        inst.fjo(["pr", "list", "-s", "closed", "-R", &repo.slug(), "--json", "number,title"]);
    closed_rows.assert_ok("fjo pr list -s closed");
    assert_eq!(
        numbers(&closed_rows.json()),
        [closed],
        "-s closed must drop the merged one: {}",
        closed_rows.stdout
    );

    let all_rows = inst.fjo(["pr", "list", "-s", "all", "-R", &repo.slug(), "--json", "number"]);
    all_rows.assert_ok("fjo pr list -s all");
    let mut seen = numbers(&all_rows.json());
    seen.sort_unstable();
    assert_eq!(seen, both, "-s all must show both: {}", all_rows.stdout);

    // `--page` counts the rows that pass the client-side state filter: pages 1 and 2 of one row
    // each are the two pull requests, and `-s merged` (one match) has no second page.
    let page = |state: &str, n: &str| {
        let run = inst.fjo([
            "pr",
            "list",
            "-s",
            state,
            "-R",
            &repo.slug(),
            "-L",
            "1",
            "--page",
            n,
            "--json",
            "number",
        ]);
        run.assert_ok("fjo pr list --page");
        numbers(&run.json())
    };
    let mut paged = [page("all", "1"), page("all", "2")].concat();
    paged.sort_unstable();
    assert_eq!(paged, both, "pages 1 and 2 of one row each are the two pull requests");
    assert_eq!(page("merged", "1"), [merged]);
    assert!(page("merged", "2").is_empty(), "-s merged has one match, so no page 2");
}

/// The `number` column of a `--json` listing.
fn numbers(v: &serde_json::Value) -> Vec<i64> {
    v.as_array().expect("a JSON array").iter().filter_map(|row| row["number"].as_i64()).collect()
}

/// `--auto` is the one merge that is supposed to do nothing yet, and "nothing happened" is
/// indistinguishable from "the request was dropped" unless something else can see the schedule.
///
/// Nothing in the pull request object records it. The only observable is that cancelling it
/// succeeds **once**: `DELETE …/pulls/{n}/merge` answers 204 while a schedule exists and 404 when
/// none does. So the second cancel exiting 5 is the actual proof that the first one had something
/// to remove — and therefore that `--auto` scheduled rather than silently merging.
#[test]
fn an_auto_merge_leaves_the_pull_request_open_until_the_schedule_is_cancelled() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoCancelScheduledAutoMerge", "repoPullRequestIsMerged"]);
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-auto");
    let scratch = Scratch::new("auto");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "merge me later");

    inst.fjo(["pr", "merge", &index.to_string(), "--auto", "--squash", "-R", &repo.slug()])
        .assert_ok("fjo pr merge --auto --squash");

    let pr = pull(&repo, index);
    assert_eq!(
        pr["merged"], false,
        "--auto must schedule rather than merge, even with nothing to wait for: {pr}"
    );
    assert_eq!(pr["state"], "open", "a scheduled merge leaves the pull request open: {pr}");
    inst.fjo([
        "raw",
        "repo",
        "pull-request-is-merged",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
    ])
    .assert_code(5, "the merge probe on a pull request that is only scheduled");

    inst.fjo([
        "raw",
        "repo",
        "cancel-scheduled-auto-merge",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
    ])
    .assert_ok("fjo raw repo cancel-scheduled-auto-merge");

    inst.fjo([
        "raw",
        "repo",
        "cancel-scheduled-auto-merge",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
    ])
    .assert_code(
        5,
        "cancelling twice — the 404 is the only evidence the first cancel removed a real schedule",
    );
}

/// A change that reached the base branch outside Forgejo is recorded with the commit that landed
/// it.
///
/// `-s manually-merged` is the one style the server cannot carry out itself: it only records the
/// pull request as merged, by the commit given in `MergeCommitID`. Without that field Forgejo
/// refuses the request, so before `--commit` existed the style was unusable from `fjo`. The
/// read-back of `merge_commit_sha` is the proof that the id reached the server, not just the
/// command line.
#[test]
fn a_manually_merged_pull_request_records_the_commit_that_merged_it() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-manual");
    // Off by default, and the server refuses the style without it.
    let (code, body) = inst.api(
        "PATCH",
        &format!("repos/{}", repo.slug()),
        Some(r#"{"allow_manual_merge":true}"#),
    );
    assert_eq!(code, 200, "could not allow manual merges: {body}");
    let scratch = Scratch::new("manual");
    // A draft, on purpose: Forgejo's manual path skips every merge check, the work-in-progress one
    // included, so the merge succeeds and fjo must not warn that the draft would be refused.
    let index = open_pull_request(&repo, scratch.path(), "manual", "m.txt", "WIP: landed by hand");
    let head = git(scratch.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    // The merge, done outside Forgejo: a fast-forward of `main` to the pull request's head.
    git(scratch.path(), &["push", "--quiet", "origin", "manual:main"]);
    let number = index.to_string();

    // An id that is not in the repository is refused before the merge request.
    inst.fjo([
        "pr",
        "merge",
        &number,
        "-s",
        "manually-merged",
        "--commit",
        "0000000dead",
        "-R",
        &repo.slug(),
    ])
    .assert_code(2, "an unknown --commit")
    .assert_says("is not a commit");

    // A commit that exists but is not on the base branch: Forgejo refuses it with an empty reason.
    git(scratch.path(), &["commit", "--quiet", "--allow-empty", "-m", "elsewhere"]);
    let elsewhere = git(scratch.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    git(scratch.path(), &["push", "--quiet", "origin", "HEAD:refs/heads/elsewhere"]);
    let slug = repo.slug();
    let off_base = ["pr", "merge", &number, "-s", "manually-merged", "--commit", &elsewhere, "-R"];
    inst.fjo(off_base.iter().chain([&slug.as_str()]))
        .assert_code(1, "a --commit that is not on the base branch")
        .assert_says("is not on main");

    // Refused locally, before any request: the style has nothing to record without a commit,
    // and nothing to wait for with --auto.
    inst.fjo(["pr", "merge", &number, "-s", "manually-merged", "-R", &repo.slug()])
        .assert_code(2, "-s manually-merged without --commit")
        .assert_says("--commit");
    inst.fjo([
        "pr",
        "merge",
        &number,
        "-s",
        "manually-merged",
        "--commit",
        &head,
        "--auto",
        "-R",
        &repo.slug(),
    ])
    .assert_code(2, "-s manually-merged --auto")
    .assert_says("--auto");
    // And no -d: Forgejo deletes nothing on the manual path, and deleting the head any other way
    // skips the retargeting of pull requests stacked on it.
    inst.fjo([
        "pr",
        "merge",
        &number,
        "-s",
        "manually-merged",
        "--commit",
        &head,
        "-d",
        "-R",
        &repo.slug(),
    ])
    .assert_code(2, "-s manually-merged -d")
    // The command names this repository and branch.
    .assert_says("`fjo branch delete manual ")
    .assert_says(&format!("-R {}`", repo.slug()));
    let before = pull(&repo, index);
    assert_eq!(before["merged"], false, "the refusals sent nothing");
    assert_eq!(before["draft"], true, "the WIP prefix makes it a draft: {before}");

    // An abbreviated id: fjo expands it through the commits route before sending, so the
    // id on record is always the full one.
    let merged = inst.fjo([
        "pr",
        "merge",
        &number,
        "-s",
        "manually-merged",
        "--commit",
        &head[..10],
        "--debug",
        "-R",
        &repo.slug(),
    ]);
    merged.assert_ok("fjo pr merge -s manually-merged --commit");
    assert!(!merged.stderr.contains("is a draft"), "no draft warning: {}", merged.stderr);
    assert!(
        merged.stderr.contains(&format!("MergeCommitID {head}")),
        "the full id is what was sent: {}",
        merged.stderr
    );

    let pr = pull(&repo, index);
    assert_eq!(pr["merged"], true, "the pull request is recorded as merged: {pr}");
    assert_eq!(pr["merge_commit_sha"], head.as_str(), "by the commit given, in full: {pr}");
    let (code, body) = repo.api("GET", "branches/manual", None);
    assert_eq!(code, 200, "a manual merge leaves the head branch where it is: {body}");
}

/// Why `fjo` refuses `--auto` and `-d` with a manual merge, pinned against the server rather than
/// remembered: Forgejo's manual path records the merge and returns at once —
/// before the auto-merge schedule and before the branch deletion — whatever else the request
/// asks for.
#[test]
fn forgejo_records_a_manual_merge_at_once_and_deletes_no_branch_whatever_else_is_asked() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoMergePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-manual-raw");
    let (code, body) = inst.api(
        "PATCH",
        &format!("repos/{}", repo.slug()),
        Some(r#"{"allow_manual_merge":true}"#),
    );
    assert_eq!(code, 200, "could not allow manual merges: {body}");
    let scratch = Scratch::new("manual-raw");
    let index = open_pull_request(&repo, scratch.path(), "landed", "l.txt", "landed by hand");
    let head = git(scratch.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    git(scratch.path(), &["push", "--quiet", "origin", "landed:main"]);

    let (code, body) = repo.api(
        "POST",
        &format!("pulls/{index}/merge"),
        Some(&format!(
            r#"{{"Do":"manually-merged","MergeCommitID":"{head}",
                "merge_when_checks_succeed":true,"delete_branch_after_merge":true}}"#
        )),
    );
    assert_eq!(code, 200, "merged, not scheduled (a schedule answers 201): {body}");
    assert_eq!(pull(&repo, index)["merged"], true, "recorded at once, no schedule");
    let (code, body) = repo.api("GET", "branches/landed", None);
    assert_eq!(code, 200, "the server left the head branch in place: {body}");
}

// --------------------------------------------------------------------------------------- reviews

/// A review has to come from somebody else, and once it exists it can be taken out of the reckoning
/// and put back without being destroyed.
///
/// Forgejo answers `approve your own pull is not allowed` with a 422, so the self-review arm is a
/// genuine server rule that no `FakeTransport` test would ever discover — and the second account
/// with write access is the only way to reach the code path at all.
///
/// Dismissal is the part worth a round trip: the review keeps its `state` (`APPROVED`) and only its
/// `dismissed` flag moves, so a client that confused the two would look right in a fixture and be
/// wrong about whether the approval still counts.
#[test]
fn a_review_from_a_second_user_can_be_dismissed_and_restored_without_being_deleted() {
    let inst = instance_or_skip!();
    cover!(raw: [
        "repoListPullReviews",
        "repoGetPullReview",
        "repoDismissPullReview",
        "repoUnDismissPullReview",
        "repoDeletePullReview"
    ]);
    cover!(porcelain: ["pr review"], hits: ["repoCreatePullReview"]);
    let repo = TestRepo::create_initialized(inst, "pr-review");
    let scratch = Scratch::new("review");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "review me");
    let reviewer = collaborator(inst, &repo, "prreviewer");

    // The author cannot review their own work, and the message is the server's.
    let refused = inst.fjo(["pr", "review", &index.to_string(), "--approve", "-R", &repo.slug()]);
    assert!(
        !refused.ok(),
        "Forgejo refuses a self-review; accepting one here means the refusal was swallowed:\n{}\n{}",
        refused.stdout,
        refused.stderr
    );
    assert!(
        reviews(&repo, index).is_empty(),
        "a refused review must leave nothing behind: {:?}",
        reviews(&repo, index)
    );

    inst.fjo_as(
        &reviewer.token,
        ["pr", "review", &index.to_string(), "--approve", "-b", "ship it", "-R", &repo.slug()],
    )
    .assert_ok("fjo pr review --approve as the second account");

    let listed = inst.fjo([
        "raw",
        "repo",
        "list-pull-reviews",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
    ]);
    listed.assert_ok("fjo raw repo list-pull-reviews");
    let rows = listed.json();
    let rows = rows.as_array().expect("an array of reviews");
    assert_eq!(rows.len(), 1, "exactly one review should exist: {}", listed.stdout);
    let review_id = rows[0]["id"].as_i64().expect("a review id");
    assert_eq!(rows[0]["state"], "APPROVED", "{}", listed.stdout);
    assert_eq!(rows[0]["user"]["login"], reviewer.name.as_str(), "{}", listed.stdout);

    inst.fjo([
        "raw",
        "repo",
        "dismiss-pull-review",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
        "--id",
        &review_id.to_string(),
        "--message",
        "the branch moved under it",
    ])
    .assert_ok("fjo raw repo dismiss-pull-review");
    assert_eq!(
        reviews(&repo, index),
        [(review_id, "APPROVED".to_owned(), true)],
        "a dismissal sets `dismissed` and must NOT rewrite `state` — the approval still happened"
    );

    inst.fjo([
        "raw",
        "repo",
        "un-dismiss-pull-review",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
        "--id",
        &review_id.to_string(),
    ])
    .assert_ok("fjo raw repo un-dismiss-pull-review");
    assert_eq!(
        reviews(&repo, index),
        [(review_id, "APPROVED".to_owned(), false)],
        "un-dismissing must restore the review rather than file a new one"
    );

    let fetched = inst.fjo([
        "raw",
        "repo",
        "get-pull-review",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
        "--id",
        &review_id.to_string(),
    ]);
    fetched.assert_ok("fjo raw repo get-pull-review");
    assert_eq!(fetched.json()["body"], "ship it", "{}", fetched.stdout);

    inst.fjo([
        "raw",
        "repo",
        "delete-pull-review",
        "-R",
        &repo.slug(),
        "--index",
        &index.to_string(),
        "--id",
        &review_id.to_string(),
    ])
    .assert_ok("fjo raw repo delete-pull-review");
    assert!(reviews(&repo, index).is_empty(), "the review survived its own deletion");
}

/// A `PENDING` review is a draft: the line comments attached to it are held back until it is
/// submitted, and submitting is a *different* endpoint from creating.
///
/// This is the sequence with the most moving parts in the group and the least mock value. The
/// comment must name a path and a line that exist in the diff Forgejo computed — a fixture accepts
/// any path — and `comments_count` on the submitted review is the server's own count, which is the
/// only thing that proves the comment was attached to this review rather than filed loose.
#[test]
fn a_pending_review_holds_its_line_comments_until_it_is_submitted() {
    let inst = instance_or_skip!();
    cover!(raw: [
        "repoCreatePullReview",
        "repoCreatePullReviewComment",
        "repoGetPullReviewComments",
        "repoGetPullReviewComment",
        "repoSubmitPullReview",
        "repoDeletePullReviewComment"
    ]);
    let repo = TestRepo::create_initialized(inst, "pr-pending");
    let scratch = Scratch::new("pending");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "line notes");
    let reviewer = collaborator(inst, &repo, "prpendrev");
    let idx = index.to_string();

    let pending = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "create-pull-review",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--event",
            "PENDING",
            "--body",
            "still reading",
        ],
    );
    pending.assert_ok("fjo raw repo create-pull-review --event PENDING");
    let review_id = pending.json()["id"].as_i64().expect("a review id");
    assert_eq!(pending.json()["state"], "PENDING", "{}", pending.stdout);

    let comment = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "create-pull-review-comment",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
            "--body",
            "this line worries me",
            "--path",
            "f.txt",
            "--new-position",
            "1",
            "--old-position",
            "0",
        ],
    );
    comment.assert_ok("fjo raw repo create-pull-review-comment");
    let comment_json = comment.json();
    let comment_id = comment_json["id"].as_i64().expect("a comment id");
    assert_eq!(
        comment_json["pull_request_review_id"], review_id,
        "the comment must belong to the pending review, not to the pull request at large: {}",
        comment.stdout
    );
    assert!(
        comment_json["diff_hunk"].as_str().is_some_and(|h| h.contains("first line")),
        "the server anchors the comment in the diff it computed; an empty hunk means the path or \
         the position was not understood: {}",
        comment.stdout
    );

    let listed = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "get-pull-review-comments",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
        ],
    );
    listed.assert_ok("fjo raw repo get-pull-review-comments");
    let rows = listed.json();
    let rows = rows.as_array().expect("an array of comments");
    assert_eq!(rows.len(), 1, "the pending review should hold one comment: {}", listed.stdout);

    let one = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "get-pull-review-comment",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
            "--comment",
            &comment_id.to_string(),
        ],
    );
    one.assert_ok("fjo raw repo get-pull-review-comment");
    assert_eq!(one.json()["body"], "this line worries me", "{}", one.stdout);
    assert_eq!(one.json()["path"], "f.txt", "{}", one.stdout);

    let submitted = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "submit-pull-review",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
            "--event",
            "COMMENT",
            "--body",
            "finished reading",
        ],
    );
    submitted.assert_ok("fjo raw repo submit-pull-review");
    assert_eq!(
        submitted.json()["state"],
        "COMMENT",
        "submitting must move the review out of PENDING: {}",
        submitted.stdout
    );
    assert_eq!(
        submitted.json()["comments_count"],
        1,
        "the server's own count is what proves the line comment was carried into the submission: \
         {}",
        submitted.stdout
    );

    inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "delete-pull-review-comment",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
            "--comment",
            &comment_id.to_string(),
        ],
    )
    .assert_ok("fjo raw repo delete-pull-review-comment");

    let after = inst.fjo_as(
        &reviewer.token,
        [
            "raw",
            "repo",
            "get-pull-review-comments",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
            "--id",
            &review_id.to_string(),
        ],
    );
    after.assert_ok("fjo raw repo get-pull-review-comments after the delete");
    assert_eq!(
        after.json().as_array().map(Vec::len),
        Some(0),
        "the comment survived its own deletion: {}",
        after.stdout
    );
}

/// The inline-review loop the porcelain exists for: a reviewer leaves a line comment, the author
/// replies and resolves, and either side can reopen it — all by the ids `fjo pr threads` prints.
///
/// Forgejo 16 has no reply or resolve route in its API, so this is also the proof that the two
/// substitutes work: a reply is a comment added to the reviewer's review on the same line, and
/// resolving is the web UI's own `resolve_conversation` route through a signed-in web session. The mapping
/// to the thread's first comment is checked the same way as on Gitea — reopened through the
/// reply's id, resolved through the reply's URL, and read back from the *first* comment.
#[test]
fn a_line_comment_is_answered_resolved_and_reopened_through_any_comment_in_its_thread() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr threads", "pr reply", "pr resolve", "pr unresolve"],
        hits: [
            "repoCreatePullReview",
            "repoGetPullRequestFiles",
            "repoListPullReviews",
            "repoGetPullReviewComments",
            "repoCreatePullReviewComment"
        ]
    );
    let config = Scratch::new("web-threads");
    if !inst.sign_in_to_the_web(config.path()) {
        return;
    }
    let repo = TestRepo::create_initialized(inst, "pr-threads");
    let scratch = Scratch::new("threads");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "inline notes");
    let reviewer = collaborator(inst, &repo, "prthreadrev");
    let idx = index.to_string();
    let slug = repo.slug();
    let here = std::env::temp_dir();
    let config_dir = config.path().to_string_lossy().into_owned();
    let env = [("FJO_CONFIG_DIR", config_dir.as_str()), ("FJO_CREDENTIAL_STORE", "file")];
    let signed_in = |args: &[&str]| inst.fjo_env(&here, &env, args);

    let typo = inst.fjo_as(
        &reviewer.token,
        ["pr", "review", &idx, "--line", "g.txt:1=nobody would see this", "-R", &slug],
    );
    assert_eq!(typo.code, Some(2), "a path outside the diff must be refused:\n{}", typo.stderr);
    assert!(reviews(&repo, index).is_empty(), "the refused review was sent anyway");

    inst.fjo_as(
        &reviewer.token,
        ["pr", "review", &idx, "--line", "f.txt:1=this line worries me", "-R", &slug],
    )
    .assert_ok("fjo pr review --line with no verdict");
    let filed = reviews(&repo, index);
    assert_eq!(filed.len(), 1, "{filed:?}");
    assert_eq!(filed[0].1, "COMMENT", "inline comments alone make a comment review: {filed:?}");

    let threads = |extra: &[&str]| {
        let mut words = vec!["pr", "threads", &idx, "-R", &slug, "--json", "id,body,resolver"];
        words.extend_from_slice(extra);
        let run = inst.fjo(words);
        run.assert_ok("fjo pr threads --json");
        run.json().as_array().expect("an array of comments").clone()
    };
    let rows = threads(&[]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let root = rows[0]["id"].as_i64().expect("a comment id");
    assert_eq!(rows[0]["body"], "this line worries me");

    // The same thread by its review, and none by a review that is not this pull request's.
    let review = filed[0].0.to_string();
    assert_eq!(threads(&["--review", &review]), rows);
    let none = inst.fjo(["pr", "threads", &idx, "-R", &slug, "--review", "999999"]);
    assert_eq!(none.code, Some(5), "{}", none.stderr);

    // Resolving is a web route, so a token alone must fail with the remedy, not a bare status.
    let no_session = inst.fjo(["pr", "resolve", &idx, "--comment", &root.to_string(), "-R", &slug]);
    assert!(!no_session.ok(), "resolving without a web session cannot succeed");
    assert!(
        no_session.stderr.contains("auth login"),
        "the error must say how to get a session:\n{}",
        no_session.stderr
    );

    // The author answers and resolves in one step, naming the thread by its first comment.
    let reply = signed_in(&[
        "pr",
        "reply",
        &idx,
        "--to",
        &root.to_string(),
        "-b",
        "fixed, thanks",
        "--resolve",
        "-R",
        &slug,
    ]);
    reply.assert_ok("fjo pr reply --resolve");
    let reply_url = reply.stdout.trim().to_owned();
    assert!(reply_url.contains("#issuecomment-"), "the reply's URL is printed: {reply_url}");

    let rows = threads(&[]);
    assert_eq!(rows.len(), 2, "the reply joins the thread: {rows:?}");
    let reply_id = rows[1]["id"].as_i64().expect("the reply's id");
    let resolved = |rows: &[serde_json::Value]| !rows[0]["resolver"].is_null();
    assert!(resolved(&rows), "--resolve must resolve the first comment: {rows:?}");
    assert!(threads(&["--unresolved"]).is_empty(), "a resolved thread is filtered out");

    // The reply sits inside the reviewer's conversation on the page, not in one of its own.
    let page = signed_in(&["web", &format!("{slug}/pulls/{idx}/files")]);
    page.assert_ok("fjo web the files page");
    assert_eq!(
        page.stdout.matches(r#"class="conversation-holder""#).count(),
        1,
        "the reply must render inside the existing conversation"
    );

    // Reopened through the *reply's* id: the thread, not the reply, is what changes.
    signed_in(&["pr", "unresolve", &idx, "--comment", &reply_id.to_string(), "-R", &slug])
        .assert_ok("fjo pr unresolve through a reply");
    assert!(!resolved(&threads(&[])), "unresolving through a reply must reopen the thread");

    // And resolved again from a comment URL in the pull request's slot, which names both.
    signed_in(&["pr", "resolve", &reply_url, "-R", &slug]).assert_ok("fjo pr resolve by URL");
    assert!(resolved(&threads(&[])), "resolving through the reply's URL must resolve the thread");

    let human = inst.fjo(["pr", "threads", &idx, "-R", &slug]);
    human.assert_ok("fjo pr threads");
    assert!(human.stdout.contains("f.txt:1"), "{}", human.stdout);
    assert!(human.stdout.contains("resolved by"), "{}", human.stdout);
    assert!(human.stdout.contains("fixed, thanks"), "{}", human.stdout);

    let unknown = inst.fjo(["pr", "resolve", &idx, "--comment", "999999", "-R", &slug]);
    assert_eq!(unknown.code, Some(5), "an id outside the pull request:\n{}", unknown.stderr);
}

/// Forgejo records a comment's line as it was in the commit that wrote it, and shows a comment on
/// several lines under the last. `pr threads` gives the lines of the diff, and a reply lands in
/// the conversation.
#[test]
fn a_comment_on_lines_a_later_commit_moved_is_shown_where_the_diff_has_them() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr threads", "pr reply", "pr review view"], hits: ["repoCreatePullReviewComment"]);
    let repo = TestRepo::create_initialized(inst, "pr-range");
    let slug = repo.slug();
    let send = |method: &str, path: &str, body: serde_json::Value| {
        let (code, answer) = repo.api(method, path, Some(&body.to_string()));
        assert!((200..300).contains(&code), "{method} {path}: HTTP {code}: {answer}");
        serde_json::from_str::<serde_json::Value>(&answer).expect("JSON")
    };
    // `a` to `d`, and in a second commit two lines above them.
    let made = send(
        "POST",
        "contents/f.txt",
        serde_json::json!({"content": "YQpiCmMKZAo=", "new_branch": "topic", "message": "one"}),
    );
    send(
        "PUT",
        "contents/f.txt",
        serde_json::json!({"content": "eAp5CmEKYgpjCmQK", "branch": "topic", "message": "two",
            "sha": made["content"]["sha"]}),
    );
    let pr = serde_json::json!({"head": "topic", "base": "main", "title": "t"});
    let idx = send("POST", "pulls", pr)["number"].to_string();
    let on_c_and_d = serde_json::json!({"event": "COMMENT", "comments": [
        {"path": "f.txt", "new_position": 5, "extra_lines_count": 1, "body": "both"}]});
    let review = send("POST", &format!("pulls/{idx}/reviews"), on_c_and_d)["id"].to_string();

    let threads = |flags: &[&str]| {
        let argv = ["pr", "threads", &idx, "-R", &slug];
        let run = inst.fjo(argv.iter().copied().chain(flags.iter().copied()));
        run.assert_ok("fjo pr threads");
        run
    };
    let rows = threads(&["--json", "id,position"]).json();
    assert_eq!(rows[0]["position"], 3, "what Forgejo records: {rows}");
    let shown = threads(&[]).stdout;
    assert!(shown.starts_with("f.txt:5-6 "), "{shown}");
    let view = inst.fjo(["pr", "review", "view", &idx, "--review", &review, "-R", &slug]);
    view.assert_ok("fjo pr review view");
    assert!(view.stdout.contains("f.txt:5-6"), "{}", view.stdout);

    let root = rows[0]["id"].to_string();
    inst.fjo(["pr", "reply", &idx, "--to", &root, "-b", "yes", "-R", &slug]).assert_ok("a reply");
    let shown = threads(&[]).stdout;
    assert_eq!(shown.matches("unresolved").count(), 1, "one conversation: {shown}");
    assert!(shown.contains("yes"), "{shown}");
    let config = Scratch::new("web-range");
    if inst.sign_in_to_the_web(config.path()) {
        let config_dir = config.path().to_string_lossy().into_owned();
        let env = [("FJO_CONFIG_DIR", config_dir.as_str()), ("FJO_CREDENTIAL_STORE", "file")];
        let files = format!("{slug}/pulls/{idx}/files");
        let page = inst.fjo_env(&std::env::temp_dir(), &env, ["web", &files]);
        page.assert_ok("the files page");
        assert_eq!(page.stdout.matches(r#"class="conversation-holder""#).count(), 1);
    }
}

/// Review requests are a set on the pull request, and Forgejo refuses to add anyone who cannot see
/// the repository — 422, with nothing written.
///
/// The refusal arm is the reason this is a live test. Every test repository here is private, so an
/// account that exists but is not a collaborator is the ordinary mistake, and a mock answering 201
/// would let a broken `pr create -r` ship. The state is read back after the refusal precisely
/// because a partially-applied set would also return an error.
#[test]
fn a_review_request_is_refused_for_somebody_who_cannot_see_the_repository() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoCreatePullReviewRequests", "repoDeletePullReviewRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-reqrev");
    let scratch = Scratch::new("reqrev");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "who should look");
    let idx = index.to_string();
    let member = collaborator(inst, &repo, "prreqin");
    let outsider = inst
        .scoped_user("prreqout", &["read:user"])
        .expect("a second account that is deliberately not a collaborator");

    let refused = inst.fjo([
        "raw",
        "repo",
        "create-pull-review-requests",
        "-R",
        &repo.slug(),
        "--index",
        &idx,
        "--reviewers",
        &outsider.name,
    ]);
    assert!(
        !refused.ok(),
        "requesting a review from a non-collaborator on a private repository must fail:\n{}\n{}",
        refused.stdout,
        refused.stderr
    );
    assert!(
        requested_reviewers(&repo, index).is_empty(),
        "a refused request must write nothing: {:?}",
        requested_reviewers(&repo, index)
    );

    inst.fjo([
        "raw",
        "repo",
        "create-pull-review-requests",
        "-R",
        &repo.slug(),
        "--index",
        &idx,
        "--reviewers",
        &member.name,
    ])
    .assert_ok("fjo raw repo create-pull-review-requests for a collaborator");
    assert_eq!(
        requested_reviewers(&repo, index),
        std::slice::from_ref(&member.name),
        "the request did not reach the pull request's own record"
    );

    inst.fjo([
        "raw",
        "repo",
        "delete-pull-review-requests",
        "-R",
        &repo.slug(),
        "--index",
        &idx,
        "--reviewers",
        &member.name,
    ])
    .assert_ok("fjo raw repo delete-pull-review-requests");
    assert!(
        requested_reviewers(&repo, index).is_empty(),
        "withdrawing the request left it in place: {:?}",
        requested_reviewers(&repo, index)
    );
}

/// `requested_reviewers` keeps whoever gave a verdict, so a second request withdrawn from them
/// leaves them in it. The list of reviews is what says whether they are asked.
#[test]
fn a_review_asked_for_again_can_be_withdrawn_from_someone_who_approved() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr edit", "pr review"], hits: ["repoListPullReviews"]);
    let repo = TestRepo::create_initialized(inst, "pr-rereq");
    let scratch = Scratch::new("rereq");
    let idx = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "again").to_string();
    let member = collaborator(inst, &repo, "prrereq");
    let slug = repo.slug();
    let edit = |flag: &str| inst.fjo(["pr", "edit", &idx, flag, &member.name, "-R", &slug]);
    let asked = || {
        let list = inst.fjo(["pr", "review", "list", &idx, "-R", &slug, "--json", "state"]);
        list.assert_ok("the reviews");
        list.stdout.matches("REQUEST_REVIEW").count()
    };

    inst.fjo_as(&member.token, ["pr", "review", &idx, "--approve", "-b", "ok", "-R", &slug])
        .assert_ok("an approval");
    edit("--remove-reviewer").assert_ok("there is no request");
    edit("--add-reviewer").assert_ok("asked again");
    assert_eq!(asked(), 1);
    edit("--remove-reviewer").assert_ok("the request is withdrawn, the approval stays");
    assert_eq!(asked(), 0);
    assert_eq!(requested_reviewers(&repo, idx.parse().expect("a number")), [member.name]);

    // The author cannot review what they open: nothing is opened.
    let me = &inst.user;
    inst.fjo([
        "pr", "create", "-B", "main", "-H", "feature", "--title", "t", "-b", "", "-r", me, "-R",
        &slug,
    ])
    .assert_code(2, "the author as reviewer");
}

// ------------------------------------------------------------------- what the pull request touches

/// The three views of the same change — the file table, the diff, and the commits — have to agree,
/// and every one of them is computed by the server from the git history we pushed.
///
/// A mock supplies all three itself, so it can never catch the interesting failure: a per-file
/// line count that does not match the hunk, or a commit list that omits the commit the diff is of.
/// Two commits rather than one, so an off-by-one in the commit walk is visible.
#[test]
fn the_file_table_the_diff_and_the_commit_list_describe_the_same_change() {
    let inst = instance_or_skip!();
    cover!(raw: [
        "repoGetPullRequestFiles",
        "repoGetPullRequestCommits",
        "repoDownloadPullDiffOrPatch"
    ]);
    cover!(
        porcelain: ["pr files", "pr diff"],
        hits: ["repoGetPullRequestFiles", "repoDownloadPullDiffOrPatch"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-files");
    let scratch = Scratch::new("files");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "one.txt", "alpha\nbeta\n", "add one.txt");
    commit_and_push(scratch.path(), "feature", "two.txt", "gamma\n", "add two.txt");
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(r#"{"title":"two files","head":"feature","base":"main","body":"seed"}"#),
    );
    assert_eq!(code, 201, "{body}");
    let index = serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number");
    let idx = index.to_string();

    let files = inst.fjo([
        "pr",
        "files",
        &idx,
        "-R",
        &repo.slug(),
        "--json",
        "filename,status,additions,deletions",
    ]);
    files.assert_ok("fjo pr files --json");
    let table = files.json();
    let mut rows: Vec<(String, String, i64, i64)> = table
        .as_array()
        .expect("an array")
        .iter()
        .map(|f| {
            (
                f["filename"].as_str().unwrap_or_default().to_owned(),
                f["status"].as_str().unwrap_or_default().to_owned(),
                f["additions"].as_i64().unwrap_or_default(),
                f["deletions"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        [
            ("one.txt".to_owned(), "added".to_owned(), 2, 0),
            ("two.txt".to_owned(), "added".to_owned(), 1, 0),
        ],
        "the per-file line counts are the server's arithmetic over the commits we pushed: {}",
        files.stdout
    );

    // The generated operation must see exactly what the porcelain saw.
    let raw_files =
        inst.fjo(["raw", "repo", "get-pull-request-files", "-R", &repo.slug(), "--index", &idx]);
    raw_files.assert_ok("fjo raw repo get-pull-request-files");
    let mut raw_names: Vec<String> = raw_files
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .filter_map(|f| f["filename"].as_str().map(str::to_owned))
        .collect();
    raw_names.sort();
    assert_eq!(raw_names, ["one.txt", "two.txt"], "{}", raw_files.stdout);

    let names = inst.fjo(["pr", "diff", &idx, "--name-only", "-R", &repo.slug()]);
    names.assert_ok("fjo pr diff --name-only");
    let mut listed: Vec<&str> = names.stdout.lines().filter(|l| !l.is_empty()).collect();
    listed.sort_unstable();
    assert_eq!(
        listed,
        ["one.txt", "two.txt"],
        "--name-only walks the files endpoint and must agree with the table: {}",
        names.stdout
    );

    let diff = inst.fjo(["pr", "diff", &idx, "-R", &repo.slug()]);
    diff.assert_ok("fjo pr diff");
    for needle in ["diff --git a/one.txt b/one.txt", "@@ -0,0 +1,2 @@", "+alpha", "+gamma"] {
        assert!(diff.stdout.contains(needle), "the diff is missing {needle:?}: {}", diff.stdout);
    }

    // `.patch` is a different representation from the same endpoint, and the distinguishing
    // feature is the `git am` envelope a plain diff does not have.
    let patch = inst.fjo([
        "raw",
        "repo",
        "download-pull-diff-or-patch",
        "-R",
        &repo.slug(),
        "--index",
        &idx,
        "--diff-type",
        "patch",
    ]);
    patch.assert_ok("fjo raw repo download-pull-diff-or-patch patch");
    assert!(
        patch.stdout.starts_with("From "),
        "a patch must carry the `git am` envelope a diff does not: {}",
        patch.stdout
    );
    // One numbered message per commit: a patch is a mailbox, not a single blob, and collapsing
    // two commits into one message would make `git am` reproduce a history that is not this one.
    for subject in ["Subject: [PATCH 1/2] add one.txt", "Subject: [PATCH 2/2] add two.txt"] {
        assert!(
            patch.stdout.contains(subject),
            "the patch must carry {subject:?}: {}",
            patch.stdout
        );
    }

    let commits =
        inst.fjo(["raw", "repo", "get-pull-request-commits", "-R", &repo.slug(), "--index", &idx]);
    commits.assert_ok("fjo raw repo get-pull-request-commits");
    let messages: Vec<String> = commits
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .filter_map(|c| c["commit"]["message"].as_str().map(|m| m.trim().to_owned()))
        .collect();
    assert_eq!(
        messages,
        ["add two.txt", "add one.txt"],
        "both commits must be listed, newest first: {}",
        commits.stdout
    );
}

/// A diff is attacker-controlled text: anybody who can open a pull request chooses its contents,
/// and a terminal interprets what is written to it. An ESC sequence in a hunk can retitle the
/// window, hide output, or switch the character set.
///
/// Only a live test can prove this: the bytes have to survive a real `git push`, Forgejo's own diff
/// generation, and the HTTP round trip before they reach the sanitiser. A fixture containing an ESC
/// proves the sanitiser works on a string we chose, not on what a server hands back.
#[test]
fn an_escape_sequence_in_a_diff_is_neutralised_unless_it_is_asked_for() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr diff"], hits: ["repoDownloadPullDiffOrPatch"]);
    let repo = TestRepo::create_initialized(inst, "pr-escape");
    let scratch = Scratch::new("escape");
    repo.clone_to(scratch.path());
    commit_and_push(
        scratch.path(),
        "feature",
        "hostile.txt",
        "harmless\n\u{1b}[31mred\u{1b}[0m\n",
        "add hostile.txt",
    );
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(r#"{"title":"hostile diff","head":"feature","base":"main","body":"seed"}"#),
    );
    assert_eq!(code, 201, "{body}");
    let index = serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number");

    let args = ["pr", "diff", &index.to_string(), "-R", &repo.slug()];
    let terminal = [("FJO_FORCE_TTY", "100"), ("NO_COLOR", "1")];
    let safe = inst.fjo_env(scratch.path(), &terminal, args);
    safe.assert_ok("fjo pr diff");
    assert!(
        safe.stdout.contains("harmless"),
        "this test is pointless unless the diff really arrived: {}",
        safe.stdout
    );
    assert!(
        !safe.stdout.contains('\u{1b}'),
        "an ESC byte reached the terminal; the diff sanitiser is not running on what the server \
         sent"
    );
    assert!(
        safe.stdout.contains("^[[31m"),
        "the sequence must be shown as caret notation rather than dropped — a user reviewing a \
         change has to be able to see that it is there: {}",
        safe.stdout
    );

    let allowed = args.iter().copied().chain(["--allow-escape-sequences"]);
    let raw = inst.fjo_env(scratch.path(), &terminal, allowed);
    raw.assert_ok("fjo pr diff --allow-escape-sequences");
    assert!(
        raw.stdout.contains('\u{1b}'),
        "--allow-escape-sequences must actually turn the protection off, or the flag is a lie: {}",
        raw.stdout.escape_debug()
    );

    // A pipe is no terminal: `git apply` needs what git wrote.
    let piped = inst.fjo(args);
    piped.assert_ok("fjo pr diff, piped");
    assert_eq!(piped.stdout, raw.stdout, "a piped diff is the diff");
}

// ------------------------------------------------------------------------ the rest of the surface

/// `POST …/pulls/{n}/update` merges the base branch into the head, and the only proof it happened
/// is the head branch moving to a commit that was not pushed from here.
///
/// A mock cannot produce that commit: it is made by the server, in its own repository, out of two
/// histories it holds. The commit list is checked as well, because a merge that updated the branch
/// without the pull request noticing is the interesting half-failure.
#[test]
fn updating_a_pull_request_brings_the_base_branchs_commits_into_its_head() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoUpdatePullRequest", "repoGetPullRequestCommits"]);
    let repo = TestRepo::create_initialized(inst, "pr-update");
    let scratch = Scratch::new("update");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "needs a refresh");
    let idx = index.to_string();

    let before = pull(&repo, index);
    let before_sha = before["head"]["sha"].as_str().expect("a head sha").to_owned();

    // The base moves on underneath the pull request. `commit_on` rather than `commit_and_push`
    // because the latter would reset `main` onto the feature branch's tip.
    commit_on(scratch.path(), "main", "base.txt", "the base moved\n", "main moves on");

    inst.fjo([
        "raw",
        "repo",
        "update-pull-request",
        "-R",
        &repo.slug(),
        "--index",
        &idx,
        "--style",
        "merge",
    ])
    .assert_ok("fjo raw repo update-pull-request --style merge");

    let after = pull(&repo, index);
    let after_sha = after["head"]["sha"].as_str().expect("a head sha").to_owned();
    assert_ne!(
        before_sha, after_sha,
        "the update must move the head branch; it is the server that makes the merge commit, so \
         an unchanged sha means nothing happened: {after}"
    );

    // Polled rather than read once. Forgejo moves `head.sha` synchronously and recomputes the
    // commit list it serves from a background job, so the listing fetched in the same millisecond
    // as the update still describes the *old* head — a one-shot assertion here fails about half
    // the time, and a fixed sleep is either flaky on a loaded runner or wasted on an idle one.
    let listed = eventually("the commit list to catch up with the updated head", || {
        let run = inst.fjo([
            "raw",
            "repo",
            "get-pull-request-commits",
            "-R",
            &repo.slug(),
            "--index",
            &idx,
        ]);
        run.assert_ok("fjo raw repo get-pull-request-commits after the update");
        let rows = run.json().as_array().cloned().unwrap_or_default();
        (rows.len() == 2).then_some(rows)
    });
    assert_eq!(
        listed[0]["sha"].as_str(),
        Some(after_sha.as_str()),
        "the newest commit listed must be the head the pull request now points at: {listed:?}"
    );
    assert_eq!(
        listed[0]["parents"].as_array().map(Vec::len),
        Some(2),
        "`--style merge` must produce a real merge commit, with the base and the head as parents; \
         a single parent would mean the branch was rebased instead: {listed:?}"
    );
}

/// `GET /repos/{owner}/{repo}/pulls/{base}/{head}` puts two branch names into path *segments*, and
/// a branch name may legitimately contain a slash.
///
/// That makes it the sharpest encoding test in the group: `topic/slashy` has to leave as
/// `topic%2Fslashy` and be understood by the server as one segment rather than two. Getting it
/// wrong produces a 404 that looks exactly like "no such pull request", and no mock can tell the
/// difference because the mock is the one deciding what the path means.
#[test]
fn a_pull_request_is_findable_by_base_and_head_when_the_head_name_contains_a_slash() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoGetPullRequestByBaseHead"]);
    let repo = TestRepo::create_initialized(inst, "pr-basehead");
    let scratch = Scratch::new("basehead");
    let index = open_pull_request(&repo, scratch.path(), "topic/slashy", "s.txt", "slashy head");

    let found = inst.fjo([
        "raw",
        "repo",
        "get-pull-request-by-base-head",
        "-R",
        &repo.slug(),
        "--base",
        "main",
        "--head",
        "topic/slashy",
    ]);
    found.assert_ok("fjo raw repo get-pull-request-by-base-head with a slash in the head name");
    assert_eq!(
        found.json()["number"].as_i64(),
        Some(index),
        "the lookup found the wrong pull request: {}",
        found.stdout
    );
    assert_eq!(found.json()["head"]["ref"], "topic/slashy", "{}", found.stdout);

    // The control: a head that does not exist must be a clean 404 rather than a match on a prefix.
    inst.fjo([
        "raw",
        "repo",
        "get-pull-request-by-base-head",
        "-R",
        &repo.slug(),
        "--base",
        "main",
        "--head",
        "topic",
    ])
    .assert_code(5, "a base/head lookup for a branch that does not exist");
}

/// `GET …/pulls/pinned` is its own endpoint rather than a filter, so the only way to know it reads
/// the same pin an issue write sets is to set one and look.
///
/// The empty listing before the pin is the control: `[]` is also what a broken endpoint returns.
#[test]
fn only_a_pinned_pull_request_appears_in_the_pinned_listing() {
    let inst = instance_or_skip!();
    cover!(raw: ["repoListPinnedPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-pinned");
    let scratch = Scratch::new("pinned");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "pin me");

    let empty = inst.fjo(["raw", "repo", "list-pinned-pull-requests", "-R", &repo.slug()]);
    empty.assert_ok("fjo raw repo list-pinned-pull-requests before anything is pinned");
    assert_eq!(
        empty.json().as_array().map(Vec::len),
        Some(0),
        "nothing is pinned yet: {}",
        empty.stdout
    );

    // Pinned out of band: a pull request is pinned through the *issue* endpoint, which belongs to
    // another group's coverage. This test only claims the listing.
    let (code, body) = repo.api("POST", &format!("issues/{index}/pin"), None);
    assert!((200..300).contains(&code), "could not pin #{index}: HTTP {code}: {body}");

    let pinned = inst.fjo(["raw", "repo", "list-pinned-pull-requests", "-R", &repo.slug()]);
    pinned.assert_ok("fjo raw repo list-pinned-pull-requests");
    assert_eq!(
        numbers(&pinned.json()),
        [index],
        "the pinned listing must reflect the pin an issue write set: {}",
        pinned.stdout
    );

    let (code, body) = repo.api("DELETE", &format!("issues/{index}/pin"), None);
    assert!((200..300).contains(&code), "could not unpin #{index}: HTTP {code}: {body}");
    let after = inst.fjo(["raw", "repo", "list-pinned-pull-requests", "-R", &repo.slug()]);
    after.assert_ok("fjo raw repo list-pinned-pull-requests after unpinning");
    assert_eq!(
        after.json().as_array().map(Vec::len),
        Some(0),
        "the unpin was not reflected: {}",
        after.stdout
    );
}

/// A repository with no CI has not failed anything, and `fjo pr checks` must exit **0** for it.
///
/// This is the standing complaint the command was written against, and it is only reproducible
/// live because the shape Forgejo actually sends is one nobody would invent:
///
/// ```json
/// {"state":"","sha":"","total_count":0,"statuses":null}
/// ```
///
/// Three traps in one object. `statuses` is `null` rather than `[]`, so a non-tolerant decode
/// fails. `state` is the empty string, which is **not** a member of the specification's
/// `CommitStatusState` enum, so a strict enum decode fails — this build passes it through and says
/// so as a compatibility note. And a verdict read from `state` rather than from the statuses list
/// would have no arm to take. Exit 8 (pending) or exit 1 (failed) here would both be wrong, and
/// both are what a naive implementation produces.
#[test]
fn a_repository_with_no_ci_reports_no_checks_rather_than_a_failure() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr checks", "pr status"],
        hits: ["repoGetCombinedStatusByRef", "repoGetPullRequest"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-checks");
    let scratch = Scratch::new("checks");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "no ci here");
    let idx = index.to_string();

    inst.fjo(["pr", "checks", &idx, "-R", &repo.slug()])
        .assert_code(0, "fjo pr checks on a repository that runs no CI");

    let machine = inst.fjo([
        "pr",
        "checks",
        &idx,
        "-R",
        &repo.slug(),
        "--json",
        "state,statuses,total_count",
    ]);
    machine.assert_ok("fjo pr checks --json");
    let status = machine.json();
    assert_eq!(
        status["statuses"].as_array().map(Vec::len),
        Some(0),
        "a null `statuses` must decode to an empty list rather than failing: {}",
        machine.stdout
    );
    assert_eq!(
        status["state"], "",
        "Forgejo sends an empty `state` for a commit with no statuses, and a value outside the \
         specification's enum must survive as itself: {}",
        machine.stdout
    );
    assert_eq!(status["total_count"], 0, "{}", machine.stdout);

    let human = inst.fjo(["pr", "status", &idx, "-R", &repo.slug()]);
    human.assert_ok("fjo pr status");
    human.assert_says("none configured");
    human.assert_says("mergeable");
}

/// `pr checkout` fetches `refs/pull/<n>/head` from the **base** repository rather than the head
/// branch, which is the only route that works for a fork or an AGit pull request.
///
/// That ref is created by the server and exists nowhere in the clone until it is fetched, so this
/// cannot be faked: a `FakeGit` test proves only that the argv we assembled is the one we meant.
/// The upstream wiring is asserted too — for a same-repository pull request the local branch is
/// pointed at the *head branch*, not at the pull ref, because pushing to `refs/pull/<n>/head`
/// would be rejected and a push configuration that cannot work is worse than none.
#[test]
fn checking_out_a_pull_request_fetches_the_servers_pull_ref() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-checkout");
    let scratch = Scratch::new("checkout");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt", "check me out");
    let head_sha = pull(&repo, index)["head"]["sha"].as_str().expect("a head sha").to_owned();

    // Standing somewhere else, so the fetch has to create the branch rather than update the one
    // that is already checked out.
    git(scratch.path(), &["checkout", "--quiet", "main"]);

    inst.fjo_in(
        scratch.path(),
        ["pr", "checkout", &index.to_string(), "-b", "under-review", "-R", &repo.slug()],
    )
    .assert_ok("fjo pr checkout -b");

    assert_eq!(
        git(scratch.path(), &["rev-parse", "HEAD"]).trim(),
        head_sha,
        "the checkout must land on the commit the server says is the pull request's tip"
    );
    assert_eq!(
        git(scratch.path(), &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "under-review",
        "-b names the local branch"
    );
    assert_eq!(
        git(scratch.path(), &["config", "--get", "branch.under-review.merge"]).trim(),
        "refs/heads/feature",
        "a same-repository pull request is wired to its head branch, so a later `git push` works; \
         wiring it to refs/pull/<n>/head would give a push that the server always rejects"
    );

    // `--detach` is the read-only shape: it must leave no branch behind to clean up.
    git(scratch.path(), &["checkout", "--quiet", "main"]);
    inst.fjo_in(
        scratch.path(),
        ["pr", "checkout", &index.to_string(), "--detach", "-R", &repo.slug()],
    )
    .assert_ok("fjo pr checkout --detach");
    assert_eq!(
        git(scratch.path(), &["rev-parse", "HEAD"]).trim(),
        head_sha,
        "--detach must still land on the pull request's tip"
    );
    assert_eq!(
        git(scratch.path(), &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "HEAD",
        "--detach must leave a detached HEAD rather than a branch"
    );
}
