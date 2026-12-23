//! The pull-request workflow around the server's own merge button, against a real Forgejo: head
//! updates, pins, deletion, reviews and their lifecycle, and what the commands do to a clone.

use std::path::Path;
use std::time::Duration;

use fjo_itest::{Instance, ScopedUser, TestRepo, commit_and_push, cover, git, instance_or_skip};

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

/// [`commit_and_push`] to #`index`'s head branch, once the server has moved `refs/pull/N/head`
/// there: it does that in the background, after the push has been answered.
fn push_to_the_head(dir: &Path, index: &str, file: &str, contents: &str) {
    commit_and_push(dir, "feature", file, contents, &format!("{file}: {contents}"));
    let head = git(dir, &["rev-parse", "HEAD"]);
    let pull_ref = format!("refs/pull/{index}/head");
    let moved = fjo_itest::eventually(Duration::from_secs(20), || {
        git(dir, &["ls-remote", "origin", &pull_ref]).starts_with(head.trim()).then_some(())
    });
    assert!(moved.is_some(), "{pull_ref} never reached {head}");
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
    assert_eq!(pull(&repo, index)["pin_order"].as_i64(), Some(3), "Forgejo itself takes 4");
    assert!(moved.stdout.contains("to position 3"), "{}", moved.stdout);

    inst.fjo(["pr", "delete", &n, "99999", "-R", &repo.slug(), "--yes"])
        .assert_code(5, "one missing target among two, with its not-found code");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 200, "nothing deleted");
    inst.fjo(["pr", "delete", &n, "-R", &repo.slug(), "--yes"]).assert_ok("fjo pr delete");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 404, "deleted");
}

/// Checking out the pull request you are already on, after its author pushed again, fast-forwards
/// the branch: `git fetch` will not write the checked-out branch, so fjo merges instead.
#[test]
fn pr_checkout_again_fast_forwards_the_current_branch() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prco-again");
    let clones = tempfile::tempdir().expect("a scratch directory");
    let author = clones.path().join("author");
    let reviewer = clones.path().join("reviewer");
    let index = open_pull_request(&repo, &author, "feature", "f.txt").to_string();

    repo.clone_to(&reviewer);
    inst.fjo_in(&reviewer, ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("the first fjo pr checkout");
    push_to_the_head(&author, &index, "f.txt", "2\n");
    let new_head = git(&author, &["rev-parse", "HEAD"]).trim().to_owned();
    inst.fjo_in(&reviewer, ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("fjo pr checkout again, on the checked-out branch");
    assert_eq!(git(&reviewer, &["rev-parse", "HEAD"]).trim(), new_head);
    assert_eq!(git(&reviewer, &["branch", "--show-current"]).trim(), "feature");

    // A local commit the pull request does not have is not thrown away.
    std::fs::write(reviewer.join("mine.txt"), "mine\n").expect("write a file");
    git(&reviewer, &["add", "-A"]);
    git(
        &reviewer,
        &[
            "-c",
            "user.email=r@example.invalid",
            "-c",
            "user.name=r",
            "commit",
            "--quiet",
            "-m",
            "mine",
        ],
    );
    push_to_the_head(&author, &index, "f.txt", "3\n");
    inst.fjo_in(&reviewer, ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_code(2, "a diverged checked-out branch");
}

/// Forgejo takes a push to `refs/heads/-f` and a pull request from it. A checkout of that must not
/// become `git checkout -f`, which throws uncommitted work away.
#[test]
fn a_head_branch_called_like_an_option_costs_no_work() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-option-name");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "main", "kept", "1\n", "a file");
    git(&clone, &["checkout", "--quiet", "--detach"]);
    std::fs::write(clone.join("new"), "1\n").expect("write a file");
    git(&clone, &["add", "new"]);
    git(&clone, &["commit", "--quiet", "-m", "a change"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:refs/heads/-f"]);
    git(&clone, &["checkout", "--quiet", "main"]);
    let index = open_from(&repo, "-f", "an odd branch");
    assert_eq!(pull(&repo, index)["head"]["ref"], "-f", "Forgejo takes the name");

    std::fs::write(clone.join("kept"), "mine\n").expect("an edit");
    let n = index.to_string();
    let slug = repo.slug();
    inst.fjo_in(&clone, ["pr", "checkout", &n, "-R", &slug]).assert_ok("fjo pr checkout");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), format!("pr/{n}"));
    let kept = std::fs::read_to_string(clone.join("kept")).expect("the edited file");
    assert_eq!(kept, "mine\n", "the edit is still there");
}

/// A checkout is refused while git is in the middle of a merge here, and a new worktree is not. A
/// `post-checkout` hook that fails is no failed checkout: the branch gets its upstream and is found
/// again. Commits made on the detached HEAD it leaves are named.
#[test]
fn a_checkout_minds_what_is_going_on_in_the_clone() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout", "pr view"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prco-amid");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let slug = repo.slug();
    let index = open_pull_request(&repo, &clone, "feature", "f.txt").to_string();
    git(&clone, &["checkout", "--quiet", "--detach", "main"]);
    git(&clone, &["branch", "--quiet", "-D", "feature"]);
    git(&clone, &["commit", "--quiet", "--allow-empty", "-m", "made on no branch"]);
    let made = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&clone, &["merge", "--quiet", "--no-ff", "--no-commit", "origin/feature"]);

    let checkout = |extra: &[&str]| {
        let argv = [&["pr", "checkout", index.as_str(), "-R", slug.as_str()], extra].concat();
        inst.fjo_in(&clone, argv)
    };
    for extra in [&[][..], &["-f"], &["--detach"]] {
        let refused = checkout(extra);
        refused.assert_code(2, "in the middle of a merge");
        assert!(refused.stderr.contains("a merge is in progress here"), "{}", refused.stderr);
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]).trim(), made, "HEAD stays");
    }
    let beside = dir.path().join("beside").display().to_string();
    checkout(&["-b", "beside", "--worktree", &beside]).assert_ok("a worktree of its own");
    git(&clone, &["merge", "--abort"]);

    let hook = clone.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().expect("a directory")).expect("the hooks directory");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("write the hook");
    let mut mode = std::fs::metadata(&hook).expect("the hook").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(&hook, mode).expect("make it run");
    let out = checkout(&[]);
    out.assert_ok("a checkout whose hook fails");
    assert!(out.stderr.contains("the checkout was made"), "{}", out.stderr);
    assert!(out.stderr.contains(&format!("git branch NAME {made}")), "{}", out.stderr);
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "feature");
    assert_eq!(git(&clone, &["config", "branch.feature.merge"]).trim(), "refs/heads/feature");
}

