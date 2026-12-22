//! The issue commands, and the pull request commands that do the same through the issue routes,
//! where what Forgejo answers decides what the command does.
//!
//! `live_issues.rs` covers the routes themselves through `fjo raw`, and one issue's whole life
//! through `fjo issue`.

use std::path::{Path, PathBuf};

use fjo_itest::{TestRepo, commit_and_push, cover, eventually, git, instance_or_skip};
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

/// Forgejo leaves the assignees and the due date of a locked issue as they are, for its owner too,
/// and answers with success; and of two labels of an exclusive scope it keeps the one added.
#[test]
fn an_edit_says_what_forgejo_left_as_it_was() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue edit", "pr edit"], hits: ["issueAddLabel", "issueRemoveLabel"]);
    let repo = TestRepo::create_initialized(inst, "leftout");
    let slug = repo.slug();
    let one = seed_issue(&repo, "one");
    let due = || read(&repo, &format!("issues/{one}"))["due_date"].clone();
    let edit = |flags: &[&str]| {
        inst.fjo(["issue", "edit", &one, "-R", &slug].iter().copied().chain(flags.iter().copied()))
    };
    edit(&["--deadline", "2030-05-06"]).assert_ok("issue edit --deadline");
    let first = due();
    inst.fjo(["issue", "lock", &one, "-r", "resolved", "-R", &slug]).assert_ok("issue lock");
    for flags in [&["--deadline", "2031-01-01"][..], &["--remove-deadline"]] {
        let run = edit(flags);
        assert!(!run.ok(), "{flags:?} on a locked issue: {}", run.stdout);
        assert!(run.stderr.contains("is locked"), "{}", run.stderr);
        assert_eq!(due(), first);
    }
    let owner = repo.owner.clone();
    let run = edit(&["--add-assignee", &owner, "--title", "new"]);
    assert!(!run.ok() && run.stderr.contains("issue unlock"), "{}", run.stderr);
    assert_eq!(read(&repo, &format!("issues/{one}"))["title"], "new");
    inst.fjo(["issue", "unlock", &one, "-R", &slug]).assert_ok("issue unlock");
    edit(&["--remove-deadline"]).assert_ok("issue edit --remove-deadline, unlocked");
    assert_eq!(due(), Value::Null);

    let scratch = Scratch::new("leftout");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "f\n", "add f");
    let pr = seed_pull(&repo, "feature", "main");
    for name in ["prio/high", "prio/low"] {
        let label = json!({"name": name, "color": "#ff0000", "exclusive": true});
        sent(&repo, "POST", "labels", &label);
    }
    let labels = || -> Vec<String> {
        let found = read(&repo, &format!("pulls/{pr}"))["labels"].clone();
        let name = |l: &Value| l["name"].as_str().expect("a name").to_owned();
        found.as_array().expect("a list").iter().map(name).collect()
    };
    for name in ["prio/low", "prio/high"] {
        inst.fjo(["pr", "edit", &pr, "--add-label", name, "-R", &slug]).assert_ok("pr edit");
        assert_eq!(labels(), [name]);
    }
    inst.fjo(["pr", "edit", &pr, "--remove-label", "prio/high", "-R", &slug]).assert_ok("pr edit");
    assert_eq!(labels(), [""; 0]);

    git(scratch.path(), &["push", "--quiet", "origin", "main:dev"]);
    let merged = eventually(std::time::Duration::from_secs(30), || {
        repo.api("POST", &format!("pulls/{pr}/merge"), Some(r#"{"Do":"merge"}"#));
        (read(&repo, &format!("pulls/{pr}"))["merged"] == true).then_some(())
    });
    assert!(merged.is_some(), "the pull request was not merged");
    let run = inst.fjo(["pr", "edit", &pr, "-B", "dev", "-R", &slug]);
    assert!(!run.ok() && run.stderr.contains("is merged already"), "{}", run.stderr);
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

/// The whole life of an attachment, on an issue, a pull request and a comment of a private
/// repository, whose files are read from the web root with the token.
#[test]
fn files_are_attached_downloaded_replaced_and_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "issue attachment list", "issue attachment upload", "issue attachment download",
        "issue attachment edit", "issue attachment delete", "issue create",
        "pr attachment list", "pr attachment upload", "pr attachment download",
        "pr attachment edit", "pr attachment delete"
    ]);
    let repo = TestRepo::create_initialized(inst, "attach");
    let slug = repo.slug();
    let scratch = Scratch::new("attach");
    let dir = scratch.path();
    repo.clone_to(dir);
    commit_and_push(dir, "feature", "f.txt", "f\n", "add f");
    let file = |name: &str, bytes: &[u8]| {
        std::fs::write(dir.join(name), bytes).expect("a file");
        dir.join(name).display().to_string()
    };
    let one = file("one two.zip", b"\x00\xff one");
    let log = file("run.log", b"first");
    let into = dir.join("got").display().to_string();
    let got = |name: &str| std::fs::read(dir.join("got").join(name)).expect("downloaded");
    let names = |path: &str| {
        let all = read(&repo, path);
        let mut names: Vec<String> = all
            .as_array()
            .expect("a list")
            .iter()
            .map(|a| a["name"].as_str().expect("a name").to_owned())
            .collect();
        names.sort();
        names
    };

    let made = inst.fjo([
        "issue",
        "create",
        "--title",
        "t",
        "-b",
        "x",
        "--attachment",
        &one,
        "-R",
        &slug,
        "--json",
        "number",
    ]);
    made.assert_ok("issue create --attachment");
    let n = made.json()["number"].to_string();
    let run = |args: &[&str]| {
        let args: Vec<&str> = args.iter().copied().chain(["-R", &slug]).collect();
        let out = inst.fjo(&args);
        out.assert_ok(&args.join(" "));
        out
    };
    let assets = format!("issues/{n}/assets");
    assert_eq!(names(&assets), ["one two.zip"]);
    run(&["issue", "attachment", "upload", &n, &log]);
    run(&["issue", "attachment", "download", &n, "-D", &into]);
    assert_eq!((got("one two.zip"), got("run.log")), (b"\x00\xff one".to_vec(), b"first".to_vec()));

    let refused = file("run.exe", b"MZ");
    let there = read(&repo, "issues").as_array().expect("a list").len();
    for args in [
        &["issue", "attachment", "upload", &n, &refused][..],
        &["issue", "create", "--title", "none", "-b", "x", "--attachment", &refused],
    ] {
        let refused = inst.fjo(args.iter().chain(&["-R", &slug]));
        assert_eq!(refused.code, Some(2), "{}", refused.stderr);
        refused.assert_says("ALLOWED_TYPES");
    }
    assert_eq!(read(&repo, "issues").as_array().expect("a list").len(), there, "no new issue");

    file("run.log", b"second");
    let taken = inst.fjo(["issue", "attachment", "upload", &n, &log, "-R", &slug]);
    assert_eq!(taken.code, Some(2), "{}", taken.stderr);
    run(&["issue", "attachment", "upload", &n, &log, "--clobber"]);
    assert_eq!(names(&assets), ["one two.zip", "run.log"], "one of each name");
    run(&["issue", "attachment", "download", &n, "run.log", "-D", &into, "--clobber"]);
    assert_eq!(got("run.log"), b"second");

    run(&["issue", "attachment", "edit", &n, "run.log", "--name", "old.log"]);
    let listed = run(&["issue", "attachment", "list", &n, "--json", "name,size"]).json();
    assert!(listed.to_string().contains(r#"{"name":"old.log","size":6}"#), "{listed}");
    run(&["issue", "attachment", "delete", &n, "old.log", "one two.zip", "--yes"]);
    assert!(names(&assets).is_empty());

    let pr = seed_pull(&repo, "feature", "main");
    let said = sent(&repo, "POST", &format!("issues/{pr}/comments"), &json!({"body": "x"}));
    let comment = said["id"].to_string();
    let on = ["--comment", &comment];
    run(&["pr", "attachment", "upload", &pr, &log]);
    run(&["pr", "attachment", "upload", &pr, &log, "--name", "c.log", on[0], on[1]]);
    assert_eq!(names(&format!("issues/{pr}/assets")), ["run.log"], "the comment's is not here");
    // The comment's own document has its files, which is how `--edit` knows what is there.
    let own = read(&repo, &format!("issues/comments/{comment}"));
    assert_eq!(own["assets"][0]["name"], "c.log");
    run(&["pr", "attachment", "download", &pr, "-D", &into, on[0], on[1]]);
    assert_eq!(got("c.log"), b"second");
    run(&["pr", "attachment", "edit", &pr, "c.log", "--name", "d.log", on[0], on[1]]);
    let listed = run(&["pr", "attachment", "list", &pr, on[0], on[1], "--jq", ".[].name"]);
    assert_eq!(listed.stdout.trim(), "d.log");
    run(&["pr", "attachment", "delete", "feature", "d.log", "--yes", on[0], on[1]]);
    let left = format!("issues/comments/{comment}/assets");
    assert!(names(&left).is_empty());
    let other = inst.fjo(["issue", "attachment", "list", &n, on[0], on[1], "-R", &slug]);
    assert_eq!(other.code, Some(2), "another issue's comment: {}", other.stderr);
}

/// Your last comment is found by who wrote it, and a comment by its id only on its own issue. A
/// review has an id among the comments, and Forgejo answers its deletion with a success.
#[test]
fn a_comment_is_edited_and_deleted_by_id_or_as_your_last() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue comment", "pr comment"]);
    let repo = TestRepo::create_initialized(inst, "comment");
    let slug = repo.slug();
    let scratch = Scratch::new("comment");
    let dir = scratch.path();
    repo.clone_to(dir);
    commit_and_push(dir, "feature", "f.txt", "f\n", "add f");
    let shot = dir.join("shot.png");
    std::fs::write(&shot, "png").expect("a file");
    let shot = shot.display().to_string();
    let (n, other) = (seed_issue(&repo, "talk"), seed_issue(&repo, "quiet"));
    let pr = seed_pull(&repo, "feature", "main");
    let run = |args: &[&str]| {
        let out = inst.fjo(args.iter().copied().chain(["-R", &slug]));
        out.assert_ok(&args.join(" "));
        out
    };
    let texts = |n: &str| {
        let all = read(&repo, &format!("issues/{n}/comments"));
        let all = all.as_array().expect("a list").iter();
        all.map(|c| c["body"].as_str().expect("a body").to_owned()).collect::<Vec<_>>()
    };

    let first =
        run(&["issue", "comment", &n, "-b", "one", "--json", "id"]).json()["id"].to_string();
    let second = ["issue", "comment", &n, "-b", "two", "--attachment", &shot, "--json", "assets"];
    assert_eq!(run(&second).json()["assets"][0]["name"], "shot.png");
    let edited = ["issue", "comment", &n, "--edit-last", "-b", "two, again", "--json", "assets"];
    assert_eq!(run(&edited).json()["assets"][0]["name"], "shot.png");
    run(&["issue", "comment", &n, "--edit", &first, "-b", "one, again"]);
    assert_eq!(texts(&n), ["one, again", "two, again"]);

    let elsewhere =
        inst.fjo(["issue", "comment", &other, "--delete", &first, "--yes", "-R", &slug]);
    assert_eq!(elsewhere.code, Some(2), "{}", elsewhere.stderr);
    run(&["issue", "comment", &n, "--delete-last", "--yes"]);
    assert_eq!(texts(&n), ["one, again"]);
    run(&["issue", "comment", &n, "--delete", &first, "--yes"]);
    assert!(texts(&n).is_empty());
    let none = inst.fjo(["issue", "comment", &n, "--delete-last", "--yes", "-R", &slug]);
    assert!(!none.ok());

    run(&["pr", "comment", "feature", "-b", "mine"]);
    run(&["pr", "comment", &pr, "--edit-last", "-b", "mine, again"]);
    assert_eq!(texts(&pr), ["mine, again"]);
    let review = json!({"event": "COMMENT", "body": "a review"});
    sent(&repo, "POST", &format!("pulls/{pr}/reviews"), &review);
    let events = read(&repo, &format!("issues/{pr}/timeline"));
    let review = events.as_array().expect("events").iter().find(|e| e["type"] == "review");
    let review = review.expect("the review")["id"].to_string();
    let refused = inst.fjo(["pr", "comment", &pr, "--delete", &review, "--yes", "-R", &slug]);
    assert_eq!(refused.code, Some(2), "{}", refused.stderr);
    refused.assert_says("is a review");
}

