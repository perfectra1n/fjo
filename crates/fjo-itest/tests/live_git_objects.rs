//! Commits and branches, driven against a real Forgejo.
//!
//! What only a server can say here: that `/git/commits/{ref}` resolves a branch name, that the
//! compare route takes `BASE...HEAD` and a fork as `OWNER:REF`, that `/commits/{sha}/pull` answers for a merge commit, and
//! that a commit status posted from outside moves `fjo commit status` through its exit codes.

use std::path::Path;

use std::time::Duration;

use fjo_itest::{Instance, TestRepo, commit_and_push, cover, eventually, git, instance_or_skip};

/// `fjo <args> -R <repo>`, in `cwd`.
fn fjo_r(inst: &Instance, repo: &TestRepo<'_>, cwd: &Path, args: &[&str]) -> fjo_itest::Run {
    let mut all: Vec<String> = args.iter().map(ToString::to_string).collect();
    all.extend(repo.flag());
    inst.fjo_in(cwd, all)
}

/// The HTTP status of a web page, fetched anonymously with `curl` following redirects: whether
/// a `-w` address really is a page.
fn page_status(url: &str) -> String {
    let out = std::process::Command::new("curl")
        .args(["-sS", "-L", "-o", "/dev/null", "-w", "%{http_code}", "--max-time", "30", url])
        .output()
        .expect("curl should run");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Make the repository public, so its web pages can be fetched without a session.
fn publish(inst: &Instance, repo: &TestRepo<'_>) {
    let (code, body) =
        inst.api("PATCH", &format!("repos/{}", repo.slug()), Some(r#"{"private":false}"#));
    assert!((200..300).contains(&code), "could not make the repository public: {body}");
}

/// `-w` in a pipe prints the address; assert it is a page the server serves.
fn assert_page(inst: &Instance, repo: &TestRepo<'_>, cwd: &Path, args: &[&str]) {
    let run = fjo_r(inst, repo, cwd, args);
    let url = run.assert_ok("a -w address").stdout.trim().to_owned();
    assert_eq!(page_status(&url), "200", "{args:?} opened {url}");
}

/// Post a commit status `state` for `context` on `sha`, as external CI would.
fn post_status(repo: &TestRepo<'_>, sha: &str, context: &str, state: &str) {
    let (code, body) = repo.api(
        "POST",
        &format!("statuses/{sha}"),
        Some(&format!(r#"{{"state":"{state}","context":"{context}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not post a status: HTTP {code}: {body}");
}

#[test]
fn commits_are_listed_viewed_diffed_and_compared() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit list", "commit view", "commit diff", "commit compare"]);
    let repo = TestRepo::create_initialized(inst, "commit-read");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "feature", "f1.txt", "one\n", "First change");
    commit_and_push(&clone, "feature", "f2.txt", "contents\n", "Second change");
    let head = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let here = dir.path();

    let listed =
        fjo_r(inst, &repo, here, &["commit", "list", "feature", "-L", "1", "--json", "sha"]);
    assert_eq!(listed.assert_ok("commit list").json()[0]["sha"], head.as_str());

    let by_path = fjo_r(
        inst,
        &repo,
        here,
        &["commit", "list", "feature", "--path", "f2.txt", "--json", "sha"],
    );
    let by_path = by_path.assert_ok("commit list --path").json();
    assert_eq!(by_path.as_array().map(Vec::len), Some(1), "{by_path}");

    // Forgejo answers a path no commit changed with a 404, and an unknown ref with a 500.
    let untouched = ["commit", "list", "feature", "--path", "no-such-file", "--json", "sha"];
    let untouched = fjo_r(inst, &repo, here, &untouched);
    assert_eq!(untouched.assert_ok("a path no commit changed").json(), serde_json::json!([]));
    let untouched = ["commit", "list", "--path", "no-such-file", "--json", "sha"];
    let untouched = fjo_r(inst, &repo, here, &untouched);
    assert_eq!(untouched.assert_ok("the same, without a REF").json(), serde_json::json!([]));
    fjo_r(inst, &repo, here, &["commit", "list", "feature", "--not", "nope"])
        .assert_code(5, "an unknown --not")
        .assert_says("nope");
    let only_new = ["commit", "list", "feature", "--not", "main", "--json", "sha,files"];
    let only_new = fjo_r(inst, &repo, here, &only_new);
    let only_new = only_new.assert_ok("commit list --not").json();
    assert_eq!(only_new.as_array().map(Vec::len), Some(2), "{only_new}");
    assert_eq!(only_new[0]["files"][0]["filename"], "f2.txt", "{only_new}");

    // Without a REF, in the checkout: the branch it is on, as the server has it.
    let here_list = inst.fjo_in(&clone, ["commit", "list", "-L", "1", "--json", "sha"]);
    assert_eq!(here_list.assert_ok("commit list here").json()[0]["sha"], head.as_str());

    let viewed = fjo_r(inst, &repo, here, &["commit", "view", &head, "--json", "files"]);
    viewed.assert_ok("commit view").assert_says("f2.txt");
    fjo_r(inst, &repo, here, &["commit", "view", "feature"]).assert_ok("commit view by branch");

    // A `/` and a `#` in a branch's name, and a tag of the same name as a branch.
    commit_and_push(&clone, "feat/x#1", "f3.txt", "three\n", "Third change");
    let third = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    git(&clone, &["tag", "feat/x#1", &head]);
    git(&clone, &["push", "--quiet", "origin", "refs/tags/feat/x#1"]);
    let on_it = inst.fjo_in(&clone, ["commit", "list", "-L", "1", "--json", "sha"]);
    assert_eq!(on_it.assert_ok("the branch, not the tag").json()[0]["sha"], third.as_str());
    let viewed = inst.fjo_in(&clone, ["commit", "view", "--json", "sha"]);
    assert_eq!(viewed.assert_ok("the same").json()["sha"], third.as_str());
    let named = fjo_r(inst, &repo, here, &["commit", "view", "feat/x#1", "--json", "sha"]);
    // Of the two Forgejo looks up the tag, and compares the branch. Which is said, and the other
    // can be named.
    named.assert_ok("a name with a slash").assert_says("goes by the tag").assert_says(&head[..7]);
    assert_eq!(named.json()["sha"], head.as_str());
    for (name, sha) in [("heads/feat/x#1", &third), ("tags/feat/x#1", &head)] {
        for name in [name, &format!("refs/{name}")] {
            let one = fjo_r(inst, &repo, here, &["commit", "view", name, "--json", "sha"]);
            assert_eq!(one.assert_ok("one of the two").json()["sha"], sha.as_str(), "{name}");
            assert!(!one.stderr.contains("both"), "{}", one.stderr);
        }
    }
    let count = |head: &str| {
        let argv = ["commit", "compare", "main", head, "--json", "total_commits"];
        let run = fjo_r(inst, &repo, here, &argv);
        run.assert_ok("compare").json()["total_commits"].as_i64().expect("a count")
    };
    assert_eq!((count("feat/x#1"), count("heads/feat/x#1"), count("tags/feat/x#1")), (3, 3, 2));
    fjo_r(inst, &repo, here, &["branch", "create", "from-both", "-s", "feat/x#1"])
        .assert_code(2, "a write from either")
        .assert_says("tags/feat/x#1");
    fjo_r(inst, &repo, here, &["branch", "create", "from-both", "-s", "heads/feat/x#1"])
        .assert_ok("from the branch")
        .assert_says(&third[..7]);
    fjo_r(inst, &repo, here, &["commit", "compare", "main", "feat/x#1"])
        .assert_ok("compare a name with a slash")
        .assert_says("goes by the branch")
        .assert_says(&third[..7]);
    git(&clone, &["checkout", "--quiet", "feature"]);

    // A detached HEAD nobody pushed is not a commit without checks.
    git(&clone, &["checkout", "--quiet", "--detach"]);
    git(&clone, &["commit", "--quiet", "--allow-empty", "-m", "Never pushed"]);
    inst.fjo_in(&clone, ["commit", "status"]).assert_code(5, "unpushed").assert_says("push it");
    inst.fjo_in(&clone, ["commit", "view", "HEAD"]).assert_code(5, "nor by name");
    git(&clone, &["checkout", "--quiet", "feature"]);

    fjo_r(inst, &repo, here, &["commit", "diff", &head])
        .assert_ok("commit diff")
        .assert_says("+contents");
    fjo_r(inst, &repo, here, &["commit", "diff", "feature", "--patch"])
        .assert_ok("commit diff --patch")
        .assert_says("Second change");

    let compared = fjo_r(
        inst,
        &repo,
        here,
        &["commit", "compare", "main...feature", "--json", "total_commits"],
    );
    assert_eq!(compared.assert_ok("commit compare").json()["total_commits"], 2);
    fjo_r(inst, &repo, here, &["commit", "compare", "main", "feature"])
        .assert_ok("two positionals");
    fjo_r(inst, &repo, here, &["commit", "compare", "main..feature"]).assert_code(2, "two dots");
    fjo_r(inst, &repo, here, &["commit", "compare", "main...no-such-ref"])
        .assert_code(5, "an unknown side")
        .assert_says("no-such-ref");
    let owned = format!("main...{}:feature", repo.owner);
    let owned = fjo_r(inst, &repo, here, &["commit", "compare", &owned, "--json", "commits"]);
    let owned = owned.assert_ok("OWNER:REF").json();
    assert_eq!(owned["commits"][0]["files"][0]["filename"], "f2.txt", "{owned}");

    // HEAD is the checkout's: the server's is `main`.
    let at_head = inst.fjo_in(&clone, ["commit", "view", "HEAD", "--json", "sha"]);
    assert_eq!(at_head.assert_ok("HEAD here").json()["sha"], head.as_str());
    let at_head = ["commit", "compare", "main...HEAD", "--json", "total_commits"];
    let at_head = inst.fjo_in(&clone, at_head);
    assert_eq!(at_head.assert_ok("main...HEAD").json()["total_commits"], 2);
    fjo_r(inst, &repo, here, &["commit", "view", "HEAD"]).assert_code(2, "no checkout");

    fjo_r(inst, &repo, here, &["commit", "view", "no-such-ref"]).assert_code(5, "an unknown ref");

    publish(inst, &repo);
    assert_page(inst, &repo, here, &["commit", "list", "feature", "-w"]);
    assert_page(inst, &repo, here, &["commit", "list", "-w"]);
    assert_page(inst, &repo, here, &["commit", "list", "feature", "--path", "f1.txt", "-w"]);
    assert_page(inst, &repo, &clone, &["commit", "list", "-w"]);
    assert_page(inst, &repo, here, &["commit", "view", "feature", "-w"]);
    assert_page(inst, &repo, here, &["commit", "compare", "main...feature", "-w"]);

    // A file in Latin-1: `\xe9` is not UTF-8 on its own. A patch saved with `--output` keeps
    // that byte, where a decoded one would hold U+FFFD and no longer apply with `git am`.
    std::fs::write(clone.join("latin1.txt"), b"caf\xe9\n").expect("write a Latin-1 file");
    git(&clone, &["add", "latin1.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Latin-1 file"]);
    git(&clone, &["push", "--quiet", "origin", "feature"]);
    let latin1 = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let saved = dir.path().join("latin1.patch");
    let saved_arg = saved.to_string_lossy().into_owned();
    fjo_r(inst, &repo, here, &["commit", "diff", &latin1, "--patch", "--output", &saved_arg])
        .assert_ok("commit diff --patch --output");
    let bytes = std::fs::read(&saved).expect("the saved patch");
    assert!(bytes.windows(5).any(|w| w == b"caf\xe9\n"), "the Latin-1 byte was not kept");
    assert!(!bytes.windows(3).any(|w| w == "\u{fffd}".as_bytes()), "a byte was replaced");
}

/// Forgejo holds a merge back for a required check no status was posted for, and `pr checks` says
/// the same: 8 until it reports.
#[test]
fn a_required_check_that_never_reported_is_pending_until_it_does() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checks"], hits: ["repoGetBranch", "repoGetCombinedStatusByRef"]);
    let repo = TestRepo::create_initialized(inst, "required-check");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let clone = scratch.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "topic", "f.txt", "one\n", "Add f.txt");
    let body = Some(r#"{"title":"t","head":"topic","base":"main"}"#);
    let (code, said) = repo.api("POST", "pulls", body);
    assert_eq!(code, 201, "{said}");
    let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let here = scratch.path();
    let checks = || fjo_r(inst, &repo, here, &["pr", "checks", "1"]);

    checks().assert_code(0, "nothing reported and nothing required");
    // `**` takes the place of any rule name, so the branch's effective rule is what is read.
    let rule = r#"{"rule_name":"**","enable_status_check":true,"status_check_contexts":["ci/*"]}"#;
    let (code, said) = repo.api("POST", "branch_protections", Some(rule));
    assert_eq!(code, 201, "{said}");
    checks().assert_code(8, "required, nothing reported").assert_says("ci/* (required, not");
    post_status(&repo, &sha, "lint", "success");
    checks().assert_code(8, "required, another reported").assert_says("ci/* (required, not");
    // It answers "try again later" while it works out whether there is a conflict.
    let merge = || {
        eventually(Duration::from_secs(60), || {
            let (code, said) = repo.api("POST", "pulls/1/merge", Some(r#"{"Do":"merge"}"#));
            (!said.contains("try again later")).then_some((code, said))
        })
        .expect("an answer to the merge")
    };
    let (code, said) = merge();
    assert_eq!(code, 405, "Forgejo waits for it too: {said}");
    assert!(said.contains("required status checks"), "{said}");
    // The `*` of a context takes a `/`.
    post_status(&repo, &sha, "ci/build/linux", "success");
    checks().assert_ok("it reported");
    let (code, said) = merge();
    assert_eq!(code, 200, "{said}");
}

/// `pr checks --required` passes exactly where Forgejo's merge gate does: for a `warning`, a
/// skipped check, a context it cannot read, and with checks that nothing requires.
#[test]
fn required_checks_are_judged_as_forgejo_judges_them() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checks"], hits: ["repoGetBranch", "repoCreateStatus"]);
    let repo = TestRepo::create_initialized(inst, "required-states");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let clone = scratch.path().join("clone");
    repo.clone_to(&clone);
    let here = scratch.path();
    /// The required contexts, the statuses posted, and the exit code.
    type Case = (&'static str, &'static [(&'static str, &'static str)], i32);
    let cases: &[Case] = &[
        (r#"["ci/*"]"#, &[("ci/build", "warning")], 1),
        (r#"["ci/*"]"#, &[("ci/build", "success"), ("lint", "failure")], 0),
        (r#"["ci/*"]"#, &[("ci/build", "skipped")], 0),
        (r#"["ci["]"#, &[], 8),
        (r#"["ci["]"#, &[("ci/build", "skipped")], 8),
        (r#"["ci["]"#, &[("ci/build", "success"), ("lint", "warning")], 1),
        (r#"["ci["]"#, &[("ci/build", "success")], 0),
    ];
    for (i, (contexts, statuses, code)) in cases.iter().enumerate() {
        let (branch, base) = (format!("topic-{i}"), format!("base-{i}"));
        git(&clone, &["checkout", "--quiet", "main"]);
        git(&clone, &["push", "--quiet", "origin", &format!("main:refs/heads/{base}")]);
        commit_and_push(&clone, &branch, &format!("f{i}.txt"), "one\n", "Add a file");
        let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        let rule = format!(
            r#"{{"rule_name":"{base}","enable_status_check":true,"status_check_contexts":{contexts}}}"#
        );
        let (status, said) = repo.api("POST", "branch_protections", Some(&rule));
        assert_eq!(status, 201, "{said}");
        let body = format!(r#"{{"title":"t","head":"{branch}","base":"{base}"}}"#);
        let (status, said) = repo.api("POST", "pulls", Some(&body));
        assert_eq!(status, 201, "{said}");
        for (context, state) in *statuses {
            post_status(&repo, &sha, context, state);
        }
        let n = (i + 1).to_string();
        let what = format!("{contexts} with {statuses:?}");
        fjo_r(inst, &repo, here, &["pr", "checks", &n, "--required"]).assert_code(*code, &what);
        // It answers "try again later" while it works out whether there is a conflict.
        let (status, said) = eventually(Duration::from_secs(60), || {
            let path = format!("pulls/{n}/merge");
            let (status, said) = repo.api("POST", &path, Some(r#"{"Do":"merge"}"#));
            (!said.contains("try again later")).then_some((status, said))
        })
        .expect("an answer to the merge");
        assert_eq!(status == 200, *code == 0, "{what}: Forgejo said {status} {said}");
    }
}

/// `pr checks --watch` waits for the first check, follows a push, and ends with the checks' own
/// exit code, or with 8 at its timeout.
#[test]
fn a_watch_of_the_checks_ends_when_they_do() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checks"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "watch-checks");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    let clone = scratch.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "topic", "f.txt", "one\n", "Add f.txt");
    let body = Some(r#"{"title":"t","head":"topic","base":"main"}"#);
    let (code, said) = repo.api("POST", "pulls", body);
    assert_eq!(code, 201, "{said}");
    let here = scratch.path();
    let watch = |timeout: &str| {
        let argv = ["pr", "checks", "1", "--watch", "-i", "1", "--timeout", timeout];
        fjo_r(inst, &repo, here, &argv)
    };
    watch("2").assert_code(8, "no check reported").assert_says("fjo pr checks 1");

    let ended = std::thread::scope(|scope| {
        let watching = scope.spawn(|| watch("60"));
        std::thread::sleep(Duration::from_secs(2));
        // A push while it watches: the check that counts is on the new head.
        std::fs::write(clone.join("f.txt"), "two\n").expect("write a file in the clone");
        git(&clone, &["commit", "--quiet", "-am", "Change f.txt"]);
        git(&clone, &["push", "--quiet", "origin", "topic"]);
        let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
        post_status(&repo, &sha, "ci", "failure");
        watching.join().expect("the watch")
    });
    ended.assert_code(1, "the check on the new head failed");
}

#[test]
fn commit_status_follows_external_statuses_with_the_checks_exit_codes() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit status"], hits: ["repoCreateStatus"]);
    let repo = TestRepo::create_initialized(inst, "commit-status");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "main", "a.txt", "a\n", "Checked commit");
    let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let here = dir.path();

    post_status(&repo, &sha, "ci/x", "pending");
    fjo_r(inst, &repo, here, &["commit", "status", &sha])
        .assert_code(8, "pending")
        .assert_says("ci/x");
    // Without a REF, in the checkout on `main`: the same commit.
    inst.fjo_in(&clone, ["commit", "status"]).assert_code(8, "pending, here");

    post_status(&repo, &sha, "ci/y", "failure");
    fjo_r(inst, &repo, here, &["commit", "status", "main"]).assert_code(1, "a failure");
    let json = fjo_r(inst, &repo, here, &["commit", "status", "main", "--json", "sha,statuses"]);
    json.assert_code(1, "a failure under --json");
    assert_eq!(json.json()["sha"], sha.as_str());

    post_status(&repo, &sha, "ci/x", "success");
    post_status(&repo, &sha, "ci/y", "success");
    fjo_r(inst, &repo, here, &["commit", "status", &sha]).assert_ok("all green");

    // Forgejo pages the statuses, at most 50 at a time: a failure among 60 is found, whichever
    // page it is on.
    commit_and_push(&clone, "main", "many.txt", "b\n", "Many checks");
    let many = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    for n in 0..60 {
        let state = if n == 0 || n == 59 { "failure" } else { "success" };
        post_status(&repo, &many, &format!("ci/{n:02}"), state);
    }
    let run = fjo_r(inst, &repo, here, &["commit", "status", &many, "--json", "statuses,state"]);
    let all = run.assert_code(1, "a failure on some page").json();
    assert_eq!(all["statuses"].as_array().map(Vec::len), Some(60));
    assert_eq!(all["state"], "failure");
    post_status(&repo, &many, "ci/00", "success");
    post_status(&repo, &many, "ci/59", "success");
    fjo_r(inst, &repo, here, &["commit", "status", &many]).assert_ok("60 green checks");

    commit_and_push(&clone, "main", "b.txt", "b\n", "Unchecked commit");
    let none = fjo_r(inst, &repo, here, &["commit", "status", "main"]);
    assert_eq!(none.assert_ok("no checks").stdout, "", "no checks prints no table");
}

#[test]
fn commit_pr_finds_the_pull_request_that_merged_a_commit() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit pr"]);
    let repo = TestRepo::create_initialized(inst, "commit-pr-porcelain");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "topic", "t.txt", "t\n", "A change to merge");
    let (code, body) =
        repo.api("POST", "pulls", Some(r#"{"title":"merge me","head":"topic","base":"main"}"#));
    assert_eq!(code, 201, "could not open a pull request: {body}");
    let number =
        serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
            .as_u64()
            .expect("a number");
    // Forgejo refuses the merge until it has checked for conflicts.
    eventually(Duration::from_secs(60), || {
        let merge = Some(r#"{"Do":"merge"}"#);
        let (code, _) = repo.api("POST", &format!("pulls/{number}/merge"), merge);
        (200..300).contains(&code).then_some(())
    })
    .expect("the pull request is merged");
    let (_, body) = repo.api("GET", &format!("pulls/{number}"), None);
    let merged = serde_json::from_str::<serde_json::Value>(&body).expect("a pull request");
    let merge_sha = merged["merge_commit_sha"].as_str().expect("a merge commit").to_owned();

    let found =
        fjo_r(inst, &repo, dir.path(), &["commit", "pr", &merge_sha[..7], "--json", "number"]);
    assert_eq!(found.assert_ok("commit pr").json()["number"], number);
    fjo_r(inst, &repo, dir.path(), &["commit", "pr", &merge_sha[..7]]).assert_ok("human view");

    // The commit it brought in finds nothing, as the help says.
    let brought = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    fjo_r(inst, &repo, dir.path(), &["commit", "pr", &brought])
        .assert_code(5, "a commit the pull request brought in")
        .assert_says("merged as");
}

/// Forgejo resolves `heads/x` to the branch `x` also where a branch is really called `heads/x`, and
/// takes the full `refs/heads/heads/x` for that one, both where a commit is read and where a branch
/// is made: what the refusal suggests works.
#[test]
fn a_branch_that_is_really_called_heads_x_needs_its_full_name() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["branch create"], hits: ["repoCreateBranch", "repoGetSingleCommit"]);
    let repo = TestRepo::create_initialized(inst, "heads-x");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    let head = git(&clone, &["rev-parse", "HEAD"]);
    git(&clone, &["push", "--quiet", "origin", "HEAD:refs/heads/x"]);
    commit_and_push(&clone, "heads/x", "literal.txt", "literal\n", "the other one");
    let literal = git(&clone, &["rev-parse", "HEAD"]);
    let create = |name: &str, from: &str| {
        fjo_r(inst, &repo, dir.path(), &["branch", "create", name, "-s", from])
    };
    create("none", "heads/x")
        .assert_code(2, "either could be meant")
        .assert_says("refs/heads/heads/x");
    let (code, _) = repo.api("GET", "branches/none", None);
    assert_eq!(code, 404, "nothing is made");
    for (name, from, sha) in
        [("from-x", "refs/heads/x", &head), ("from-literal", "refs/heads/heads/x", &literal)]
    {
        create(name, from).assert_ok(from);
        let (_, body) = repo.api("GET", &format!("branches/{name}"), None);
        assert!(body.contains(sha.trim()), "{from}: {body}");
    }
}

#[test]
fn a_branch_is_created_listed_viewed_renamed_and_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "branch create", "branch list", "branch view", "branch rename", "branch delete"
    ]);
    let repo = TestRepo::create_initialized(inst, "branch-crud");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| fjo_r(inst, &repo, here, args);

    g(&["branch", "create", "b1"]).assert_ok("create from the default branch");
    let b2 = g(&["branch", "create", "b2", "--source", "b1", "--json", "name"]);
    assert_eq!(b2.assert_ok("create from b1").json()["name"], "b2");

    let listed = g(&["branch", "list", "--json", "name"]);
    let names: Vec<String> = listed
        .assert_ok("list")
        .json()
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|b| b["name"].as_str().map(str::to_owned))
        .collect();
    for want in ["main", "b1", "b2"] {
        assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
    }
    g(&["branch", "list"]).assert_ok("human list").assert_says("default");

    let viewed = g(&["branch", "view", "b1", "--json", "name,protected"]);
    assert_eq!(
        viewed.assert_ok("view").json(),
        serde_json::json!({"name": "b1", "protected": false})
    );

    // By a tag, and by a commit, which Forgejo is sent.
    let (code, body) = repo.api("POST", "tags", Some(r#"{"tag_name":"v1"}"#));
    assert_eq!(code, 201, "could not make a tag: {body}");
    g(&["branch", "create", "from-tag", "-s", "v1"]).assert_ok("create from a tag");
    g(&["branch", "create", "x", "-s", "nope"])
        .assert_code(5, "no such source")
        .assert_says("nope");
    g(&["branch", "create", "b1"])
        .assert_code(1, "a branch that is there")
        .assert_says("fjo branch view b1");
    g(&["branch", "create", "v1"]).assert_code(1, "a tag of that name").assert_says("tag");
    g(&["branch", "create", "feat/x"]).assert_ok("a name with a slash");
    g(&["branch", "view", "feat/x"]).assert_ok("view it");
    let found = g(&["branch", "list", "-S", "FEAT", "--jq", ".[].name"]);
    assert_eq!(found.assert_ok("-S").stdout, "feat/x\n");

    g(&["branch", "rename", "b2", "b1"]).assert_code(1, "rename onto a branch that is there");
    g(&["branch", "rename", "nope", "b9"]).assert_code(5, "rename what is not there");
    g(&["branch", "rename", "feat/x", "feat/y"]).assert_ok("rename a name with a slash");
    g(&["branch", "delete", "feat/y", "--yes"]).assert_ok("delete a name with a slash");
    g(&["branch", "rename", "b2", "b3"]).assert_ok("rename");
    g(&["branch", "view", "b3"]).assert_ok("the new name");
    g(&["branch", "view", "b2"]).assert_code(5, "the old name is gone");

    g(&["branch", "delete", "b1", "nope", "--yes"])
        .assert_code(5, "one missing of two exits as the miss");
    g(&["branch", "view", "b1"]).assert_ok("b1 was not deleted");
    g(&["branch", "delete", "b1", "b3", "--yes"]).assert_ok("delete both");
    g(&["branch", "view", "b1"]).assert_code(5, "b1 is gone");
    g(&["branch", "delete", "main", "--yes"]).assert_code(2, "the default branch is refused");

    // A deletion closes the pull requests from the branch and into it, so it has to be asked for.
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "topic", "t.txt", "t\n", "A change");
    commit_and_push(&clone, "on-topic", "u.txt", "u\n", "Another");
    let pull = |head: &str, base: &str| {
        let body = serde_json::json!({"title": "t", "head": head, "base": base}).to_string();
        let (code, said) = repo.api("POST", "pulls", Some(&body));
        assert_eq!(code, 201, "{said}");
        serde_json::from_str::<serde_json::Value>(&said).expect("JSON")["number"].clone()
    };
    let (from, into) = (pull("topic", "main"), pull("on-topic", "topic"));
    g(&["branch", "delete", "topic"])
        .assert_code(2, "asked first")
        .assert_says(&format!("#{from} (from it)"))
        .assert_says(&format!("#{into} (into it)"));
    g(&["branch", "delete", "topic", "--yes"])
        .assert_code(2, "--yes is not asking to close them")
        .assert_says("--close-prs");
    g(&["branch", "view", "topic"]).assert_ok("topic was not deleted");
    g(&["branch", "delete", "topic", "--close-prs", "--yes"])
        .assert_ok("delete")
        .assert_says("closes");
    for number in [from, into] {
        eventually(Duration::from_secs(60), || {
            let (_, said) = repo.api("GET", &format!("pulls/{number}"), None);
            said.contains(r#""state":"closed""#).then_some(())
        })
        .expect("closed with its branch");
    }

    // What `branch delete` counts on when somebody else was first: Forgejo answers a 500.
    let (code, body) = repo.api("DELETE", "branches/b1", None);
    assert_eq!(code, 500, "a missing branch is not a server error any more: {body}");

    g(&["branch", "rename", "main", "trunk"]).assert_ok("rename the default branch");
    let (_, body) = repo.api("GET", "", None);
    assert!(body.contains(r#""default_branch":"trunk""#), "{body}");
    g(&["branch", "rename", "trunk", "main"]).assert_ok("and back");

    publish(inst, &repo);
    assert_page(inst, &repo, here, &["branch", "list", "-w"]);
    assert_page(inst, &repo, here, &["branch", "view", "main", "-w"]);
}

#[test]
fn branch_protection_is_created_then_patched_without_losing_settings() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "branch protect", "branch unprotect", "branch protection list", "branch protection view"
    ]);
    let repo = TestRepo::create_initialized(inst, "branch-protect");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| fjo_r(inst, &repo, here, args);

    g(&["branch", "protect", "main", "--add-status-check", "ci/build"]).assert_ok("create");
    g(&["branch", "protect", "main", "--required-approvals", "2"]).assert_ok("patch");
    let rule = g(&[
        "branch",
        "protection",
        "view",
        "main",
        "--json",
        "required_approvals,status_check_contexts",
    ]);
    assert_eq!(
        rule.assert_ok("protection view").json(),
        serde_json::json!({"required_approvals": 2, "status_check_contexts": ["ci/build"]}),
        "a patch must not drop the status check"
    );

    // Created first: the rule allows no direct pushes, and creating a branch is one.
    g(&["branch", "create", "release/x"]).assert_ok("a release branch");
    g(&["branch", "protect", "--pattern", "release/*"]).assert_ok("a pattern rule");

    // A rule for one branch whose name is a glob escapes it.
    g(&["branch", "create", "feat{a,b}"]).assert_ok("a branch with glob characters");
    g(&["branch", "protect", "feat{a,b}"]).assert_ok("protect it");
    let list = g(&["branch", "protection", "list", "--json", "rule_name"]);
    let rules: Vec<String> = list
        .assert_ok("protection list")
        .json()
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|r| r["rule_name"].as_str().map(str::to_owned))
        .collect();
    assert!(rules.iter().any(|r| r == r"feat\{a,b\}"), "{rules:?}");
    g(&["branch", "protection", "list"]).assert_ok("human list");
    // Which Forgejo reads as that branch, and not as the two the unescaped glob would match.
    let protected = |b: &str| {
        let view = g(&["branch", "view", b, "--jq", ".protected"]);
        view.assert_ok("view").stdout.trim() == "true"
    };
    assert!(protected("feat{a,b}") && protected("release/x") && protected("main"));

    // Nobody deletes a protected branch, an administrator included, so none is tried.
    g(&["branch", "delete", "release/x", "--yes"])
        .assert_code(2, "delete a protected branch")
        .assert_says("branch unprotect 'release/*'");
    let (code, body) = repo.api("DELETE", "branches/release%2Fx", None);
    assert_eq!(code, 403, "{body}");

    // The allow-list goes on, and off again when nobody is left on it.
    let pushers = |args: &[&str]| {
        let mut all = vec!["branch", "protect", "main"];
        all.extend(args);
        all.extend(["--jq", "[.enable_push, .enable_push_whitelist, .push_whitelist_usernames]"]);
        g(&all).assert_ok("change the pushers").json()
    };
    let me = inst.user.as_str();
    assert_eq!(pushers(&["--add-pusher", "@me"]), serde_json::json!([true, true, [me]]));
    let kept = pushers(&["--add-status-check", "ci/lint"]);
    assert_eq!(kept, serde_json::json!([true, true, [me]]));
    assert_eq!(pushers(&["--remove-pusher", me]), serde_json::json!([false, false, []]));
    g(&["branch", "protect", "main", "--add-pusher", "no-such-user"])
        .assert_says("no-such-user")
        .assert_code(1, "a user there is not");

    // Checks on with none named are every check, which one added would replace.
    let body = Some(r#"{"enable_status_check":true,"status_check_contexts":[]}"#);
    let (code, said) = repo.api("PATCH", "branch_protections/main", body);
    assert_eq!(code, 200, "{said}");
    g(&["branch", "protection", "view", "main"])
        .assert_ok("view")
        .assert_says("status checks\tall");
    let add = ["branch", "protect", "main", "--add-status-check", "ci/build"];
    g(&add).assert_code(2, "fewer checks").assert_says("--replace-all-checks");
    g(&[&add[..], &["--replace-all-checks"]].concat()).assert_ok("on purpose");
    g(&["branch", "protect", "main", "--remove-status-check", "ci/build"])
        .assert_ok("the last one")
        .assert_says("requires none")
        .assert_says("not required");

    // With a deploy key on the list, nobody else on it is no reason to close it.
    let keyed =
        r#"{"enable_push":true,"enable_push_whitelist":true,"push_whitelist_deploy_keys":true}"#;
    let (code, body) = repo.api("PATCH", "branch_protections/main", Some(keyed));
    assert_eq!(code, 200, "{body}");
    pushers(&["--add-pusher", "@me"]);
    assert_eq!(pushers(&["--remove-pusher", "@me"]), serde_json::json!([true, true, []]));

    // A branch covered only by the pattern rule is refused, naming the rule.
    g(&["branch", "unprotect", "release/x", "--yes"])
        .assert_code(2, "covered by a pattern")
        .assert_says("release/*");

    g(&["branch", "unprotect", "main", "release/*", "feat{a,b}", "--yes"]).assert_ok("unprotect");
    let left = g(&["branch", "protection", "list", "--json", "rule_name"]);
    assert_eq!(left.assert_ok("emptied").json(), serde_json::json!([]));

    g(&["branch", "protect", "main", "--add-pusher", "someorg/team"])
        .assert_code(2, "a team on a user's repository");
    let still = g(&["branch", "protection", "list", "--json", "rule_name"]);
    assert_eq!(still.assert_ok("nothing written").json(), serde_json::json!([]));
}

/// Forgejo applies one rule to a branch: which one decides whether a new rule adds anything, and is
/// what `fjo` works out for itself for a branch that is not there.
#[test]
fn a_rule_is_not_made_where_it_would_weaken_another_or_never_apply() {
    let inst = instance_or_skip!();
    let repo = TestRepo::create_initialized(inst, "branch-rules");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let g = |args: &[&str]| fjo_r(inst, &repo, dir.path(), args);
    let applied = |b: &str| {
        let view = g(&["branch", "view", b, "--jq", ".effective_branch_protection_name"]);
        view.assert_ok("view").stdout.trim().to_owned()
    };
    let branches = ["rel/1", "rel/{a}", "Rel/2", "rel/z/x", "Dev", "vb", "v-"];
    for b in branches {
        g(&["branch", "create", b]).assert_ok("a branch");
    }

    let strict = ["--required-approvals", "3", "--add-pusher", "@me", "--add-status-check", "ci"];
    g(&[&["branch", "protect", "--pattern", "**"][..], &strict].concat()).assert_ok("cover all");
    g(&["branch", "protect", "main"])
        .assert_code(2, "a weaker rule of its own")
        .assert_says("--pattern '**'")
        .assert_says("--separate-rule");
    g(&["branch", "protect", "not-there"]).assert_code(2, "nor before there is a branch");
    g(&["branch", "protect", "rel/{a}", "--separate-rule"]).assert_code(2, "it never applies");
    assert_eq!(applied("main"), "**");

    let settings = "required_approvals,status_check_contexts,push_whitelist_usernames,enable_push";
    let own =
        g(&["branch", "protect", "main", "--separate-rule", "--required-approvals", "4", "--json"]
            .iter()
            .copied()
            .chain([settings])
            .collect::<Vec<_>>());
    assert_eq!(
        own.assert_ok("on purpose").assert_says("does not show").json(),
        serde_json::json!({
            "required_approvals": 4, "status_check_contexts": ["ci"],
            "push_whitelist_usernames": [inst.user], "enable_push": true,
        })
    );
    assert_eq!(applied("main"), "main");

    // An older glob, or a name, comes before a new glob: what says so is what Forgejo does.
    g(&["branch", "protect", "--pattern", "rel/*"])
        .assert_ok("a rule that never applies")
        .assert_says("come before rel/*")
        .assert_says("**");
    assert_eq!(applied("rel/1"), "**");
    g(&["branch", "unprotect", "**", "main", "rel/*", "--yes"]).assert_ok("remove all");

    // Names ignoring case.
    g(&["branch", "protect", "dev"]).assert_ok("before there is one: it is Dev's");
    assert_eq!(applied("Dev"), "dev");
    g(&["branch", "protect", "Dev", "--required-approvals", "2"]).assert_ok("the rule there is");
    let list =
        g(&["branch", "protection", "list", "--jq", ".[] | [.rule_name, .required_approvals]"]);
    assert_eq!(list.assert_ok("one rule").json(), serde_json::json!(["dev", 2]));
    g(&["branch", "unprotect", "DEV", "--yes"])
        .assert_code(2, "a removal takes the exact name")
        .assert_says("dev");
    assert_eq!(applied("Dev"), "dev");
    g(&["branch", "unprotect", "dev", "--yes"]).assert_ok("the exact name");

    // Forgejo renames a branch's rule with it, and then reads a glob in the new name.
    g(&["branch", "protect", "vb"]).assert_ok("its own rule");
    g(&["branch", "rename", "vb", "v{b}"])
        .assert_code(2, "it would open the branch")
        .assert_says("branch protect 'v{b}'");
    let (code, said) = repo.api("PATCH", "branches/vb", Some(r#"{"name":"v{b}"}"#));
    assert_eq!(code, 204, "{said}");
    assert_eq!(applied("v{b}"), "", "the rule v{{b}} is not one for v{{b}}");
    g(&["branch", "unprotect", "v{b}", "--yes"]).assert_ok("remove it");
    g(&["branch", "rename", "v{b}", "vb"]).assert_ok("and back");

    // Which rule `fjo` works out for a branch that is not there is the one Forgejo names for one
    // that is.
    let bare = TestRepo::create_initialized(inst, "branch-rules-bare");
    let none = |args: &[&str]| fjo_r(inst, &bare, dir.path(), args);
    for rule in ["rel/*", "rel/**", "[!v]*", "{Dev,v[a-c]}", "v?", r"rel/\{*", "?el/{1,2}*", "**"] {
        g(&["branch", "protect", "--pattern", rule]).assert_ok("one rule");
        none(&["branch", "protect", "--pattern", rule]).assert_ok("the same");
        for b in branches {
            let refused = none(&["branch", "protect", b, "--dry-run"]);
            assert_eq!(refused.code == Some(2), applied(b) == rule, "{rule} and {b}");
        }
        g(&["branch", "unprotect", rule, "--yes"]).assert_ok("remove it");
        none(&["branch", "unprotect", rule, "--yes"]).assert_ok("remove it");
    }
}

#[test]
fn tags_are_created_listed_viewed_and_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["tag create", "tag list", "tag view", "tag delete"]);
    let repo = TestRepo::create_initialized(inst, "tag-crud");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| fjo_r(inst, &repo, here, args);

    g(&["tag", "create", "v1"]).assert_ok("a lightweight tag");
    g(&["tag", "create", "v2", "--target", "main", "--message", "two"]).assert_ok("annotated");
    g(&["tag", "create", "v3", "--message", ""]).assert_code(2, "an empty message");

    let listed = g(&["tag", "list", "--json", "name"]);
    let names = listed.assert_ok("list").json().to_string();
    assert!(names.contains("\"v1\"") && names.contains("\"v2\""), "{names}");
    let v2 = g(&["tag", "view", "v2", "--json", "message"]);
    assert_eq!(v2.assert_ok("view").json()["message"].as_str().map(str::trim), Some("two"));

    // The commit a branch is at, and again a tag that is there.
    g(&["tag", "create", "rel/1.0", "--target", "main"]).assert_ok("a name with a slash");
    g(&["tag", "view", "rel/1.0"]).assert_ok("view it");
    g(&["tag", "create", "v1"]).assert_code(1, "a tag there is").assert_says("fjo tag view v1");
    g(&["tag", "create", "v9", "--target", "nope"]).assert_code(5, "no such target");
    // Annotated ones come first, and any other has its commit's message.
    let listed = g(&["tag", "list", "--jq", ".[] | .name + \": \" + .message"]);
    let listed = listed.assert_ok("list").stdout.clone();
    assert!(listed.starts_with("v2: two\n") && listed.contains("v1: Initial commit"), "{listed}");

    // A tag with a release goes with the release.
    let (code, body) = repo.api("POST", "releases", Some(r#"{"tag_name":"rel/1.0"}"#));
    assert_eq!(code, 201, "{body}");
    g(&["tag", "delete", "rel/1.0", "--yes"])
        .assert_code(1, "a tag with a release")
        .assert_says("fjo release delete rel/1.0");
    g(&["release", "delete", "rel/1.0", "--cleanup-tag", "--yes"]).assert_ok("as it says");
    g(&["tag", "view", "rel/1.0"]).assert_code(5, "the tag went too");

    g(&["tag", "delete", "v1", "nope", "--yes"])
        .assert_code(5, "one missing of two exits as the miss");
    g(&["tag", "delete", "v1", "v2", "--yes"]).assert_ok("delete both");
    g(&["tag", "view", "v1"]).assert_code(5, "v1 is gone");

    g(&["tag", "create", "v4"]).assert_ok("one more");
    publish(inst, &repo);
    assert_page(inst, &repo, here, &["tag", "list", "-w"]);
    assert_page(inst, &repo, here, &["tag", "view", "v4", "-w"]);
}

/// Forgejo looks the tag to delete up by its lower case: with `v1` and `V1` there, `DELETE
/// /tags/V1` deleted `v1`.
#[test]
fn a_tag_that_differs_only_in_case_is_not_deleted_for_another() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["tag delete", "tag create", "release delete"]);
    let repo = TestRepo::create_initialized(inst, "tag-twin");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    let g = |args: &[&str]| fjo_r(inst, &repo, &clone, args);
    let push = |args: &[&str]| git(&clone, &[&["push", "--quiet", "origin"], args].concat());
    let tags = || {
        let refs = git(&clone, &["ls-remote", "--tags", "origin"]);
        let names = refs.lines().filter_map(|l| l.split_once("refs/tags/"));
        names.map(|(_, name)| name.to_owned()).collect::<Vec<_>>()
    };
    for tag in ["v1", "V1", "w1"] {
        git(&clone, &["tag", tag]);
        push(&[&format!("refs/tags/{tag}")]);
    }

    let by_git = |tag: &str| format!("git push origin --delete refs/tags/{tag}");
    for (tag, twin) in [("v1", "V1"), ("V1", "v1")] {
        g(&["tag", "delete", tag, "--yes"])
            .assert_code(2, "another differs only in case")
            .assert_says(&format!("also has a git tag {twin}"))
            .assert_says(&by_git(tag));
    }
    assert_eq!(tags(), ["V1", "v1", "w1"], "neither was deleted");
    push(&["--delete", "refs/tags/v1"]);
    assert_eq!(tags(), ["V1", "w1"], "the one it was asked for");

    // The release of another tag, which the deletion with git makes a draft.
    g(&["release", "create", "other", "--draft"]).assert_ok("a draft");
    g(&["release", "edit", "other", "--tag", "W1", "--draft=false"]).assert_ok("publish it");
    let view = |field: &str| g(&["release", "view", "W1", "--json", field]).json()[field].clone();
    assert_eq!((view("tag_name"), view("draft")), ("W1".into(), false.into()));
    g(&["tag", "delete", "w1", "--yes"])
        .assert_code(2, "a release with a tag that differs only in case")
        .assert_says(&by_git("w1"))
        .assert_says("fjo release edit W1");
    push(&["--delete", "refs/tags/w1"]);
    assert_eq!(tags(), ["V1", "W1"], "the tag of the release stays");
    // What Forgejo does about a push, it does after git was answered.
    let drafted = || (view("draft") == true).then_some(());
    assert!(eventually(Duration::from_secs(60), drafted).is_some(), "the release is a draft");
    g(&["release", "edit", "W1", "--draft=false"]).assert_ok("as it says");
    assert_eq!((view("draft"), tags()), (false.into(), vec!["V1".to_owned(), "W1".to_owned()]));
}

/// A deleted draft leaves its row in Forgejo's list of tags when git never had the tag. `DELETE
/// /tags/v1` then finds the row of `V1`, removes that and answers 204, with `v1` still there.
#[test]
fn a_tag_that_stays_behind_a_deleted_draft_is_not_called_deleted() {
    let inst = instance_or_skip!();
    let repo = TestRepo::create_initialized(inst, "tag-row");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    let g = |args: &[&str]| fjo_r(inst, &repo, &clone, args);
    g(&["release", "create", "V1", "--draft"]).assert_ok("a draft whose tag git never had");
    git(&clone, &["tag", "v1"]);
    git(&clone, &["push", "--quiet", "origin", "refs/tags/v1"]);
    g(&["release", "delete", "V1", "--yes"]).assert_ok("the draft");
    let push = "git push origin --delete refs/tags/v1";
    g(&["tag", "delete", "v1", "--yes"]).assert_code(1, "it stays").assert_says(push);
    assert_eq!(repo.api("GET", "tags/v1", None).0, 200, "Forgejo answered 204 all the same");
    git(&clone, &["push", "--quiet", "origin", "--delete", "refs/tags/v1"]);
    g(&["tag", "view", "v1"]).assert_code(5, "as it says");
}

#[test]
fn tag_protection_resolves_patterns_to_ids() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["tag protect", "tag unprotect", "tag protection list"]);
    let repo = TestRepo::create_initialized(inst, "tag-protect");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| fjo_r(inst, &repo, here, args);

    g(&["tag", "protect", "v*"]).assert_code(2, "a rule that allows nobody");
    g(&["tag", "protect", "v*", "--add-allowed", &inst.user]).assert_ok("protect");
    let list = g(&["tag", "protection", "list", "--json", "name_pattern,whitelist_usernames"]);
    assert_eq!(
        list.assert_ok("protection list").json(),
        serde_json::json!([{"name_pattern": "v*", "whitelist_usernames": [inst.user]}])
    );
    g(&["tag", "protection", "list"]).assert_ok("human list");

    // Whoever is not on the list makes no such tag, an administrator included.
    let other = inst.scoped_user("tagger", &["write:repository"]).expect("a second user");
    let slug = repo.slug();
    g(&["tag", "protect", "v*", "--add-allowed", &other.name])
        .assert_ok("somebody without access to the repository")
        .assert_says(&other.name);
    let access = Some(r#"{"permission":"write"}"#);
    let (code, body) = repo.api("PUT", &format!("collaborators/{}", other.name), access);
    assert_eq!(code, 204, "{body}");
    g(&["tag", "protect", "v*", "--add-allowed", &other.name, "--remove-allowed", "@me"])
        .assert_ok("change who may");
    g(&["tag", "create", "v1"])
        .assert_code(1, "not on the list")
        .assert_says("fjo tag protection list");
    inst.fjo_as(&other.token, ["tag", "create", "v1", "-R", &slug]).assert_ok("on the list");
    g(&["tag", "delete", "v1", "--yes"]).assert_code(1, "not on the list");
    g(&["tag", "create", "w1"]).assert_ok("a tag the rule does not match");
    g(&["tag", "protect", "v*", "--remove-allowed", &other.name])
        .assert_code(2, "nobody left")
        .assert_says("tag unprotect 'v*'");

    // A regular expression, between slashes.
    g(&["tag", "protect", "/^r[0-9]+$/", "--add-allowed", &other.name]).assert_ok("a regex");
    g(&["tag", "create", "r12"]).assert_code(1, "it matches");
    g(&["tag", "create", "rx"]).assert_ok("it does not");
    g(&["tag", "unprotect", "/^r[0-9]+$/", "--yes"]).assert_ok("unprotect the regex");
    g(&["tag", "unprotect", "x*", "--yes"]).assert_code(2, "no such rule").assert_says("v*");
    g(&["tag", "unprotect", "v*", "--yes"]).assert_ok("unprotect");
    let left = g(&["tag", "protection", "list", "--json", "name_pattern"]);
    assert_eq!(left.assert_ok("emptied").json(), serde_json::json!([]));
}

/// The patterns `fjo` refuses are those Forgejo cannot read, and only those: a tag rule it cannot
/// read makes it fail every tag that is then made.
#[test]
fn the_patterns_fjo_refuses_are_the_ones_forgejo_cannot_read() {
    let inst = instance_or_skip!();
    let repo = TestRepo::create_initialized(inst, "globs");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let patterns = [
        "v[",
        "[a",
        "[]",
        "[!]",
        "[z-a]",
        "[a-z0-9]",
        "[a-]",
        r"[\]",
        "{a",
        "a}",
        "a]",
        "[!a-z]x",
        "[-a]",
        r"[\]]",
        r"[\!]",
        r"\[",
        "a\\",
        "**",
        "{a,b}",
        "/",
        "//",
        "//v/",
        "/v[/",
        "/(v/",
        "/v)/",
        "/*v/",
        "/v**/",
        "/(?=v)/",
        "/(?i)v/",
        "/(?x)v/",
        r"/\u0041/",
        r"/\Q.*\E/",
        "/v{/",
        "/v{1001}/",
        "/[[a]/",
        r"/\pL/",
        r"/\p{greek}\pl/",
        r"/\p{nosuch1}/",
    ];
    for (n, glob) in patterns.iter().enumerate() {
        let body = serde_json::json!({"name_pattern": glob, "whitelist_usernames": [inst.user]});
        let (code, said) = repo.api("POST", "tag_protections", Some(&body.to_string()));
        assert_eq!(code, 201, "{glob}: {said}");
        let id = serde_json::from_str::<serde_json::Value>(&said).expect("JSON")["id"].clone();
        let (made, _) = repo.api("POST", "tags", Some(&format!(r#"{{"tag_name":"t{n}"}}"#)));
        let argv = ["tag", "protect", glob, "--add-allowed", "@me", "--dry-run"];
        let refused = fjo_r(inst, &repo, dir.path(), &argv).code == Some(2);
        assert_eq!(refused, made == 500, "{glob}: making a tag answered {made}");
        repo.api("DELETE", &format!("tag_protections/{id}"), None);
    }
}