/// Bug this prevents: `fjo pr checkout` (a fast-forward, and `-f`'s reset) silently replacing an
/// ignored local file that the pull request starts tracking. Real git decides what is ignored,
/// so this runs against a real clone.
#[test]
fn pr_checkout_refuses_to_overwrite_an_ignored_file_the_head_tracks() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prco-ignored");
    let clones = tempfile::tempdir().expect("a scratch directory");
    let author = clones.path().join("author");
    let reviewer = clones.path().join("reviewer");
    let index = open_pull_request(&repo, &author, "feature", "f.txt").to_string();

    repo.clone_to(&reviewer);
    inst.fjo_in(&reviewer, ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("the first fjo pr checkout");
    let exclude = reviewer.join(".git/info/exclude");
    std::fs::write(&exclude, "local.toml\n").expect("ignore local.toml");
    let mine = reviewer.join("local.toml");
    std::fs::write(&mine, "mine\n").expect("write the ignored file");

    push_to_the_head(&author, &index, "local.toml", "theirs\n");
    let slug = repo.slug();
    for extra in [None, Some("-f")] {
        let mut argv = vec!["pr", "checkout", index.as_str(), "-R", slug.as_str()];
        argv.extend(extra);
        inst.fjo_in(&reviewer, argv).assert_code(2, "an ignored file in the way");
        assert_eq!(std::fs::read_to_string(&mine).expect("still there"), "mine\n", "{extra:?}");
    }

    std::fs::remove_file(&mine).expect("move it aside");
    inst.fjo_in(&reviewer, ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("nothing in the way any more");
    assert_eq!(std::fs::read_to_string(&mine).expect("the head's"), "theirs\n");
}

/// An account of its own with a fork of `repo`, and a pull request from the fork's `branch`, which
/// has one commit more than `main`.
fn pull_request_from_a_fork(
    inst: &Instance,
    repo: &TestRepo<'_>,
    prefix: &str,
    branch: &str,
) -> (ScopedUser, i64) {
    let author = inst
        .scoped_user(prefix, &["write:repository", "read:user"])
        .unwrap_or_else(|e| panic!("could not mint a second account: {e}"));
    let as_author = |method: &str, path: &str, body: &str| {
        let (code, answer) = inst.api_as(&author.token, method, path, Some(body));
        assert!((200..300).contains(&code), "{method} {path}: HTTP {code}: {answer}");
        answer
    };
    let access = format!("collaborators/{}", author.name);
    let (code, body) = repo.api("PUT", &access, Some(r#"{"permission":"write"}"#));
    assert!((200..300).contains(&code), "HTTP {code}: {body}");
    let slug = repo.slug();
    as_author("POST", &format!("repos/{slug}/forks"), "{}");
    let fork = format!("repos/{}/{}", author.name, repo.name);
    let new_branch =
        if branch == "main" { String::new() } else { format!(r#","new_branch":"{branch}""#) };
    // `dGhlaXJzCg==` is "theirs".
    as_author(
        "POST",
        &format!("{fork}/contents/theirs.txt"),
        &format!(r#"{{"content":"dGhlaXJzCg==","message":"theirs","branch":"main"{new_branch}}}"#),
    );
    let opened = as_author(
        "POST",
        &format!("repos/{slug}/pulls"),
        &format!(r#"{{"title":"from a fork","head":"{}:{branch}","base":"main"}}"#, author.name),
    );
    let opened: serde_json::Value = serde_json::from_str(&opened).expect("a pull request");
    let number = opened["number"].as_i64().expect("a number");
    (author, number)
}

/// A pull request from a fork's `main`, which Forgejo labels `main` like the repository's own: it
/// is not the pull request of the `main` checked out here, checking it out does not move that
/// `main`, and the branch it is checked out as is found again by the verbs with no argument.
#[test]
fn a_forks_main_is_not_taken_for_the_main_here() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr checkout", "pr list", "pr view"],
        hits: ["repoListPullRequests"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-fork-main");
    let (author, number) = pull_request_from_a_fork(inst, &repo, "forkmain", "main");
    let clones = tempfile::tempdir().expect("a scratch directory");
    let clone = clones.path().join("clone");
    repo.clone_to(&clone);
    let main = git(&clone, &["rev-parse", "main"]);
    let slug = repo.slug();
    let n = number.to_string();

    let view = |extra: &[&str]| {
        let argv = [&["pr", "view", "--jq", ".number", "-R", slug.as_str()], extra].concat();
        inst.fjo_in(&clone, argv)
    };
    let refused = view(&[]);
    refused.assert_code(5, "no pull request is this main's");
    assert!(
        refused.stderr.contains(&format!("#{n} comes from a branch main")),
        "{}",
        refused.stderr
    );
    view(&[&format!("{}:main", author.name)]).assert_ok("named with its owner").assert_says(&n);

    // Forgejo's label has no owner in it, so whose `main` it is has to come from the repository.
    let theirs = format!("{}:main", author.name);
    for verb in [&["pr", "list"][..], &["pr", "view", &n]] {
        let argv = [verb, &["-R", &slug]].concat();
        inst.fjo_in(&clone, argv).assert_ok("a fork's head shown").assert_says(&theirs);
    }

    inst.fjo_in(&clone, ["pr", "checkout", &n, "-R", &slug]).assert_ok("fjo pr checkout");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), format!("pr/{n}"));
    assert_eq!(git(&clone, &["rev-parse", "main"]), main, "main stays where it was");
    view(&[]).assert_ok("the branch checked out for it").assert_says(&n);
    let _ =
        inst.api_as(&author.token, "DELETE", &format!("repos/{}/{}", author.name, repo.name), None);
}

/// The branch of a fork that a merge left is deleted by `-d` afterwards, where Forgejo would only
/// have done it as a part of the merge.
#[test]
fn a_forks_branch_is_deleted_after_the_merge_as_well() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoDeleteBranch"]);
    let repo = TestRepo::create_initialized(inst, "pr-fork-later");
    let (author, number) = pull_request_from_a_fork(inst, &repo, "forklater", "topic");
    let n = number.to_string();
    let slug = repo.slug();
    let fork = format!("repos/{}/{}", author.name, repo.name);
    let there = || inst.api("GET", &format!("{fork}/branches/topic"), None).0;
    let merge = |flag: &str| inst.fjo(["pr", "merge", &n, flag, "-R", &slug]);
    merge("--merge").assert_ok("the merge alone");
    assert_eq!(there(), 200, "not asked to delete it");
    merge("-d").assert_ok("the branch as well").assert_says("is merged already");
    assert_eq!(there(), 404);
    let _ = inst.api_as(&author.token, "DELETE", &fork, None);
}

/// Open a pull request from `branch`, which is pushed already.
fn open_from(repo: &TestRepo<'_>, branch: &str, title: &str) -> i64 {
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{title}","head":"{branch}","base":"main"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number")
}

fn numbers(v: &serde_json::Value) -> Vec<i64> {
    v.as_array().expect("a list").iter().filter_map(|p| p["number"].as_i64()).collect()
}

/// `-m` by title, `-d`, `--no-assignee` and `--sort`, on two pull requests that differ in each.
#[test]
fn pr_list_filters_by_milestone_draft_and_assignee() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr list"], hits: ["repoListPullRequests", "issueGetMilestonesList"]);
    let repo = TestRepo::create_initialized(inst, "prl-filters");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "one", "one.txt", "1\n", "add one");
    git(scratch.path(), &["checkout", "--quiet", "main"]);
    commit_and_push(scratch.path(), "two", "two.txt", "2\n", "add two");

    let (code, body) = repo.api("POST", "milestones", Some(r#"{"title":"m1"}"#));
    assert_eq!(code, 201, "creating the milestone: {body}");
    let milestone = serde_json::from_str::<serde_json::Value>(&body).expect("json")["id"]
        .as_i64()
        .expect("an id");

    let first = open_from(&repo, "one", "ready one");
    let second = open_from(&repo, "two", "WIP: draft two");
    // The first is assigned, the second carries the milestone.
    let (code, body) = repo.api(
        "PATCH",
        &format!("issues/{first}"),
        Some(&format!(r#"{{"assignees":["{}"]}}"#, inst.user)),
    );
    assert_eq!(code, 201, "assigning #{first}: {body}");
    let (code, body) = repo.api(
        "PATCH",
        &format!("issues/{second}"),
        Some(&format!(r#"{{"milestone":{milestone}}}"#)),
    );
    assert_eq!(code, 201, "setting the milestone on #{second}: {body}");

    let slug = repo.slug();
    let listed = |extra: &[&str]| {
        let mut argv = vec!["pr", "list", "-R", &slug, "--json", "number"];
        argv.extend_from_slice(extra);
        let run = inst.fjo(&argv);
        run.assert_ok(&format!("fjo pr list {extra:?}"));
        numbers(&run.json())
    };
    assert_eq!(listed(&["-m", "m1"]), [second], "milestone by title");
    assert_eq!(listed(&["--draft"]), [second], "drafts only");
    assert_eq!(listed(&["--no-assignee"]), [second], "nobody assigned");
    assert_eq!(listed(&["--sort", "oldest"]), [first, second], "oldest first");

    // Forgejo lists what carries any of the labels, once for each it carries.
    for (name, on) in [("bug", vec![first, second]), ("ui", vec![second])] {
        let label = format!(r##"{{"name":"{name}","color":"#ff0000"}}"##);
        let (code, body) = repo.api("POST", "labels", Some(&label));
        assert_eq!(code, 201, "creating the label: {body}");
        for n in on {
            let label = format!(r#"{{"labels":["{name}"]}}"#);
            let (code, body) = repo.api("POST", &format!("issues/{n}/labels"), Some(&label));
            assert_eq!(code, 200, "labelling #{n}: {body}");
        }
    }
    assert_eq!(listed(&["-l", "bug", "-l", "ui"]), [second], "both labels, once");
    for flag in ["-A", "-a"] {
        inst.fjo(["pr", "list", "-R", &slug, flag, "nobody-has-this-name"])
            .assert_code(5, "a user nobody has");
    }
    inst.fjo(["pr", "list", "-R", &slug, "-m", "no-such-milestone"])
        .assert_code(2, "an unknown milestone title");
}

/// In a clone, `pr list --local` pairs each branch with its pull request; a branch with none has
/// `number: null`.
#[test]
fn pr_list_local_matches_branches() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr list"], hits: ["repoListPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-local");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    git(&clone, &["checkout", "--quiet", "-b", "orphan", "main"]);

    let run = inst.fjo_in(&clone, ["pr", "list", "--local", "--json", "branch,number,current"]);
    run.assert_ok("fjo pr list --local --json");
    let rows = run.json();
    let find = |name: &str| {
        rows.as_array()
            .and_then(|a| a.iter().find(|r| r["branch"] == name).cloned())
            .unwrap_or_else(|| panic!("no row for {name}: {rows}"))
    };
    assert_eq!(find("feature")["number"], index);
    assert!(find("orphan")["number"].is_null());
    assert_eq!(find("orphan")["current"], true);
    inst.fjo_in(&clone, ["pr", "list", "--local"])
        .assert_ok("the human view")
        .assert_says("feature");
}

/// The reviews of a pull request, as `(id, state, comments, text)`.
fn reviews(repo: &TestRepo<'_>, index: i64) -> Vec<(i64, String, i64, String)> {
    let (code, body) = repo.api("GET", &format!("pulls/{index}/reviews"), None);
    assert_eq!(code, 200, "{body}");
    let all: serde_json::Value = serde_json::from_str(&body).expect("reviews");
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
    all.as_array()
        .expect("a list")
        .iter()
        .map(|r| {
            let n = |k: &str| r[k].as_i64().unwrap_or_default();
            (n("id"), text(&r["state"]), n("comments_count"), text(&r["body"]))
        })
        .collect()
}

/// A draft keeps its text and its comments until it is submitted, and nothing else publishes it:
/// Forgejo itself would make an unrelated review part of it.
#[test]
fn a_pending_review_is_added_to_submitted_and_never_published_by_another() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review submit", "pr review list", "pr review view",
                    "pr review delete"],
        hits: ["repoCreatePullReview", "repoSubmitPullReview", "repoListPullReviews",
               "repoGetPullReview", "repoGetPullReviewComments", "repoDeletePullReview"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-review-draft");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let review = |words: &[&str]| inst.fjo([&["pr", "review"], words, &["-R", &slug]].concat());

    // Forgejo sends it out all the same, so it has to be said.
    let bare = review(&[&n, "--pending", "-b", "my notes", "--no-input"]);
    bare.assert_code(2, "a pending review with a text, and nobody asked");
    assert!(bare.stderr.contains("everybody who watches"), "{}", bare.stderr);
    review(&[&n, "--pending", "-b", "my notes", "--line", "f.txt:1=one", "--yes"])
        .assert_ok("a draft");
    review(&[&n, "--pending", "--line", "f.txt:1=two"]).assert_ok("one more comment in it");
    let made = reviews(&repo, index);
    assert_eq!(made.len(), 1, "one draft: {made:?}");
    let id = made[0].0;
    assert_eq!(made[0], (id, "PENDING".to_owned(), 2, "my notes".to_owned()));

    let refused = review(&[&n, "-c", "-b", "unrelated"]);
    refused.assert_code(1, "a review next to a draft");
    assert!(refused.stderr.contains("pr review submit"), "{}", refused.stderr);
    assert_eq!(reviews(&repo, index), made, "and the draft is as it was");

    let id = id.to_string();
    review(&["view", &n, "--review", &id]).assert_ok("view").assert_says("f.txt:1");
    review(&["submit", &n, "--comment"]).assert_ok("submit").assert_says("Submitted review");
    assert_eq!(reviews(&repo, index)[0].1, "COMMENT");
    assert_eq!(reviews(&repo, index)[0].3, "my notes", "with the text it had");
    review(&["list", &n]).assert_ok("list").assert_says("COMMENT");
    review(&["submit", &n, "--comment"]).assert_code(5, "nothing left to submit");
    review(&["delete", &n, "--review", &id, "--yes"]).assert_ok("delete");
    assert!(reviews(&repo, index).is_empty());
}

/// What `call` answers as somebody else, as JSON.
fn seen_by(inst: &Instance, token: &str, path: &str) -> serde_json::Value {
    let (code, body) = inst.api_as(token, "GET", path, None);
    assert_eq!(code, 200, "{path}: {body}");
    serde_json::from_str(&body).expect("JSON")
}

/// Forgejo's API hands a pending review to everybody who watches the pull request when it is
/// started. `--pending` with inline comments alone does not: somebody who watches the repository sees
/// nothing of it in their notifications, their feed or the timeline until it is submitted.
#[test]
fn nobody_hears_of_a_pending_review_before_it_is_submitted() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review submit"],
        hits: ["repoCreatePullReviewComment", "repoSubmitPullReview", "repoListPullReviews"]
    );
    let config = tempfile::tempdir().expect("a scratch directory");
    if !inst.sign_in_to_the_web(config.path()) {
        return;
    }
    let repo = TestRepo::create_initialized(inst, "pr-review-quiet");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let (code, body) = repo.api("POST", "issues", Some(r#"{"title":"another"}"#));
    assert_eq!(code, 201, "{body}");
    let other = serde_json::from_str::<serde_json::Value>(&body).expect("an issue")["number"]
        .as_i64()
        .expect("a number");

    let scopes = ["write:repository", "write:issue", "write:notification", "read:user"];
    let watcher = inst.scoped_user("watcher", &scopes).expect("a second account");
    let token = watcher.token.as_str();
    let role = Some(r#"{"permission":"read"}"#);
    let (code, body) = repo.api("PUT", &format!("collaborators/{}", watcher.name), role);
    assert_eq!(code, 204, "{body}");
    let watch = format!("repos/{slug}/subscription");
    let (code, body) = inst.api_as(token, "PUT", &watch, None);
    assert_eq!(code, 200, "{body}");

    // The number of times the text turns up in each place, for somebody else.
    let timeline = format!("repos/{slug}/issues/{n}/timeline");
    let feed = format!("users/{}/activities/feeds?limit=50", watcher.name);
    let seen = |text: &str| {
        let count = |path: &str| seen_by(inst, token, path).to_string().matches(text).count();
        (count(&timeline), count(&feed))
    };
    let unread = || {
        let all = seen_by(inst, token, "notifications?status-types=unread");
        let of = |v: &serde_json::Value| v["subject"]["url"].as_str().map(str::to_owned);
        all.as_array().expect("a list").iter().filter_map(of).collect::<Vec<_>>()
    };
    let hears_of = |number: i64| {
        let end = format!("/{number}");
        (0..60).any(|_| {
            let heard = unread().iter().any(|url| url.ends_with(&end));
            if !heard {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            heard
        })
    };

    let config_dir = config.path().to_string_lossy().into_owned();
    let env = [("FJO_CONFIG_DIR", config_dir.as_str()), ("FJO_CREDENTIAL_STORE", "file")];
    let review = |words: &[&str]| {
        let argv = [&["pr", "review"], words, &["-R", &slug]].concat();
        inst.fjo_env(dir.path(), &env, argv)
    };
    let two = ["--line", "f.txt:1=quiet as a mouse", "--line", "f.txt:1=quiet as two"];
    review(&[&[n.as_str(), "--pending"][..], &two].concat()).assert_ok("start it");
    let made = reviews(&repo, index);
    assert_eq!((made.len(), &made[0].1, made[0].2), (1, &"PENDING".to_owned(), 2), "{made:?}");

    // What comes after it has arrived, so it would have too.
    let comment = Some(r#"{"body":"loud and clear"}"#);
    let (code, body) = repo.api("POST", &format!("issues/{other}/comments"), comment);
    assert_eq!(code, 201, "{body}");
    assert!(hears_of(other), "the watcher hears of a comment");
    let in_the_feed = || (seen("loud and clear").1 > 0).then_some(());
    let fed = fjo_itest::eventually(Duration::from_secs(20), in_the_feed);
    assert!(fed.is_some(), "in the feed too");
    let pull = format!("/{index}");
    assert!(!unread().iter().any(|url| url.ends_with(&pull)), "{:?}", unread());
    assert_eq!(seen("quiet as"), (0, 0));

    // Except for one that mentions an issue, which is on that issue at once.
    let elsewhere = format!("repos/{slug}/issues/{other}/timeline");
    let seen_there = || seen_by(inst, token, &elsewhere).to_string().contains("quiet no more");
    let mention = format!("f.txt:1=quiet no more, see #{other}");
    let third = [n.as_str(), "--pending", "--line", &mention];
    let refused = review(&third);
    refused.assert_code(2, "nobody to ask");
    assert!(refused.stderr.contains(&format!("f.txt:1 mentions #{other}")), "{refused:?}");
    assert_eq!((reviews(&repo, index)[0].2, seen_there()), (2, false));
    review(&[&third[..], &["--yes"]].concat()).assert_ok("told to");
    assert_eq!(reviews(&repo, index)[0].1, "PENDING");
    assert!(seen_there(), "somebody else reads it there");
    assert_eq!(seen("quiet no more"), (0, 0), "and not on the pull request");

    review(&["submit", &n, "-c", "-b", "said aloud"]).assert_ok("submit it");
    assert!(hears_of(index), "and now they do");
    assert!(seen("said aloud").0 > 0, "{:?}", seen_by(inst, token, &timeline));
}

/// A verdict counts for the head Forgejo has when it arrives, so one on a head that was not looked at
/// is not sent.
#[test]
fn a_verdict_is_not_given_to_commits_pushed_meanwhile() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review submit"],
        hits: ["repoCreatePullReview", "repoSubmitPullReview"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-review-moved");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let scopes = ["write:repository", "write:issue", "read:user"];
    let reviewer = inst.scoped_user("moved", &scopes).expect("a second account");
    let role = Some(r#"{"permission":"write"}"#);
    let (code, body) = repo.api("PUT", &format!("collaborators/{}", reviewer.name), role);
    assert_eq!(code, 204, "{body}");
    let review = |words: &[&str]| {
        inst.fjo_as(&reviewer.token, [&["pr", "review"], words, &["-R", &slug]].concat())
    };
    let old = head_sha(&repo, index);
    review(&[&n, "--pending", "-b", "so far", "--yes"]).assert_ok("a pending review");
    push_to_the_head(&clone, &n, "g.txt", "unseen\n");
    let new = head_sha(&repo, index);
    assert_ne!(old, new);

    let refused = review(&["submit", &n, "--approve"]);
    refused.assert_code(1, "the head moved since the review was started");
    assert!(refused.stderr.contains(&old[..10]) && refused.stderr.contains(&new), "{refused:?}");
    review(&["submit", &n, "--approve", "--match-head-commit", &old])
        .assert_code(1, "not the head");
    review(&["submit", &n, "--approve", "--match-head-commit", &new]).assert_ok("having looked");

    review(&[&n, "--approve", "--match-head-commit", &old]).assert_code(1, "not the head");
    review(&[&n, "--approve", "--match-head-commit", &new[..12]]).assert_ok("the head");
    let older = [&n, "--approve", "--commit", &old];
    review(&older).assert_code(2, "it counts for the head too, and nobody can be asked");
    review(&[&older[..], &["--yes"]].concat()).assert_ok("an older one, named");
    let (_, body) = repo.api("GET", &format!("pulls/{n}/reviews"), None);
    let all: serde_json::Value = serde_json::from_str(&body).expect("reviews");
    let of: Vec<_> = all.as_array().expect("a list").iter().map(|r| &r["commit_id"]).collect();
    assert_eq!(of, [&new, &new, &old], "{body}");
}

/// Forgejo serves the diff of the pull request's own ref, which no push moves once it is closed, and
/// names the branch's tip as its head: a verdict is for the commit whose diff was read.
#[test]
fn a_verdict_on_a_closed_pull_request_is_for_the_diff_it_shows() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review submit"],
        hits: ["repoListGitRefs", "repoCreatePullReview", "repoSubmitPullReview"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-review-closed");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let scopes = ["write:repository", "write:issue", "read:user"];
    let reviewer = inst.scoped_user("closed", &scopes).expect("a second account");
    let role = Some(r#"{"permission":"write"}"#);
    let (code, body) = repo.api("PUT", &format!("collaborators/{}", reviewer.name), role);
    assert_eq!(code, 204, "{body}");
    let review = |words: &[&str]| {
        inst.fjo_as(&reviewer.token, [&["pr", "review"], words, &["-R", &slug]].concat())
    };
    let old = head_sha(&repo, index);
    let (code, body) = repo.api("PATCH", &format!("pulls/{n}"), Some(r#"{"state":"closed"}"#));
    assert_eq!(code, 201, "{body}");
    commit_on(&clone, "feature", "f.txt", "another first line\n", "after it was closed");
    assert_ne!(old, head_sha(&repo, index), "the head is the branch's tip");

    review(&[&n, "--approve", "--line", "f.txt:1=as shown"]).assert_ok("of what the diff shows");
    review(&[&n, "--pending", "-b", "so far", "--yes"]).assert_ok("a pending review");
    review(&["submit", &n, "--approve", "--match-head-commit", &old]).assert_ok("submit it");
    let (_, body) = repo.api("GET", &format!("pulls/{n}/reviews"), None);
    let all: serde_json::Value = serde_json::from_str(&body).expect("reviews");
    let of: Vec<_> = all.as_array().expect("a list").iter().map(|r| &r["commit_id"]).collect();
    assert_eq!(of, [&old, &old], "{body}");
}

/// Where Forgejo files an inline comment, or fails to: a renamed file has another name in each
/// version, and a line the old version does not have is a 500 that leaves the comments before it.
#[test]
fn inline_comments_land_on_the_line_and_the_version_they_name() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr review", "pr review delete"], hits: ["repoCreatePullReview"]);
    let repo = TestRepo::create_initialized(inst, "pr-review-lines");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    let lines: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    commit_and_push(&clone, "main", "old.txt", &lines, "a file");
    git(&clone, &["checkout", "--quiet", "-b", "feature"]);
    git(&clone, &["mv", "old.txt", "new.txt"]);
    commit_and_push(&clone, "renamed", "new.txt", &lines.replace("line 2\n", "2\n"), "rename");
    let index = open_from(&repo, "renamed", "a rename");
    let (n, slug) = (index.to_string(), repo.slug());
    let first = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();

    let sent = inst.fjo([
        "pr",
        "review",
        &n,
        "-R",
        &slug,
        "--line",
        "new.txt:2=now",
        "--old-line",
        "new.txt:2=was",
        "--json",
        "id,comments_count",
    ]);
    sent.assert_ok("a comment on each side of a renamed file");
    assert_eq!(sent.json()["comments_count"], 2);
    let id = sent.json()["id"].to_string();
    let (_, body) = repo.api("GET", &format!("pulls/{n}/reviews/{id}/comments"), None);
    let comments: serde_json::Value = serde_json::from_str(&body).expect("comments");
    let find = |text: &str| {
        let all = comments.as_array().expect("a list");
        all.iter().find(|c| c["body"] == text).unwrap_or_else(|| panic!("{text}: {body}")).clone()
    };
    assert_eq!((&find("now")["path"], &find("now")["position"]), (&"new.txt".into(), &2.into()));
    let was = find("was");
    assert_eq!((&was["path"], &was["original_position"]), (&"old.txt".into(), &2.into()));

    for (flag, spec) in [("--line", "new.txt:19=x"), ("--line", "nope.txt:1=x")] {
        inst.fjo(["pr", "review", &n, "-R", &slug, flag, spec]).assert_code(2, spec);
    }

    // A line the old version does not have: Forgejo fails on it, having filed the one before.
    let failed = inst.fjo([
        "pr",
        "review",
        &n,
        "-R",
        &slug,
        "--commit",
        &first[..10],
        "--line",
        "new.txt:1=kept",
        "--old-line",
        "old.txt:999=not there",
    ]);
    failed.assert_code(2, "a line that commit does not have");
    assert!(reviews(&repo, index).iter().all(|r| r.1 != "PENDING"), "and nothing is left behind");

    // A push, after which the lines of the first commit are its own still.
    let longer = format!("line 0\n{}", lines.replace("line 2\n", "2\n"));
    commit_and_push(&clone, "renamed", "new.txt", &longer, "one line more");
    let on = |spec: &str| {
        inst.fjo(["pr", "review", &n, "-R", &slug, "--commit", &first, "--line", spec])
    };
    on("new.txt:2=as it was").assert_ok("a comment on the older commit");
    on("other.txt:2=x").assert_code(2, "a file it has no change of");
    let of = |text: &str| {
        let (_, body) = repo.api("GET", &format!("pulls/{n}/reviews"), None);
        let all: serde_json::Value = serde_json::from_str(&body).expect("reviews");
        let last = all.as_array().and_then(|a| a.last()).cloned().expect("a review");
        let id = last["id"].to_string();
        let (_, body) = repo.api("GET", &format!("pulls/{n}/reviews/{id}/comments"), None);
        assert!(body.contains(text), "{body}");
        (last["commit_id"].clone(), body)
    };
    let (commit, body) = of("as it was");
    assert_eq!(commit, first.as_str());
    assert!(body.contains("+2"), "the hunk is the older commit's: {body}");
}

/// A dismissal needs somebody else's verdict: nobody approves their own pull request.
#[test]
fn an_approval_is_dismissed_once_and_restored() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review dismiss", "pr review undismiss"],
        hits: ["repoDismissPullReview", "repoUnDismissPullReview"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-review-dismiss");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let scopes = ["write:repository", "write:issue", "read:user"];
    let reviewer = inst.scoped_user("dismissed", &scopes).expect("a second account");
    let role = Some(r#"{"permission":"write"}"#);
    let (code, body) = repo.api("PUT", &format!("collaborators/{}", reviewer.name), role);
    assert_eq!(code, 204, "{body}");
    let argv = ["pr", "review", &n, "-R", &slug, "-a", "--json", "id"];
    let approved = inst.fjo_as(&reviewer.token, argv);
    approved.assert_ok("somebody approves");
    let id = approved.json()["id"].to_string();
    let act = |words: &[&str]| {
        let run =
            inst.fjo([&["pr", "review"], words, &["-R", &slug, "--json", "dismissed"]].concat());
        run.assert_ok(&words.join(" "));
        run
    };
    let dismiss = ["dismiss", &n, "--review", &id, "-b", "stale"];
    assert_eq!(act(&dismiss).json()["dismissed"], true);
    assert!(act(&dismiss).stderr.contains("dismissed already"));
    assert_eq!(act(&["undismiss", &n, "--review", &id]).json()["dismissed"], false);
}

/// A repository goes on being known by the name it had before a rename: a branch of a fork that an
/// open pull request comes from is kept, and a repository's own branch is taken for its own.
#[test]
fn a_repository_under_its_old_name_is_the_same_one() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["branch delete", "pr close"],
        hits: ["repoDeleteBranch", "repoListPullRequests"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-renamed");
    let (author, number) = pull_request_from_a_fork(inst, &repo, "renamed", "topic");
    let rename = |from: &str, to: &str| {
        let body = format!(r#"{{"name":"{to}"}}"#);
        let (code, said) = inst.api("PATCH", &format!("repos/{from}"), Some(&body));
        assert_eq!(code, 200, "{said}");
    };
    let (fork, new) = (format!("{}/{}", author.name, repo.name), format!("{}-new", repo.name));
    rename(&fork, &new);
    let refused = inst.fjo(["branch", "delete", "topic", "--yes", "-R", &fork]);
    refused.assert_code(2, "a pull request comes from it");
    refused.assert_says(&format!("{}#{number} (from it)", repo.slug()));

    let dir = tempfile::tempdir().expect("a scratch directory");
    let own = open_pull_request(&repo, &dir.path().join("clone"), "own", "a.txt").to_string();
    rename(&repo.slug(), &new);
    let closed = inst.fjo(["pr", "close", &own, "-d", "-R", &repo.slug()]);
    let there = inst.api("GET", &format!("repos/{}/{new}/branches/own", inst.user), None).0;
    // The fixture deletes it by the name it made it with.
    rename(&format!("{}/{new}", inst.user), &repo.name);
    closed.assert_ok("fjo pr close -d");
    assert_eq!(there, 404, "the branch is the repository's own: {}", closed.stderr);
    let _ = inst.api("DELETE", &format!("repos/{}/{new}", author.name), None);
}

/// Open a pull request into `main` of `base` from `head` (`owner/name:branch`) with the web form,
/// which takes one from any repository. The API takes one from a fork or from the parent alone.
fn open_in_the_browser(inst: &Instance, pass: &str, base: &str, head: &str) {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let post = |path: &str, fields: &[String]| {
        let mut curl = std::process::Command::new("curl");
        curl.args(["-sS", "-o", "answer", "-w", "%{http_code}", "-c", "jar", "-b", "jar"]);
        fields.iter().for_each(|field| {
            curl.args(["--data-urlencode", field]);
        });
        let out = curl.arg(format!("{}/{path}", inst.base_url)).current_dir(&dir).output();
        let code = String::from_utf8(out.expect("curl runs").stdout).expect("a status");
        assert!(["200", "303"].contains(&code.as_str()), "{path}: HTTP {code}");
    };
    post("user/login", &[format!("user_name={}", inst.user), format!("password={pass}")]);
    post(&format!("{base}/compare/main...{head}"), &["title=by hand".to_owned()]);
    let (_, open) = inst.api("GET", &format!("repos/{base}/pulls?state=open"), None);
    assert!(open.contains("by hand"), "no pull request was opened: {open}");
}

/// Bug this prevents: a branch deleted, and with it a pull request closed, where that one is in
/// another fork of the same repository or in the one its parent was forked from.
#[test]
fn a_branch_used_anywhere_in_the_fork_network_is_kept() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["branch delete"],
        hits: ["repoDeleteBranch", "repoListPullRequests", "listForks"]
    );
    let Some(pass) = inst.web_password() else {
        eprintln!("SKIPPED: attached to an instance whose web password is not known");
        return;
    };
    let repo = TestRepo::create_initialized(inst, "pr-network");
    let (code, said) = repo.api("PATCH", "", Some(r#"{"private":false}"#));
    assert_eq!(code, 200, "{said}");
    let user = |tag: &str| {
        inst.scoped_user(tag, &["write:repository", "read:user"])
            .unwrap_or_else(|e| panic!("could not mint an account: {e}"))
    };
    // `below` is forked from `fork`, which is forked from `repo`, as `sibling` is.
    let (fork, sibling, below) = (user("net-fork"), user("net-sibling"), user("net-below"));
    let slug = |of: &ScopedUser| format!("{}/{}", of.name, repo.name);
    for (from, by) in [(repo.slug(), &fork), (repo.slug(), &sibling), (slug(&fork), &below)] {
        let (code, said) =
            inst.api_as(&by.token, "POST", &format!("repos/{from}/forks"), Some("{}"));
        assert_eq!(code, 202, "{said}");
    }
    let topic = |of: &ScopedUser| {
        let body =
            r#"{"content":"dGhlaXJzCg==","message":"m","branch":"main","new_branch":"topic"}"#;
        let path = format!("repos/{}/contents/topic.txt", slug(of));
        let (code, said) = inst.api_as(&of.token, "POST", &path, Some(body));
        assert_eq!(code, 201, "{said}");
    };
    topic(&fork);
    topic(&below);
    open_in_the_browser(inst, pass, &slug(&sibling), &format!("{}:topic", slug(&fork)));
    open_in_the_browser(inst, pass, &repo.slug(), &format!("{}:topic", slug(&below)));
    for (from, used) in [(slug(&fork), slug(&sibling)), (slug(&below), repo.slug())] {
        let refused = inst.fjo(["branch", "delete", "topic", "--yes", "-R", &from]);
        refused.assert_code(2, "a pull request comes from it");
        refused.assert_says(&format!("{used}#1 (from it)"));
    }
    for of in [&below, &sibling, &fork] {
        let _ = inst.api("DELETE", &format!("repos/{}", slug(of)), None);
    }
}

// ------------------------------------------------------------------------------- pr merge ----

/// `fjo <argv> -R <repo>`, in `dir`.
fn fjo_r(inst: &Instance, repo: &TestRepo<'_>, dir: &Path, argv: &[&str]) -> fjo_itest::Run {
    let slug = repo.slug();
    inst.fjo_in(dir, argv.iter().copied().chain(["-R", slug.as_str()]))
}

/// What is merged is the head that was looked at, in the style asked for and with the message
/// given; and one that is merged already is no failure.
#[test]
fn a_merge_is_the_one_that_was_asked_for() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-merge");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let n = open_pull_request(&repo, &clone, "topic", "f.txt").to_string();
    let merge =
        |flags: &[&str]| fjo_r(inst, &repo, dir.path(), &[&["pr", "merge", &n], flags].concat());
    let main = git(&clone, &["rev-parse", "main"]).trim().to_owned();

    merge(&["--squash", "--match-head-commit", &main]).assert_code(1, "not the head");
    let off = r#"{"allow_merge_commits":false,"allow_rebase_explicit":false}"#;
    let (code, said) = inst.api("PATCH", &format!("repos/{}", repo.slug()), Some(off));
    assert_eq!(code, 200, "{said}");
    merge(&["--merge"]).assert_code(1, "a style that is off").assert_says("it allows -s rebase");
    // Forgejo would take this one, and never carry it out.
    merge(&["--merge", "--auto"]).assert_code(1, "the same, later");
    assert_eq!(pull(&repo, 1)["merged"], false);

    let head = head_sha(&repo, 1);
    let flags = [
        "--squash",
        "--subject",
        "Add a file (#1)",
        "-b",
        "It was missing.",
        "--match-head-commit",
    ];
    merge(&[&flags[..], &[&head[..10]]].concat()).assert_ok("fjo pr merge --squash --subject");
    git(&clone, &["fetch", "--quiet", "origin"]);
    let message = git(&clone, &["log", "-1", "--format=%B", "origin/main"]);
    assert_eq!(message.trim(), "Add a file (#1)\n\nIt was missing.");
    merge(&["--squash"]).assert_ok("merged already").assert_says("is merged already");
    merge(&["--squash", "--match-head-commit", &main]).assert_code(1, "not what was merged");
}

/// Forgejo refuses for a required check, `--admin` goes over that, and a dependency that is still
/// open is named, which Forgejo itself hides in a 500.
#[test]
fn what_holds_a_merge_back_is_said_and_admin_goes_over_the_rule() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest", "issueListIssueDependencies"]);
    let repo = TestRepo::create_initialized(inst, "pr-merge-held");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let n = open_pull_request(&repo, &dir.path().join("clone"), "topic", "f.txt").to_string();
    let merge =
        |flags: &[&str]| fjo_r(inst, &repo, dir.path(), &[&["pr", "merge", &n], flags].concat());
    let rule = r#"{"rule_name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#;
    let (code, said) = repo.api("POST", "branch_protections", Some(rule));
    assert_eq!(code, 201, "{said}");
    let (code, said) = repo.api("POST", "issues", Some(r#"{"title":"first this"}"#));
    assert_eq!(code, 201, "{said}");
    let slug = repo.slug();
    let (owner, name) = slug.split_once('/').expect("owner/name");
    let on = format!(r#"{{"index":2,"owner":"{owner}","repo":"{name}"}}"#);
    let (code, said) = repo.api("POST", &format!("issues/{n}/dependencies"), Some(&on));
    assert_eq!(code, 201, "{said}");

    merge(&["--merge"]).assert_code(1, "ci is missing").assert_says("status checks");
    merge(&["--merge", "--admin"]).assert_code(1, "a dependency").assert_says("issues/2");
    assert_eq!(pull(&repo, 1)["merged"], false);
    let (code, said) = repo.api("PATCH", "issues/2", Some(r#"{"state":"closed"}"#));
    assert_eq!(code, 201, "{said}");
    merge(&["--merge", "--admin"]).assert_ok("fjo pr merge --admin");
    assert_eq!(pull(&repo, 1)["merged"], true);
}

/// `-d` deletes the branch on the server and here, and lets Forgejo retarget what was stacked on
/// it. A branch another pull request comes from, or that is protected, is kept.
#[test]
fn merging_with_d_keeps_a_branch_that_is_needed() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest", "repoGetBranch"]);
    let repo = TestRepo::create_initialized(inst, "pr-merge-d");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let merge = |n: i64| fjo_r(inst, &repo, &clone, &["pr", "merge", &n.to_string(), "-d"]);
    let there = |branch: &str| repo.api("GET", &format!("branches/{branch}"), None).0 == 200;
    let here = |branch: &str| !git(&clone, &["branch", "--list", branch]).trim().is_empty();
    let open = |body: &str| {
        let (code, said) = repo.api("POST", "pulls", Some(body));
        assert_eq!(code, 201, "{said}");
        serde_json::from_str::<serde_json::Value>(&said).expect("json")["number"].as_i64()
    };

    let bottom = open_pull_request(&repo, &clone, "bottom", "a.txt");
    commit_and_push(&clone, "top", "b.txt", "one\n", "add b.txt");
    let top = open(r#"{"title":"top","head":"top","base":"bottom"}"#).expect("a number");
    git(&clone, &["checkout", "--quiet", "bottom"]);
    merge(bottom).assert_ok("fjo pr merge -d");
    assert!(!there("bottom") && !here("bottom"), "deleted in both places");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "main");
    let next = pull(&repo, top);
    assert_eq!(
        (next["base"]["ref"].as_str(), next["state"].as_str()),
        (Some("main"), Some("open"))
    );

    // `top` is the head of two.
    git(&clone, &["push", "--quiet", "origin", "main:refs/heads/release"]);
    open(r#"{"title":"for the release","head":"top","base":"release"}"#);
    merge(top).assert_ok("merged").assert_says("comes from it too");
    assert!(there("top") && here("top"), "kept in both places");

    let guarded = open_pull_request(&repo, &clone, "guarded", "c.txt");
    let (code, said) = repo.api("POST", "branch_protections", Some(r#"{"rule_name":"guarded"}"#));
    assert_eq!(code, 201, "{said}");
    merge(guarded).assert_ok("merged").assert_says("a protection rule");
    assert!(there("guarded") && here("guarded"), "kept in both places");
    assert_eq!(pull(&repo, guarded)["merged"], true);
}

/// A merged branch that others are stacked on: what `pr merge -d` advises when it could not delete it
/// closes none of them, and `branch delete` leaves it too, where Forgejo's own route would not.
#[test]
fn a_branch_under_a_stack_is_deleted_without_closing_the_stack() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr merge", "branch delete", "pr clean", "pr edit"],
        hits: ["repoMergePullRequest", "repoDeleteBranch", "repoEditPullRequest"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-stack");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let run = |argv: &[&str]| fjo_r(inst, &repo, &clone, argv);
    let there = |branch: &str| repo.api("GET", &format!("branches/{branch}"), None).0 == 200;
    let state = |n: i64| pull(&repo, n)["state"].as_str().map(str::to_owned);

    let bottom = open_pull_request(&repo, &clone, "bottom", "a.txt");
    commit_and_push(&clone, "top", "b.txt", "one\n", "add b.txt");
    let stacked = Some(r#"{"title":"top","head":"top","base":"bottom"}"#);
    let (code, said) = repo.api("POST", "pulls", stacked);
    assert_eq!(code, 201, "{said}");
    let top = serde_json::from_str::<serde_json::Value>(&said).expect("json")["number"].as_i64();
    let top = top.expect("a number");
    let (b, t) = (bottom.to_string(), top.to_string());
    run(&["pr", "merge", &b, "--merge"]).assert_ok("merged, and the branch left");

    let refused = run(&["branch", "delete", "bottom", "--yes"]);
    refused.assert_code(2, "the branch is needed");
    assert!(refused.stderr.contains(&format!("#{top} (into it)")), "{}", refused.stderr);
    run(&["pr", "clean", &b, "--yes"]).assert_code(2, "here too");
    run(&["pr", "merge", &b, "-d"]).assert_ok("merged before").assert_says("was kept");
    assert!(there("bottom"));
    assert_eq!(state(top).as_deref(), Some("open"));

    run(&["pr", "edit", &t, "--base", "main"]).assert_ok("the top goes into main");
    run(&["pr", "merge", &b, "-d"]).assert_ok("and the branch can go");
    assert!(!there("bottom"));

    // Forgejo closes them after it has answered, one deletion after the other.
    let extra = open_pull_request(&repo, &clone, "extra", "e.txt");
    run(&["branch", "delete", "extra", "--yes"]).assert_code(2, "a pull request comes from it");
    run(&["branch", "delete", "extra", "--yes", "--close-prs"]).assert_ok("told to");
    let closed = fjo_itest::eventually(Duration::from_secs(20), || {
        (state(extra).as_deref() == Some("closed")).then_some(())
    });
    assert!(closed.is_some(), "#{extra} was not closed");
    assert_eq!(state(top).as_deref(), Some("open"), "and the stack was not");
}

/// `--auto` says when nothing is left that would make Forgejo merge, and `--disable-auto` takes a
/// schedule back once.
#[test]
fn a_scheduled_merge_says_what_it_waits_for_and_can_be_taken_back() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr merge"],
        hits: ["repoMergePullRequest", "repoCancelScheduledAutoMerge"]
    );
    let repo = TestRepo::create_initialized(inst, "pr-merge-auto");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let n = open_pull_request(&repo, &dir.path().join("clone"), "topic", "f.txt").to_string();
    let merge =
        |flags: &[&str]| fjo_r(inst, &repo, dir.path(), &[&["pr", "merge", &n], flags].concat());
    merge(&["--disable-auto"]).assert_code(1, "nothing to take back").assert_says("is scheduled");
    merge(&["--auto"]).assert_ok("fjo pr merge --auto").assert_says("requires no checks");
    merge(&["--auto"]).assert_code(1, "scheduled already").assert_says("--disable-auto");
    merge(&["--disable-auto"]).assert_ok("fjo pr merge --disable-auto");

    let rule = r#"{"rule_name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#;
    let (code, said) = repo.api("POST", "branch_protections", Some(rule));
    assert_eq!(code, 201, "{said}");
    let post = |context: &str| {
        let status = format!(r#"{{"state":"success","context":"{context}"}}"#);
        let (code, said) =
            repo.api("POST", &format!("statuses/{}", head_sha(&repo, 1)), Some(&status));
        assert_eq!(code, 201, "{said}");
    };
    post("ci");
    // It looks for merges to do in the background, after the status is posted.
    std::thread::sleep(Duration::from_secs(3));
    merge(&["--auto"]).assert_ok("too late to wait").assert_says("has passed already");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(pull(&repo, 1)["merged"], false, "nothing makes Forgejo look");
    post("another");
    let merged = fjo_itest::eventually(Duration::from_secs(30), || {
        (pull(&repo, 1)["merged"] == true).then_some(())
    });
    assert!(merged.is_some(), "the next check makes it look");
}

/// `pr clean` deletes a merged pull request's branches here and on the server and brings the base
/// up; with an unpushed commit, or a push after the merge, it deletes neither.
#[test]
fn clean_deletes_both_branches_or_neither() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr clean"], hits: ["repoDeleteBranch", "repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-clean");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let clean = |words: &[&str]| fjo_r(inst, &repo, &clone, &[&["pr", "clean"], words].concat());
    let there = |branch: &str| repo.api("GET", &format!("branches/{branch}"), None).0 == 200;
    let here = |branch: &str| !git(&clone, &["branch", "--list", branch]).trim().is_empty();
    let merge = |n: i64| {
        let body = Some(r#"{"Do":"squash"}"#);
        let merged = fjo_itest::eventually(Duration::from_secs(20), || {
            (repo.api("POST", &format!("pulls/{n}/merge"), body).0 == 200).then_some(())
        });
        assert!(merged.is_some(), "#{n} was not merged");
    };

    let first = open_pull_request(&repo, &clone, "first", "a.txt");
    clean(&[&first.to_string()]).assert_code(2, "refused").assert_says("still open");
    merge(first);
    // On the branch, and by it.
    clean(&[]).assert_ok("fjo pr clean");
    assert!(!there("first") && !here("first"), "deleted in both places");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "main");
    assert!(clone.join("a.txt").exists(), "main was brought up to the merge");
    clean(&[&first.to_string()]).assert_ok("again, with nothing left to delete");

    let second = open_pull_request(&repo, &clone, "second", "b.txt");
    merge(second);
    std::fs::write(clone.join("b.txt"), "more\n").expect("write a file in the clone");
    git(&clone, &["commit", "--quiet", "-am", "not pushed"]);
    clean(&[&second.to_string()]).assert_code(2, "refused").assert_says("git branch -D second");
    assert!(there("second") && here("second"), "kept in both places");
    git(&clone, &["push", "--quiet", "origin", "second"]);
    clean(&[&second.to_string()]).assert_code(2, "refused").assert_says("is not at the commit");
    assert!(there("second") && here("second"), "kept in both places");

    let third = open_pull_request(&repo, &clone, "third", "c.txt");
    let (code, said) = repo.api("PATCH", &format!("pulls/{third}"), Some(r#"{"state":"closed"}"#));
    assert_eq!(code, 201, "{said}");
    git(&clone, &["checkout", "--quiet", "main"]);
    git(&clone, &["branch", "-m", "third", "renamed"]);
    clean(&[&third.to_string()]).assert_code(2, "refused").assert_says("--yes");
    clean(&[&third.to_string(), "--yes", "--ignore-sha"]).assert_ok("by name only");
    assert!(!there("third") && here("renamed"), "the renamed one was not looked for");
    clean(&[&third.to_string(), "--yes"]).assert_ok("by the head commit");
    assert!(!here("renamed"));
}

/// A pull request that was squashed is backported as the one commit, with its labels; a conflict is
/// undone and the other backport still made; one kept is resolved and finished with `--continue`.
#[test]
fn backport_picks_what_landed_onto_other_branches() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr backport"], hits: ["repoCreatePullRequest", "repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-backport");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let backport = |dir: &Path, words: &[&str]| {
        fjo_r(inst, &repo, dir, &[&["pr", "backport"], words].concat())
    };
    let made = |run: &fjo_itest::Run| {
        let url = run.stdout.trim().to_owned();
        pull(&repo, url.rsplit('/').next().and_then(|n| n.parse().ok()).expect("a number"))
    };

    let n = open_pull_request(&repo, &clone, "fix", "a.txt");
    commit_on(&clone, "fix", "b.txt", "second\n", "add b.txt");
    let n_text = n.to_string();
    git(
        &clone,
        &["push", "--quiet", "origin", "main:refs/heads/release/1", "main:refs/heads/release/2"],
    );
    // `release/2` has another b.txt.
    git(&clone, &["fetch", "--quiet", "origin"]);
    git(&clone, &["checkout", "--quiet", "-b", "release/2", "origin/release/2"]);
    commit_on(&clone, "release/2", "b.txt", "theirs\n", "another b.txt");
    let (code, label) = repo.api("POST", "labels", Some(r##"{"name":"bug","color":"#ff0000"}"##));
    assert_eq!(code, 201, "{label}");
    let label = serde_json::from_str::<serde_json::Value>(&label).expect("a label")["id"].clone();
    let labels = format!(r#"{{"labels":[{label}]}}"#);
    assert_eq!(repo.api("POST", &format!("issues/{n}/labels"), Some(&labels)).0, 200);
    backport(&clone, &[&n_text, "--to", "release/1"])
        .assert_code(2, "early")
        .assert_says("not merged");
    let merged = fjo_itest::eventually(Duration::from_secs(20), || {
        let body = Some(r#"{"Do":"squash"}"#);
        (repo.api("POST", &format!("pulls/{n}/merge"), body).0 == 200).then_some(())
    });
    assert!(merged.is_some(), "#{n} was not merged");

    git(&clone, &["checkout", "--quiet", "main"]);
    // As a `!` alias of git's starts it, which names the repository in the environment.
    let main = git(&clone, &["rev-parse", "main"]);
    let (git_dir, index) = (clone.join(".git"), clone.join(".git/index"));
    let env = [
        ("GIT_DIR", git_dir.to_str().expect("a path")),
        ("GIT_INDEX_FILE", index.to_str().expect("a path")),
    ];
    let slug = repo.slug();
    let argv = ["pr", "backport", &n_text, "--to", "release/2", "--to", "release/1", "-R", &slug];
    let both = inst.fjo_env(&clone, &env, argv);
    assert_eq!(git(&clone, &["rev-parse", "main"]), main, "nothing was picked onto it");
    assert_eq!(git(&clone, &["status", "--porcelain"]), "", "its index is as it was");
    both.assert_code(1, "one of two").assert_says("conflicts in b.txt");
    let first = made(&both);
    assert_eq!(first["title"], format!("fix (backport of #{n} to release/1)"));
    assert_eq!(first["base"]["ref"], "release/1");
    assert_eq!(first["labels"][0]["name"], "bug");
    let (_, commits) = repo.api("GET", &format!("pulls/{}/commits", first["number"]), None);
    let commits: serde_json::Value = serde_json::from_str(&commits).expect("commits");
    assert_eq!(commits.as_array().map(Vec::len), Some(1), "the squash: {commits}");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "main");
    assert_eq!(git(&clone, &["branch", "--list", "backport*-2"]).trim(), "", "undone");

    let kept = backport(&clone, &[&n_text, "--to", "release/2", "--keep", "--branch", "by-hand"]);
    kept.assert_code(1, "a conflict").assert_says("pr backport --continue");
    let worktree = clone.join(".git/fjo/backport/by-hand");
    backport(&clone, &["--continue"]).assert_code(2, "too early").assert_says("resolve them");
    std::fs::write(worktree.join("b.txt"), "both\n").expect("resolve it");
    git(&worktree, &["add", "b.txt"]);
    // From the worktree itself, which goes when it is done.
    let run = backport(&worktree, &["--continue", "--json", "number,head"]);
    run.assert_ok("--continue");
    assert_eq!(run.json()["head"]["ref"], "by-hand");
    assert!(!worktree.exists());
    backport(&clone, &[&n_text, "--to", "main"]).assert_ok("nothing to do").assert_says("already");
}

// ------------------------------------------------------------------------------ create and edit

/// `--fill-verbose` keeps each message whole. The maintainers' access is off for each pull request
/// the API opens, also where the repository's default is on: Forgejo's web form alone reads that.
/// So it takes a second request to turn on, and nobody but the author can.
#[test]
fn pr_create_fills_whole_messages_and_the_maintainers_access_is_asked_for() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr create", "pr edit"], hits: ["repoCreatePullRequest", "repoEditPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-verbose");
    let (code, body) = repo.api(
        "PATCH",
        "",
        Some(r#"{"has_pull_requests":true,"default_allow_maintainer_edit":true}"#),
    );
    assert_eq!(code, 200, "{body}");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path().join("clone");
    repo.clone_to(&here);
    commit_and_push(&here, "feature", "a.txt", "a\n", "feat: first\n\nwhy the first");
    commit_on(&here, "feature", "b.txt", "b\n", "fix: second\n\nwhy the second");
    let slug = repo.slug();
    let create = |extra: &[&str]| {
        let argv =
            ["pr", "create", "-B", "main", "-R", &slug].into_iter().chain(extra.iter().copied());
        inst.fjo_in(&here, argv)
    };

    create(&["--fill-verbose"]).assert_ok("the messages, and nothing about the access");
    let pr = pull(&repo, 1);
    assert_eq!(pr["title"], "feat: first", "{pr}");
    let whole = "feat: first\n\nwhy the first\n\nfix: second\n\nwhy the second";
    assert_eq!(pr["body"].as_str().map(str::trim_end), Some(whole), "{pr}");
    assert_eq!(pr["allow_maintainer_edit"], false, "the repository's default is on: {pr}");

    let edit = |flag: &str| inst.fjo(["pr", "edit", "1", flag, "-R", &slug]);
    edit("--maintainer-edit").assert_ok("on");
    assert_eq!(pull(&repo, 1)["allow_maintainer_edit"], true);
    edit("--no-maintainer-edit").assert_ok("off");
    assert_eq!(pull(&repo, 1)["allow_maintainer_edit"], false);
    let other =
        inst.scoped_user("pr-verbose", &["write:repository", "read:user"]).expect("an account");
    let access = format!("collaborators/{}", other.name);
    repo.api("PUT", &access, Some(r#"{"permission":"write"}"#));
    inst.fjo_as(&other.token, ["pr", "edit", "1", "--maintainer-edit", "-R", &slug])
        .assert_code(1, "somebody else's")
        .assert_says("only the author of a pull request");

    git(&here, &["checkout", "--quiet", "main"]);
    commit_and_push(&here, "other", "c.txt", "c\n", "other");
    create(&["--title", "other", "-b", "x", "--maintainer-edit"]).assert_ok("on from the start");
    assert_eq!(pull(&repo, 2)["allow_maintainer_edit"], true);
}
/// An organization, removed with its repository when dropped.
struct Org<'a> {
    inst: &'a Instance,
    name: String,
}

impl Drop for Org<'_> {
    fn drop(&mut self) {
        self.inst.api("DELETE", &format!("repos/{}/reviewed", self.name), None);
        self.inst.api("DELETE", &format!("orgs/{}", self.name), None);
    }
}

/// A team of the organization that owns the repository is asked beside the users, and withdrawn
/// alone. On a repository a user owns, Forgejo answers a request for a team with a 201 and drops
/// it: `fjo` refuses it first.
#[test]
fn pr_reviewers_are_added_to_and_include_teams() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr edit", "pr create", "pr view"],
        hits: ["repoCreatePullReviewRequests", "repoDeletePullReviewRequests", "orgListTeams"]
    );
    let org = Org { inst, name: inst.unique_repo_name("prteams").replace('-', "") };
    let make = |path: &str, body: &str| {
        let (code, answer) = inst.api("POST", path, Some(body));
        assert!((200..300).contains(&code), "POST {path}: HTTP {code}: {answer}");
    };
    make("orgs", &format!(r#"{{"username":"{}"}}"#, org.name));
    make(
        &format!("orgs/{}/teams", org.name),
        r#"{"name":"Core","permission":"write","includes_all_repositories":true,"units":["repo.code","repo.pulls"]}"#,
    );
    make(
        &format!("orgs/{}/repos", org.name),
        r#"{"name":"reviewed","auto_init":true,"default_branch":"main"}"#,
    );
    let slug = format!("{}/reviewed", org.name);
    make(
        &format!("repos/{slug}/contents/f.txt"),
        r#"{"content":"aGkK","branch":"main","new_branch":"feature","message":"add f"}"#,
    );
    let reader = inst.scoped_user("pr-teams", &["read:user"]).expect("an account");
    let (code, _) = inst.api(
        "PUT",
        &format!("repos/{slug}/collaborators/{}", reader.name),
        Some(r#"{"permission":"read"}"#),
    );
    assert_eq!(code, 204);

    let team = format!("{}/core", org.name);
    let run = |argv: &[&str]| inst.fjo(argv.iter().copied().chain(["-R", slug.as_str()]));
    let create = ["pr", "create", "-B", "main", "-H", "feature", "--title", "t", "-b", "b"];
    let with = |more: [&'static str; 1], who: &str| run(&[&create[..], &more, &[who]].concat());
    with(["-r"], "elsewhere/core").assert_code(2, "another organization's team");
    with(["-r"], &format!("{}/nope", org.name)).assert_code(5, "no such team");
    let view = |field: &str, name: &str| {
        let run = run(&["pr", "view", "1", "--json", field]);
        let list = run.assert_ok("view").json()[field].clone();
        let list = list.as_array().cloned().unwrap_or_default();
        list.iter().filter_map(|t| t[name].as_str().map(str::to_owned)).collect::<Vec<_>>()
    };
    let teams = || view("requested_reviewers_teams", "name");
    let users = || view("requested_reviewers", "login");
    assert_eq!(run(&["pr", "view", "1"]).code, Some(5), "nothing was opened");
    with(["-r"], &team).assert_ok("a team, whatever its case");
    assert_eq!((teams(), users()), (vec!["Core".to_owned()], vec![]));
    run(&["pr", "edit", "1", "--add-reviewer", &reader.name]).assert_ok("one more");
    assert_eq!((teams(), users()), (vec!["Core".to_owned()], vec![reader.name.clone()]));
    let shown = run(&["pr", "view", "1"]);
    assert!(shown.stdout.contains(&format!("{}/Core", org.name)), "{}", shown.stdout);
    run(&["pr", "edit", "1", "--remove-reviewer", &team]).assert_ok("the team alone");
    assert_eq!((teams(), users()), (vec![], vec![reader.name.clone()]));

    // Forgejo refuses a team that cannot read the repository once it has asked the users.
    run(&["pr", "edit", "1", "--remove-reviewer", &reader.name]).assert_ok("nobody is asked");
    make(
        &format!("orgs/{}/teams", org.name),
        r#"{"name":"Blind","permission":"read","units":["repo.pulls"]}"#,
    );
    let (code, _) = inst.api("PATCH", &format!("repos/{slug}"), Some(r#"{"private":true}"#));
    assert_eq!(code, 200);
    let blind = format!("{}/Blind", org.name);
    run(&["pr", "edit", "1", "--add-reviewer", &reader.name, "--add-reviewer", &blind])
        .assert_code(1, "a team that cannot read the repository")
        .assert_says(&format!("was asked of {}, but", reader.name))
        .assert_says(&format!("--add-reviewer {blind}"));
    assert_eq!((teams(), users()), (vec![], vec![reader.name.clone()]));

    let own = TestRepo::create_initialized(inst, "prteams-user");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&own, &dir.path().join("clone"), "feature", "f.txt").to_string();
    let theirs = format!("{}/core", own.owner);
    inst.fjo(["pr", "edit", &index, "--add-reviewer", &theirs, "-R", &own.slug()])
        .assert_code(2, "a team on a user's repository")
        .assert_says("which has no teams");
    let (code, body) = own.api(
        "POST",
        &format!("pulls/{index}/requested_reviewers"),
        Some(r#"{"team_reviewers":["core"]}"#),
    );
    assert_eq!((code, body.trim()), (201, "[]"), "what it is refused for");
}