/// Forgejo splits the milestone filter at its commas, trims titles, takes a second milestone of
/// one title, and drops a milestone from the edit of somebody who may not set it.
#[test]
fn a_milestone_is_filled_listed_and_kept_the_only_one_of_its_title() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: [
            "milestone view", "milestone issue add", "milestone issue remove", "milestone create",
            "milestone edit", "milestone issues"
        ],
        hits: ["issueEditIssue", "issueListIssues"]
    );
    let repo = TestRepo::create_initialized(inst, "milestones");
    let slug = repo.slug();
    let scratch = Scratch::new("milestones");
    let dir = scratch.path();
    repo.clone_to(dir);
    commit_and_push(dir, "feature", "f.txt", "f\n", "add f");
    let (one, two) = (seed_issue(&repo, "one"), seed_issue(&repo, "two"));
    let pr = seed_pull(&repo, "feature", "main");
    let fjo = |args: &[&str]| inst.fjo(["milestone"].iter().chain(args).chain(&["-R", &slug]));
    let run = |args: &[&str]| {
        let out = fjo(args);
        out.assert_ok(&args.join(" "));
        out
    };
    let numbers = |args: &[&str]| {
        let args: Vec<&str> = args.iter().copied().chain(["--jq", "map(.number)|sort"]).collect();
        run(&args).json()
    };
    let json = |all: &[&String]| {
        Value::from(all.iter().map(|n| n.parse::<i64>().expect("a number")).collect::<Vec<_>>())
    };

    let title = "soon, or later";
    run(&["create", "  soon, or later ", "-s", "closed", "--description", "first"]);
    assert_eq!(fjo(&["create", title]).code, Some(2), "a second one");
    let made = ["create", title, "--update-existing", "-s", "open", "--json", "state,description"];
    assert_eq!(run(&made).json(), json!({"state": "open", "description": "first"}));

    run(&["issue", "add", title, &one, &pr]);
    // By its title, which is split into two that are not there, this lists the whole repository.
    assert_eq!(numbers(&["issues", title]), json(&[&one]));
    assert_eq!(numbers(&["issues", title, "--kind", "pulls"]), json(&[&pr]));
    assert_eq!(numbers(&["issues", title, "--kind", "all"]), json(&[&one, &pr]));
    // Forgejo counts them again in the background.
    let counted = eventually(std::time::Duration::from_secs(30), || {
        let shown = run(&["view", title, "--json", "open_issues"]).json();
        (shown == json!({"open_issues": 2})).then_some(())
    });
    assert!(counted.is_some(), "{}", run(&["view", title]).stdout);

    run(&["create", "next"]);
    assert_eq!(fjo(&["edit", "next", "--title", title]).code, Some(2), "a second one");
    run(&["issue", "add", "next", &one, &two]);
    run(&["issue", "remove", title, &one, &pr]);
    assert_eq!(numbers(&["issues", title, "--kind", "all"]), json!([]));
    assert_eq!(numbers(&["issues", "next", "--kind", "all"]), json(&[&one, &two]));
}

