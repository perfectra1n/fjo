//! The issue commands, and the pull request commands that do the same through the issue routes,
//! where what Forgejo answers decides what the command does.
//!
//! `live_issues.rs` covers the routes themselves through `fjo raw`, and one issue's whole life
//! through `fjo issue`.

use std::path::{Path, PathBuf};

use fjo_itest::{TestRepo, commit_and_push, cover, git, instance_or_skip};
use serde_json::{Value, json};

/// A scratch directory that cleans up after itself, for the tests that need files or a checkout.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let name = format!("fjo-itest-issue-porcelain-{}-{tag}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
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

fn sent(repo: &TestRepo<'_>, method: &str, path: &str, body: &Value) -> Value {
    let (code, said) = repo.api(method, path, Some(&body.to_string()));
    assert!((200..300).contains(&code), "{method} {path}: HTTP {code}: {said}");
    serde_json::from_str(&said).unwrap_or(Value::Null)
}

fn read(repo: &TestRepo<'_>, path: &str) -> Value {
    let (code, said) = repo.api("GET", path, None);
    assert_eq!(code, 200, "{path}: {said}");
    serde_json::from_str(&said).expect("JSON")
}

fn seed_issue(repo: &TestRepo<'_>, title: &str) -> String {
    sent(repo, "POST", "issues", &json!({"title": title}))["number"].to_string()
}

fn seed_pull(repo: &TestRepo<'_>, head: &str, base: &str) -> String {
    let body = json!({"title": format!("{head} into {base}"), "head": head, "base": base});
    sent(repo, "POST", "pulls", &body)["number"].to_string()
}

/// Three facts of Forgejo's that a fake would only repeat: a lock without a reason is refused, a
/// second lock is a 409 without a body, and a pull request is locked by its number like an issue.
#[test]
fn a_conversation_is_locked_once_and_unlocked_once() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue lock", "issue unlock", "pr lock", "pr unlock"]);
    let repo = TestRepo::create_initialized(inst, "lock");
    let slug = repo.slug();
    let (one, two) = (seed_issue(&repo, "one"), seed_issue(&repo, "two"));
    let scratch = Scratch::new("lock");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "f\n", "add f");
    let pr = seed_pull(&repo, "feature", "main");
    let locked = |n: &str| read(&repo, &format!("issues/{n}"))["is_locked"] == true;

    let (code, _) = repo.api("PUT", &format!("issues/{one}/lock"), Some("{}"));
    assert_eq!(code, 422, "a lock without a reason");

    inst.fjo(["issue", "lock", &one, "-r", "too-heated", "-R", &slug]).assert_ok("issue lock");
    let (code, _) = repo.api("PUT", &format!("issues/{one}/lock"), Some(r#"{"reason":"x"}"#));
    assert_eq!(code, 409, "a second lock");
    let both = ["issue", "lock", &one, &two, "-r", "own words", "-R", &slug, "--json", "is_locked"];
    let both = inst.fjo(both);
    both.assert_ok("issue lock of one that is locked and one that is not");
    assert_eq!(both.json(), json!([{"is_locked": true}, {"is_locked": true}]));

    for _ in 0..2 {
        inst.fjo(["issue", "unlock", &one, &two, "-R", &slug]).assert_ok("issue unlock");
        assert!(!locked(&one) && !locked(&two));
    }

    inst.fjo(["pr", "lock", &pr, "-r", "resolved", "-R", &slug]).assert_ok("pr lock");
    assert!(locked(&pr));
    inst.fjo(["pr", "unlock", &pr, "-R", &slug]).assert_ok("pr unlock");
    assert!(!locked(&pr));
}

#[test]
fn several_issues_are_changed_and_a_pull_request_among_them_is_not() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue close", "issue reopen", "issue delete"]);
    let repo = TestRepo::create_initialized(inst, "several");
    let slug = repo.slug();
    let (one, two) = (seed_issue(&repo, "one"), seed_issue(&repo, "two"));
    let scratch = Scratch::new("several");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "f\n", "add f");
    let pr = seed_pull(&repo, "feature", "main");
    let state = |n: &str| read(&repo, &format!("issues/{n}"))["state"].clone();

    let refused = inst.fjo(["issue", "delete", &one, &pr, "--yes", "-R", &slug]);
    assert!(!refused.ok(), "a pull request was deleted as an issue");
    assert_eq!((state(&one), state(&pr)), (json!("open"), json!("open")));

    for (verb, now) in [("close", "closed"), ("close", "closed"), ("reopen", "open")] {
        inst.fjo(["issue", verb, &one, &two, "-R", &slug]).assert_ok(verb);
        assert_eq!((state(&one), state(&two)), (json!(now), json!(now)));
    }
    inst.fjo(["issue", "delete", &one, &two, "--yes", "-R", &slug]).assert_ok("issue delete");
    assert_eq!(repo.api("GET", &format!("issues/{two}"), None).0, 404);
}

