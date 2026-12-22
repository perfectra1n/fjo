//! The pull-request workflow around the server's own merge button, against a real Forgejo: head
//! updates, pins, deletion, reviews and their lifecycle, and what the commands do to a clone.

use std::path::Path;

use fjo_itest::{TestRepo, commit_and_push, cover, git, instance_or_skip};

// ---------------------------------------------------------------------------------- the fixtures

/// Clone `repo` into `dir`, put `file` on a new `branch` off `main`, push it, and open a pull
/// request over the API (a test of checks must not fail because `pr create` did).
fn open_pull_request(repo: &TestRepo<'_>, dir: &Path, branch: &str, file: &str) -> i64 {
    if !dir.join(".git").exists() {
        repo.clone_to(dir);
    }
    git(dir, &["checkout", "--quiet", "main"]);
    commit_and_push(dir, branch, file, "first line\n", &format!("add {file}"));
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{branch}","head":"{branch}","base":"main","body":"seed"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number")
}

/// The pull request, straight from the server.
fn pull(repo: &TestRepo<'_>, index: i64) -> serde_json::Value {
    let (code, body) = repo.api("GET", &format!("pulls/{index}"), None);
    assert_eq!(code, 200, "reading #{index} back: {body}");
    serde_json::from_str(&body).expect("a pull request")
}

fn head_sha(repo: &TestRepo<'_>, index: i64) -> String {
    pull(repo, index)["head"]["sha"].as_str().expect("a head sha").to_owned()
}

/// Commit to `branch` (which exists) without moving it elsewhere, and push it.
fn commit_on(dir: &Path, branch: &str, file: &str, contents: &str, message: &str) {
    git(dir, &["checkout", "--quiet", branch]);
    std::fs::write(dir.join(file), contents).expect("write a file in the clone");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
    git(dir, &["push", "--quiet", "origin", branch]);
}

/// `pr update-branch` merges the base into the head (a two-parent commit) and `--rebase`
/// replays the head onto it (one parent: the base's tip).
#[test]
fn update_branch_merges_and_rebases_base() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr update-branch"], hits: ["repoUpdatePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-update-branch");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let merged = open_pull_request(&repo, &clone, "by-merge", "m.txt");
    let rebased = open_pull_request(&repo, &clone, "by-rebase", "r.txt");
    commit_on(&clone, "main", "base.txt", "the base moved\n", "main moves on");
    let main_tip = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let parents = |sha: &str| -> Vec<String> {
        let (code, body) = repo.api("GET", &format!("git/commits/{sha}"), None);
        assert_eq!(code, 200, "{body}");
        let commit: serde_json::Value = serde_json::from_str(&body).expect("a commit");
        commit["parents"]
            .as_array()
            .expect("parents")
            .iter()
            .filter_map(|p| p["sha"].as_str().map(str::to_owned))
            .collect()
    };

    let slug = repo.slug();
    let before = head_sha(&repo, merged);
    inst.fjo(["pr", "update-branch", &merged.to_string(), "-R", &slug])
        .assert_ok("fjo pr update-branch");
    let after = head_sha(&repo, merged);
    assert_ne!(before, after, "the head must move");
    let again = inst.fjo(["pr", "update-branch", &merged.to_string(), "-R", &slug]);
    again.assert_ok("an up-to-date head is no failure");
    assert!(again.stderr.contains("already has everything in main"), "{}", again.stderr);
    assert_eq!(head_sha(&repo, merged), after, "and nothing moved");
    let merge_parents = parents(&after);
    assert_eq!(merge_parents.len(), 2, "a merge commit: {merge_parents:?}");
    assert!(merge_parents.contains(&main_tip), "{merge_parents:?} has {main_tip}");

    inst.fjo(["pr", "update-branch", &rebased.to_string(), "-R", &slug, "--rebase"])
        .assert_ok("fjo pr update-branch --rebase");
    let rebased_head = head_sha(&repo, rebased);
    assert_eq!(parents(&rebased_head), [main_tip], "replayed onto main's tip");
}

/// `pr pin` and `pr unpin` go through the issue routes on the pull request's number; `pr delete`
/// checks every target first, so a typo among them deletes nothing.
#[test]
fn pin_unpin_and_delete_a_pull_request() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr pin", "pr unpin", "pr delete"],
        hits: ["pinIssue", "unpinIssue", "issueDelete"]
    );
    let repo = TestRepo::create_initialized(inst, "prpin");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let n = index.to_string();

    inst.fjo(["pr", "pin", &n, "-R", &repo.slug()]).assert_ok("fjo pr pin");
    assert!(pull(&repo, index)["pin_order"].as_i64().unwrap_or(0) > 0, "pinned");
    inst.fjo(["pr", "pin", &n, "-R", &repo.slug()]).assert_ok("pinning twice is a no-op");
    inst.fjo(["pr", "unpin", &n, "-R", &repo.slug()]).assert_ok("fjo pr unpin");
    assert_eq!(pull(&repo, index)["pin_order"].as_i64(), Some(0), "unpinned");

    // The instance allows three. The fourth is refused by name, where Forgejo itself answers a
    // 500 that says nothing.
    let more: Vec<String> = ["two", "three", "four"]
        .iter()
        .map(|b| open_pull_request(&repo, &dir.path().join("clone"), b, b).to_string())
        .collect();
    for n in [&n, &more[0], &more[1]] {
        inst.fjo(["pr", "pin", n, "-R", &repo.slug()]).assert_ok("within the limit");
    }
    let refused = inst.fjo(["pr", "pin", &more[2], "-R", &repo.slug()]);
    refused.assert_code(1, "a fourth pin");
    assert!(refused.stderr.contains("unpin one first"), "{}", refused.stderr);
    // Past the last place is the last place, which is what is reported.
    let moved = inst.fjo(["pr", "pin", &n, "--position", "9", "-R", &repo.slug()]);
    moved.assert_ok("moving a pin");
    let place = pull(&repo, index)["pin_order"].as_i64().unwrap_or(0);
    assert!(moved.stdout.contains(&format!("to position {place}")), "{}", moved.stdout);

    inst.fjo(["pr", "delete", &n, "99999", "-R", &repo.slug(), "--yes"])
        .assert_code(5, "one missing target among two, with its not-found code");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 200, "nothing deleted");
    inst.fjo(["pr", "delete", &n, "-R", &repo.slug(), "--yes"]).assert_ok("fjo pr delete");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 404, "deleted");
}