/// Forgejo takes the number in a milestone's path for an id and then for a title. So a deletion
/// that is sent twice deletes another milestone, which is why `milestone delete` sends it once.
#[test]
fn a_milestone_titled_with_the_id_of_another_survives_its_deletion() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["milestone delete"], hits: ["issueDeleteMilestone"]);
    let repo = TestRepo::create_initialized(inst, "milestone-ids");
    let slug = repo.slug();
    let titles = || {
        let args = ["milestone", "list", "--state", "all", "--jq", "map(.title)", "-R", &slug];
        inst.fjo(args).json()
    };
    let first = sent(&repo, "POST", "milestones", &json!({"title": "first"}))["id"].to_string();
    sent(&repo, "POST", "milestones", &json!({"title": first}));
    inst.fjo(["milestone", "delete", "first", "--yes", "-R", &slug]).assert_ok("deleted");
    assert_eq!(titles(), json!([first]), "the other one is there");
    assert_eq!(repo.api("DELETE", &format!("milestones/{first}"), None).0, 204);
    assert_eq!(titles(), json!([]), "and is what the same request deletes next");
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

/// Forgejo closes a pull request into a fork whose branch, in the repository forked from, is
/// deleted, and refuses to delete a protected branch.
#[test]
fn closing_a_pull_request_keeps_a_branch_that_a_fork_waits_for() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr close"], hits: ["listForks", "createFork"]);
    let repo = TestRepo::create_initialized(inst, "forked");
    let slug = repo.slug();
    let scratch = Scratch::new("forked");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "a.txt", "a\n", "add a");
    commit_and_push(scratch.path(), "ruled", "b.txt", "b\n", "add b");
    let (first, second) = (seed_pull(&repo, "feature", "main"), seed_pull(&repo, "ruled", "main"));
    let there = |branch: &str| repo.api("GET", &format!("branches/{branch}"), None).0 == 200;

    let org = format!("{}-forks", repo.name);
    let made = |path: &str, body: Value| {
        let (code, said) = inst.api("POST", path, Some(&body.to_string()));
        assert!((200..300).contains(&code), "{path}: HTTP {code}: {said}");
        serde_json::from_str::<Value>(&said).expect("JSON")
    };
    made("orgs", json!({"username": org}));
    let fork = made(&format!("repos/{slug}/forks"), json!({"organization": org}));
    let fork = fork["full_name"].as_str().expect("a name").to_owned();
    let into = json!({"title": "T", "head": format!("{}:feature", repo.owner), "base": "main"});
    let waiting = made(&format!("repos/{fork}/pulls"), into)["number"].to_string();
    let state = || {
        let (_, said) = inst.api("GET", &format!("repos/{fork}/pulls/{waiting}"), None);
        serde_json::from_str::<Value>(&said).expect("JSON")["state"].clone()
    };

    let kept = inst.fjo(["pr", "close", &first, "-d", "-R", &slug]);
    kept.assert_ok("pr close -d of a branch a fork waits for");
    kept.assert_says(&format!("would close {fork}#{waiting}"));
    assert!(there("feature") && state() == "open");

    sent(&repo, "POST", "branch_protections", &json!({"rule_name": "ruled"}));
    let kept = inst.fjo(["pr", "close", &second, "-d", "-R", &slug]);
    kept.assert_ok("pr close -d of a protected branch");
    kept.assert_says("is protected");
    assert!(there("ruled"));

    // What the check is for.
    let (code, said) = repo.api("DELETE", "branches/feature", None);
    assert_eq!(code, 204, "{said}");
    let closed =
        eventually(std::time::Duration::from_secs(30), || (state() == "closed").then_some(()));
    assert!(closed.is_some(), "deleting the branch closes the pull request in the fork");
    inst.api("DELETE", &format!("repos/{fork}"), None);
    inst.api("DELETE", &format!("orgs/{org}"), None);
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