/// Forgejo closes the open pull requests that have a deleted branch as their head or base, and a
/// closed one's `head.sha` follows its branch while `refs/pull/N/head` does not. Both are why
/// `pr close -d` keeps a branch.
#[test]
fn closing_a_pull_request_keeps_a_branch_that_is_still_in_use() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr close", "pr reopen"], hits: ["repoDeleteBranch"]);
    let repo = TestRepo::create_initialized(inst, "stack");
    let slug = repo.slug();
    let scratch = Scratch::new("stack");
    let dir = scratch.path();
    repo.clone_to(dir);
    commit_and_push(dir, "bottom", "a.txt", "a\n", "add a");
    commit_and_push(dir, "top", "b.txt", "b\n", "add b");
    let (bottom, top) = (seed_pull(&repo, "bottom", "main"), seed_pull(&repo, "top", "bottom"));
    let there = |branch: &str| repo.api("GET", &format!("branches/{branch}"), None).0 == 200;
    let state = |n: &str| read(&repo, &format!("pulls/{n}"))["state"].clone();

    let kept = inst.fjo(["pr", "close", &bottom, "-d", "-R", &slug]);
    kept.assert_ok("pr close -d of the bottom of a stack");
    kept.assert_says("was kept");
    assert_eq!((state(&bottom), state(&top)), (json!("closed"), json!("open")));
    assert!(there("bottom"));

    // New work on the branch after the close.
    git(dir, &["checkout", "--quiet", "bottom"]);
    std::fs::write(dir.join("c.txt"), "c\n").expect("write");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", "more"]);
    git(dir, &["push", "--quiet", "origin", "bottom"]);
    inst.fjo(["pr", "close", &top, "-d", "-R", &slug]).assert_ok("pr close -d of the top");
    assert!(!there("top"));
    let moved = inst.fjo(["pr", "close", &bottom, "-d", "-R", &slug]);
    moved.assert_ok("pr close -d of a closed one whose branch moved on");
    moved.assert_says("was kept");
    assert!(there("bottom"));

    // Back where it was closed, nothing stands in the way.
    git(dir, &["push", "--quiet", "--force", "origin", "bottom~1:bottom"]);
    inst.fjo(["pr", "close", &bottom, "-d", "-R", &slug]).assert_ok("pr close -d, at last");
    assert!(!there("bottom"));
}

/// Forgejo cuts a page first and leaves out what may not be seen after, and sends what is left of
/// the page as the total. Only a request without a page has the whole timeline.
#[test]
fn a_timeline_longer_than_a_page_is_shown_to_its_end() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue timeline", "pr timeline"], hits: ["issueGetCommentsAndTimeline"]);
    let repo = TestRepo::create_initialized(inst, "timeline");
    let slug = repo.slug();
    let one = seed_issue(&repo, "busy");
    for i in 0..60 {
        sent(&repo, "POST", &format!("issues/{one}/comments"), &json!({"body": format!("c{i}")}));
    }
    sent(&repo, "PATCH", &format!("issues/{one}"), &json!({"title": "very busy"}));
    inst.fjo(["issue", "close", &one, "-R", &slug]).assert_ok("issue close");

    let all = inst.fjo(["issue", "timeline", &one, "-R", &slug, "--json", "type"]).json();
    let all = all.as_array().expect("a list");
    assert_eq!(all.len(), 62, "{all:?}");
    assert_eq!(all[61], json!({"type": "close"}));
    let shown = inst.fjo(["issue", "timeline", &one, "-R", &slug]);
    shown.assert_says(r#"changed the title from "busy" to "very busy""#);

    let scratch = Scratch::new("timeline");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "f\n", "add f");
    let pr = seed_pull(&repo, "feature", "main");
    sent(&repo, "PATCH", &format!("issues/{pr}"), &json!({"body": format!("closes #{one}")}));
    let shown = inst.fjo(["issue", "timeline", &one, "-R", &slug]);
    shown.assert_says(&format!("referenced this from #{pr}, which closes it"));
    inst.fjo(["pr", "timeline", &pr, "-R", &slug]).assert_says("pushed 1 commit");
}