/// What only the server can say: that it lists everything for a label or a milestone it does not
/// know, and answers a user it does not know with an error that does not name them.
#[test]
fn a_list_is_not_filtered_by_a_name_nobody_has() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue list", "pr list"]);
    let repo = TestRepo::create_initialized(inst, "filters");
    let slug = repo.slug();
    let (one, two) = (seed_issue(&repo, "one"), seed_issue(&repo, "two"));
    let label = sent(&repo, "POST", "labels", &json!({"name": "Bug", "color": "#ff0000"}));
    let milestone = sent(&repo, "POST", "milestones", &json!({"title": "v1, final"}));
    sent(&repo, "POST", &format!("issues/{one}/labels"), &json!({"labels": [label["id"]]}));
    sent(&repo, "PATCH", &format!("issues/{two}"), &json!({"milestone": milestone["id"]}));
    for ignored in ["labels=bug", "milestones=v9"] {
        let all = read(&repo, &format!("issues?type=issues&{ignored}"));
        assert_eq!(all.as_array().expect("a list").len(), 2, "{ignored} is ignored");
    }

    let list = |what: &str, flags: &[&str]| {
        inst.fjo([&[what, "list", "-R", &slug, "--jq", ".[].number"], flags].concat())
    };
    for (flags, found) in [
        (&["-l", "Bug"][..], &one),
        (&["-m", "v1, final"], &two),
        (&["-A", &inst.user, "-l", "Bug"], &one),
    ] {
        let run = list("issue", flags);
        run.assert_ok("issue list");
        assert_eq!(run.stdout.trim(), found, "{flags:?}");
    }
    for (what, flags, exit, says) in [
        ("issue", ["-l", "bug"], 2, "did you mean \"Bug\""),
        ("issue", ["-m", "v9"], 2, "v1, final"),
        ("issue", ["-A", "nobody-has-this"], 5, "nobody-has-this"),
        ("issue", ["-a", "nobody-has-this"], 5, "nobody-has-this"),
        ("issue", ["--mention", "nobody-has-this"], 5, "nobody-has-this"),
        ("issue", ["-S", "author:nobody-has-this"], 5, "nobody-has-this"),
        ("pr", ["-A", "nobody-has-this"], 5, "nobody-has-this"),
        ("pr", ["-a", "nobody-has-this"], 5, "nobody-has-this"),
    ] {
        let run = list(what, &flags);
        assert_eq!(run.code, Some(exit), "{what} {flags:?}: {}", run.stderr);
        assert!(run.stderr.contains(says) && run.stdout.is_empty(), "{flags:?}: {}", run.stderr);
    }
}

/// What only the server can say: that a due date made and one edited are the same instant, that a
/// dependency sent twice is refused, which `edit` therefore does not do, and that the pull request
/// route does not clear a milestone.
#[test]
fn a_due_date_a_branch_and_dependencies_are_set_and_cleared() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["issue create", "issue edit", "issue depends list", "pr create", "pr edit"]);
    let repo = TestRepo::create_initialized(inst, "meta");
    let slug = repo.slug();
    let (one, two) = (seed_issue(&repo, "one"), seed_issue(&repo, "two"));
    let number = |run: &fjo_itest::Run| {
        run.assert_ok("a create");
        let url = run.stdout.lines().find(|l| l.contains("://")).expect("a URL");
        url.rsplit('/').next().expect("a number").trim().to_owned()
    };
    let blockers = |n: &str| -> Vec<String> {
        let found = read(&repo, &format!("issues/{n}/dependencies"));
        found.as_array().expect("a list").iter().map(|i| i["number"].to_string()).collect()
    };
    let due = |n: &str| read(&repo, &format!("issues/{n}"))["due_date"].clone();

    let made = inst.fjo([
        "issue",
        "create",
        "--title",
        "x",
        "-b",
        "",
        "--deadline",
        "2030-05-06",
        "--ref",
        "main",
        "--blocked-by",
        &one,
        "--blocks",
        &two,
        "-R",
        &slug,
    ]);
    let made = number(&made);
    assert_eq!(blockers(&made), [one.as_str()]);
    assert_eq!(blockers(&two), [made.as_str()]);
    assert_eq!(read(&repo, &format!("issues/{made}"))["ref"], "main");
    let created = due(&made);
    inst.fjo(["issue", "edit", &made, "--deadline", "2030-05-06", "-R", &slug])
        .assert_ok("issue edit --deadline");
    assert_eq!(due(&made), created, "an edit and a create store one instant");

    let index = one.parse::<i64>().expect("a number");
    let again = json!({"index": index, "owner": repo.owner, "repo": repo.name});
    let path = format!("issues/{made}/dependencies");
    let (code, _) = repo.api("POST", &path, Some(&again.to_string()));
    assert_eq!(code, 500, "a second dependency on one issue");
    let edited = [
        "issue",
        "edit",
        &made,
        "--add-blocked-by",
        &one,
        "--remove-blocks",
        &two,
        "--add-blocked-by",
        &two,
        "--remove-deadline",
        "--remove-ref",
        "-R",
        &slug.to_uppercase(),
    ];
    // Spelled in capitals: a dependency names its repository, to the letter.
    inst.fjo(edited).assert_ok("issue edit");
    let mut now = blockers(&made);
    now.sort();
    let mut both = [one.clone(), two.clone()];
    both.sort();
    assert_eq!(now, both);
    assert_eq!((blockers(&two).len(), due(&made)), (0, Value::Null));
    assert_eq!(read(&repo, &format!("issues/{made}"))["ref"], "");

    let sha = read(&repo, "branches/main")["commit"]["id"].as_str().expect("an id").to_owned();
    inst.fjo(["issue", "edit", &made, "--ref", &sha, "-R", &slug]).assert_ok("a commit");
    assert_eq!(read(&repo, &format!("issues/{made}"))["ref"], sha.as_str());
    let none = inst.fjo(["issue", "edit", &made, "--ref", &"1".repeat(40), "-R", &slug]);
    assert_eq!(none.code, Some(2), "{}", none.stderr);

    // Of two labels of one exclusive scope Forgejo keeps the last, and says so in its answer alone.
    let ids = ["prio/low", "prio/high"].map(|name| {
        let label = json!({"name": name, "color": "#ff0000", "exclusive": true}).to_string();
        let (code, body) = repo.api("POST", "labels", Some(&label));
        assert_eq!(code, 201, "{body}");
        serde_json::from_str::<Value>(&body).expect("JSON")["id"].as_i64().expect("an id")
    });
    let path = format!("issues/{made}/labels");
    let (code, body) = repo.api("POST", &path, Some(&json!({"labels": ids}).to_string()));
    let kept: Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!((code, kept.as_array().map(Vec::len)), (200, Some(1)), "{kept}");
    let both = ["--add-label", "prio/low", "--add-label", "prio/high", "-R", &slug];
    let run = inst.fjo(["issue", "edit", &made].into_iter().chain(both));
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    inst.fjo(["issue", "edit", &made, "--add-label", "prio/low", "-R", &slug])
        .assert_ok("the other of the scope");

    let tracker = |on: bool| {
        let body = json!({"internal_tracker": {"enable_issue_dependencies": on}});
        let (code, said) = inst.api("PATCH", &format!("repos/{slug}"), Some(&body.to_string()));
        assert_eq!(code, 200, "{said}");
    };
    tracker(false);
    let count = || read(&repo, "issues?state=all").as_array().expect("a list").len();
    let before = count();
    for argv in [
        &["issue", "create", "--title", "y", "-b", "", "--blocked-by", &one, "-R", &slug][..],
        &["issue", "depends", "list", &made, "-R", &slug],
    ] {
        let run = inst.fjo(argv);
        assert!(run.stderr.contains("switched off"), "{argv:?}: {}", run.stderr);
    }
    assert_eq!(count(), before, "no issue is made without the dependency asked for");
    tracker(true);

    sent(&repo, "POST", "milestones", &json!({"title": "1.0"}));
    let scratch = Scratch::new("meta");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "f\n", "add f");
    let pr = inst.fjo([
        "pr",
        "create",
        "-B",
        "main",
        "-H",
        "feature",
        "--title",
        "p",
        "-b",
        "",
        "-m",
        "1.0",
        "--deadline",
        "2030-05-06",
        "--blocked-by",
        &one,
        "-R",
        &slug,
    ]);
    let pr = number(&pr);
    assert_eq!((blockers(&pr), due(&pr)), (vec![one.clone()], created));
    let milestone = |n: &str| read(&repo, &format!("pulls/{n}"))["milestone"].clone();
    assert_eq!(milestone(&pr)["title"], "1.0");
    sent(&repo, "PATCH", &format!("pulls/{pr}"), &json!({"milestone": 0}));
    assert_eq!(milestone(&pr)["title"], "1.0", "the pull request route leaves it");
    let cleared = [
        "pr",
        "edit",
        &pr,
        "-m",
        "",
        "--remove-deadline",
        "--remove-blocked-by",
        &one,
        "-R",
        &slug,
    ];
    inst.fjo(cleared).assert_ok("pr edit");
    assert_eq!((milestone(&pr), due(&pr), blockers(&pr).len()), (Value::Null, Value::Null, 0));
}

/// Forgejo writes every timestamp in its own zone, and the day of a due date is the one it has
/// there. In New York, whose clocks are an hour further on in summer than in winter, the end of a
/// day is the next one in UTC.
#[test]
fn a_due_date_is_the_day_that_was_asked_for_where_the_server_is() {
    let inst = match fjo_itest::in_new_york() {
        Ok(Some(i)) => i,
        // The tests above say why, and fail where an instance is required.
        Ok(None) => return,
        Err(e) => panic!("{e}"),
    };
    let repo = TestRepo::create_initialized(inst, "zone");
    let slug = repo.slug();
    let one = seed_issue(&repo, "one");
    let run = |args: &[&str]| {
        let out = inst.fjo(args.iter().copied().chain(["-R", &slug]));
        out.assert_ok(&args.join(" "));
        out.stdout
    };
    let written = |path: &str, field: &str| -> String {
        read(&repo, path)[field].as_str().expect("a timestamp").to_owned()
    };
    let created = written(&format!("issues/{one}"), "created_at");
    if std::env::var_os("FJO_TEST_HOST").is_none() {
        assert!(created.ends_with("-05:00") || created.ends_with("-04:00"), "{created}");
    }
    // Winter and summer, one of which has another offset than today.
    for day in ["2030-01-15", "2030-07-15"] {
        let made = run(&["issue", "create", "--title", "x", "-b", "", "--deadline", day]);
        let made = made.trim().rsplit('/').next().expect("a number").to_owned();
        run(&["issue", "edit", &one, "--deadline", day]);
        run(&["milestone", "create", day, "--deadline", day]);
        let stone = run(&["milestone", "view", day, "--json", "id", "--jq", ".id"]);
        for due in [
            written(&format!("issues/{made}"), "due_date"),
            written(&format!("issues/{one}"), "due_date"),
            written(&format!("milestones/{}", stone.trim()), "due_on"),
        ] {
            let late = due.starts_with(&format!("{day}T2"));
            assert!(late, "{due} is not the evening of {day}");
        }
        for shown in [run(&["issue", "view", &one]), run(&["milestone", "view", day])] {
            assert!(shown.contains("Due") && shown.contains(day), "{shown}");
        }
    }
}

/// Forgejo opens an issue for anybody who can read the repository, and leaves out what they may
/// not set without saying so.
#[test]
fn what_an_outsider_may_not_set_is_said() {
    let inst = instance_or_skip!();
    let repo = TestRepo::create_initialized(inst, "outsider");
    let (code, _) =
        inst.api("PATCH", &format!("repos/{}", repo.slug()), Some(r#"{"private":false}"#));
    assert_eq!(code, 200, "made public");
    sent(&repo, "POST", "labels", &json!({"name": "bug", "color": "#ff0000"}));
    let user = inst.scoped_user("outsider", &["write:issue", "read:repository", "read:user"]);
    let user = user.expect("a user");
    let slug = repo.slug();
    let made = inst.fjo_as(
        &user.token,
        [
            "issue",
            "create",
            "--title",
            "x",
            "-b",
            "",
            "-l",
            "bug",
            "--deadline",
            "2030-05-06",
            "-R",
            &slug,
        ],
    );
    made.assert_ok("issue create by somebody who cannot write");
    made.assert_says("without its labels, due date");
}
