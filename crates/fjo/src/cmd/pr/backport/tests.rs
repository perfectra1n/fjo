//! Against real repositories: what a cherry-pick leaves behind is git's to say.

use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;

use forgejo_core::context::git::GitCli;
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;
use forgejo_core::types::RepoSlug;
use forgejo_model::{Label, Milestone, PrBranchInfo};
use serde_json::{Value, json};

use super::landed::Landed;
use super::*;

use crate::cmd::support::testing;

const PULLS: &str = "/api/v1/repos/o/r/pulls";

/// A clone of a repository with `main` and `release/1`, both at `base`.
pub(super) struct Clone {
    dir: tempfile::TempDir,
    /// Every commit is a minute after the one before it, as `git rebase` can tell apart.
    clock: Cell<u32>,
}

impl Clone {
    fn new() -> Self {
        let clone = Self { dir: tempfile::tempdir().unwrap(), clock: Cell::new(0) };
        std::fs::create_dir(clone.dir.path().join("here")).unwrap();
        clone.sh(&["init", "-q", "--bare", "-b", "main", "../up.git"]);
        clone.sh(&["init", "-q", "-b", "main"]);
        for (key, value) in
            [("user.name", "t"), ("user.email", "t@example.org"), ("commit.gpgsign", "false")]
        {
            clone.sh(&["config", key, value]);
        }
        clone.sh(&["remote", "add", "origin", "../up.git"]);
        clone.commit("base", "f", "one\n");
        clone.sh(&["push", "-q", "origin", "main", "main:release/1", "main:release/2"]);
        clone
    }

    pub(super) fn here(&self) -> std::path::PathBuf {
        self.dir.path().join("here")
    }

    pub(super) fn git(&self) -> GitCli {
        GitCli::in_dir(self.here())
    }

    pub(super) fn sh(&self, args: &[&str]) -> String {
        let date = format!("2020-01-01T00:{:02}:00Z", self.clock.get());
        let out = fjo_testenv::git()
            .current_dir(self.here())
            .envs([("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub(super) fn commit(&self, subject: &str, file: &str, contents: &str) -> String {
        self.clock.set(self.clock.get() + 1);
        std::fs::write(self.here().join(file), contents).unwrap();
        self.sh(&["add", "-A"]);
        self.sh(&["commit", "-q", "--allow-empty", "-m", subject]);
        self.sh(&["rev-parse", "HEAD"])
    }

    /// A topic with two commits, and `main` one further than where it started.
    fn topic(&self) -> [String; 2] {
        self.sh(&["checkout", "-q", "-b", "topic"]);
        let commits = [self.commit("add a", "a", "a\n"), self.commit("add b", "b", "b\n")];
        self.sh(&["checkout", "-q", "main"]);
        self.commit("meanwhile", "m", "m\n");
        commits
    }

    /// What landed of `topic`, which started from what was pushed.
    fn landed(&self) -> Vec<String> {
        self.landed_from(&self.sh(&["rev-parse", "origin/main"]))
    }

    fn landed_from(&self, base: &str) -> Vec<String> {
        self.all_landed_from(base).picks
    }

    fn all_landed_from(&self, base: &str) -> Landed {
        landed(
            &self.git(),
            &self.sh(&["rev-parse", "main"]),
            base,
            &self.sh(&["rev-parse", "topic"]),
        )
        .unwrap()
    }

    fn ids(&self, range: &str) -> Vec<String> {
        self.sh(&["rev-list", "--reverse", range]).lines().map(str::to_owned).collect()
    }

    pub(super) fn at(&self, refname: &str) -> String {
        self.sh(&["ls-remote", "origin", refname]).split('\t').next().unwrap().to_owned()
    }

    /// Whatever else happened, the clone is on `main`, with nothing changed and no backport about.
    pub(super) fn assert_nothing_left(&self) {
        assert_eq!(self.sh(&["branch", "--list", "--format=%(refname:short)", "backport*"]), "");
        assert_eq!(self.sh(&["worktree", "list"]).lines().count(), 1);
        assert_eq!(self.sh(&["branch", "--show-current"]), "main");
        assert_eq!(self.sh(&["status", "--porcelain"]), "");
        assert!(!self.here().join(".git/fjo").exists());
        assert!(!self.sh(&["config", "--list", "--local"]).contains("fjo-backport"));
    }
}

/// A merge commit names what it merged.
#[test]
fn of_a_merge_it_is_what_was_merged() {
    let clone = Clone::new();
    let topic = clone.topic();
    clone.sh(&["merge", "-q", "--no-ff", "-m", "merge", "topic"]);
    assert_eq!(clone.landed(), topic);

    // Rebased first, so that the head is not among its parents.
    let clone = Clone::new();
    clone.topic();
    clone.sh(&["checkout", "-q", "-b", "rebased", "topic"]);
    clone.sh(&["rebase", "-q", "main"]);
    clone.sh(&["checkout", "-q", "main"]);
    clone.sh(&["merge", "-q", "--no-ff", "-m", "merge", "rebased"]);
    assert_eq!(clone.landed(), clone.ids("main^1..rebased"));
}

/// Bug this prevents: of a pull request that was rebased onto the base, the last commit alone
/// backported, which with a `REBASE_TEMPLATE.md` has a message of its own.
#[test]
fn of_a_rebase_it_is_every_commit_of_it() {
    for amend in [false, true] {
        let clone = Clone::new();
        clone.topic();
        clone.sh(&["cherry-pick", "main..topic"]);
        if amend {
            clone.sh(&["commit", "-q", "--amend", "-m", "add b (#42)"]);
        }
        assert_eq!(clone.landed(), clone.ids("main~2..main"));
    }
}

/// A rebase leaves out what the base had already.
#[test]
fn of_a_rebase_that_dropped_a_commit_it_is_the_rest() {
    let clone = Clone::new();
    let [_, b] = clone.topic();
    clone.commit("a by another way", "a", "a\n");
    clone.sh(&["cherry-pick", &b]);
    assert_eq!(clone.landed(), clone.ids("main~1..main"));
}

#[test]
fn of_a_squash_it_is_the_one_commit() {
    let clone = Clone::new();
    clone.topic();
    clone.sh(&["merge", "-q", "--squash", "topic"]);
    // As its author, and named like one of its commits.
    clone.commit("add b", "b", "b\n");
    assert_eq!(clone.landed(), clone.ids("main~1..main"));
}

/// Bug this prevents: what the base brought into the head backported with it, or the head refused
/// as a merge commit.
#[test]
fn of_a_fast_forward_it_is_the_heads_own_commits() {
    let clone = Clone::new();
    let topic = clone.topic();
    // Where Forgejo says it starts, once it has the base's commits.
    let base = clone.sh(&["rev-parse", "main"]);
    clone.sh(&["checkout", "-q", "topic"]);
    clone.sh(&["merge", "-q", "-m", "merge main", "main"]);
    clone.sh(&["checkout", "-q", "main"]);
    clone.sh(&["merge", "-q", "--ff-only", "topic"]);
    assert_eq!(clone.landed_from(&base), topic);
}

/// Bug this prevents: what somebody changed in a merge commit missing in the backport without a word.
#[test]
fn a_merge_with_changes_of_its_own_is_told_from_a_plain_one() {
    let clone = Clone::new();
    clone.topic();
    clone.sh(&["checkout", "-q", "topic"]);
    clone.sh(&["merge", "-q", "-m", "plain", "main"]);
    clone.sh(&["checkout", "-q", "main"]);
    clone.commit("the base's b", "b", "theirs\n");
    clone.sh(&["checkout", "-q", "topic"]);
    assert!(!clone.git().try_run(&["merge", "-q", "main"]).unwrap().ok, "a conflict");
    // The side of the head as it was, which no comparison with the parents shows.
    clone.sh(&["checkout", "-q", "--ours", "b"]);
    clone.commit("resolved", "extra", "x\n");
    let start = clone.sh(&["rev-parse", "main~2"]);
    clone.sh(&["checkout", "-q", "main"]);

    for argv in [&["merge", "-q", "--ff-only", "topic"][..], &["merge", "-q", "--no-ff", "topic"]] {
        let before = clone.sh(&["rev-parse", "main"]);
        clone.sh(argv);
        let from = if argv.contains(&"--ff-only") { &before } else { &start };
        let landed = clone.all_landed_from(from);
        assert_eq!(landed.picks.len(), 2, "{argv:?}");
        let [plain, resolved] = &landed.merges[..] else { panic!("{:?}", landed.merges) };
        assert!(plain.name.ends_with(" plain") && plain.changes.is_empty(), "{plain:?}");
        assert!(resolved.name.ends_with(" resolved"), "{resolved:?}");
        assert_eq!(resolved.changes, ["b", "extra"]);
        clone.sh(&["reset", "-q", "--hard", &before]);
    }

    // A squash has it all.
    clone.sh(&["merge", "-q", "--squash", "topic"]);
    clone.commit("squashed", "z", "z\n");
    assert!(clone.all_landed_from(&start).merges.is_empty());
}

/// Bug this prevents: part of a pull request backported without a word, since a shallow clone does
/// not have the rest.
#[test]
fn a_shallow_clone_is_refused() {
    let clone = Clone::new();
    clone.topic();
    clone.sh(&["cherry-pick", "main..topic"]);
    clone.sh(&["push", "-q", "origin", "main", "topic"]);
    let url = format!("file://{}", clone.dir.path().join("up.git").display());
    clone.sh(&["clone", "-q", "--depth=1", "--no-single-branch", &url, "../shallow"]);
    let git = GitCli::in_dir(clone.dir.path().join("shallow"));
    let [main, topic, base] =
        ["main", "topic", "origin/release/1"].map(|r| clone.sh(&["rev-parse", r]));
    let e = landed(&git, &main, &base, &topic).unwrap_err();
    assert!(format!("{e:?}").contains("--unshallow"), "{e:?}");
}

/// Pull request 42 of `o/r`, whose two commits were merged into `main`.
pub(super) fn merged() -> (Clone, Found, Vec<String>) {
    let clone = Clone::new();
    let picks = clone.topic().to_vec();
    clone.sh(&["merge", "-q", "--no-ff", "-m", "merge", "topic"]);
    clone.sh(&["branch", "-q", "-D", "topic"]);
    clone.sh(&["push", "-q", "origin", "main"]);
    let pr = PullRequest {
        number: 42.into(),
        title: "Fix it".into(),
        body: "Why.".into(),
        labels: vec![Label { id: 3.into(), ..Label::default() }],
        milestone: Some(Milestone { id: 5.into(), ..Milestone::default() }),
        base: Some(PrBranchInfo { r#ref: "main".into(), ..PrBranchInfo::default() }),
        ..PullRequest::default()
    };
    (clone, Found { slug: RepoSlug::new("o", "r"), pr }, picks)
}

pub(super) fn origin() -> Pushing {
    Pushing { remote: "origin".into(), tracks: true }
}

fn opened() -> Value {
    json!({"number": 43, "html_url": "https://forge.test/o/r/pulls/43", "base": {"ref": "release/1"}})
}

fn forge(answer: Canned) -> Arc<FakeTransport> {
    Arc::new(testing::on(testing::transport(), "POST", PULLS, answer))
}

pub(super) fn accepting() -> Arc<FakeTransport> {
    forge(Canned::json(201, opened().to_string()))
}

/// The backport of 42 to `to`, its target looked up first.
async fn backport(
    (clone, found, picks): &(Clone, Found, Vec<String>),
    to: &str,
    keep: bool,
    fake: &Arc<FakeTransport>,
) -> Result<Option<PullRequest>> {
    let (git, api) = (clone.git(), testing::api(Arc::clone(fake)));
    let open = |dir: &Path| Box::new(GitCli::in_dir(dir)) as Box<dyn GitCtx>;
    let cx = Backport {
        open: &open,
        picks,
        keep,
        named_milestone: None,
        host: "forge.test".into(),
        remote: "origin",
        to: Opening { git: &git, api: &api, found, pushing: &origin(), milestone: Some(5) },
    };
    let target = cx.target(to, None)?;
    cx.make(&target).await
}

/// Bug this prevents: an ignored file replaced by the one that a picked commit adds, or the
/// checkout left on another branch.
#[tokio::test]
async fn a_backport_is_pushed_and_opened_without_touching_the_checkout() {
    let scene = merged();
    let clone = &scene.0;
    clone.sh(&["rm", "-q", "--cached", "a"]);
    std::fs::write(clone.here().join(".git/info/exclude"), "a\n").unwrap();
    clone.sh(&["commit", "-q", "-m", "ignore a"]);
    std::fs::write(clone.here().join("a"), "mine\n").unwrap();

    let fake = accepting();
    let made = backport(&scene, "release/1", false, &fake).await.unwrap().expect("opened");
    assert_eq!(made.number.get(), 43);
    assert_eq!(std::fs::read_to_string(clone.here().join("a")).unwrap(), "mine\n");
    let pushed = clone.at("refs/heads/backport-42-release-1");
    let range = format!("{}..{pushed}", clone.at("refs/heads/release/1"));
    assert_eq!(clone.ids(&range).len(), 2);
    let message = clone.sh(&["log", "-1", "--format=%B", &pushed]);
    assert!(message.contains(&format!("(cherry picked from commit {})", scene.2[1])), "{message}");
    assert_eq!(
        testing::body(&fake, "POST", PULLS),
        json!({
            "title": "Fix it (backport of #42 to release/1)",
            "body": "Backport of #42 to release/1.\n\nWhy.",
            "base": "release/1", "head": "backport-42-release-1",
            "labels": [3], "milestone": 5,
        })
    );
    clone.sh(&["branch", "-q", "-D", "backport-42-release-1"]);
    clone.assert_nothing_left();
}

/// Bug this prevents: the commits picked onto the branch of the user, when git in the worktree
/// works on another repository than that.
#[tokio::test]
async fn nothing_is_picked_where_another_branch_is_checked_out() {
    let (clone, found, picks) = &merged();
    let (git, api) = (clone.git(), testing::api(accepting()));
    let before = clone.sh(&["rev-parse", "main"]);
    let open = |_: &Path| Box::new(clone.git()) as Box<dyn GitCtx>;
    let to = Opening { git: &git, api: &api, found, pushing: &origin(), milestone: None };
    let host = "forge.test".into();
    let cx = Backport {
        open: &open,
        picks,
        keep: true,
        named_milestone: None,
        host,
        remote: "origin",
        to,
    };
    let e = cx.make(&cx.target("release/1", None).unwrap()).await.unwrap_err();
    assert!(e.to_string().contains("git has main checked out"), "{e}");
    assert_eq!(clone.sh(&["rev-parse", "main"]), before);
    // What is in it cannot be told then, so the worktree is not removed either.
    let record = Record::unfinished(&git, None).unwrap();
    assert!(record.worktree.is_some_and(|dir| dir.exists()));
}

/// Make `to` conflict with what 42 did to `b`.
pub(super) fn conflicting(clone: &Clone, to: &str) {
    clone.sh(&["checkout", "-q", "-b", "other", &format!("origin/{to}")]);
    clone.commit("another b", "b", "other\n");
    clone.sh(&["push", "-q", "origin", &format!("HEAD:{to}")]);
    clone.sh(&["checkout", "-q", "main"]);
}

#[tokio::test]
async fn a_conflict_leaves_nothing_behind() {
    let scene = merged();
    conflicting(&scene.0, "release/1");
    let fake = accepting();
    let e = backport(&scene, "release/1", false, &fake).await.unwrap_err();
    assert_eq!(e.exit_code(), 1);
    let said = format!("{e:?}");
    assert!(said.contains("conflicts in b") && said.contains("--keep"), "{said}");
    assert!(testing::requests(&fake).is_empty());
    scene.0.assert_nothing_left();
    assert!(backport(&scene, "release/2", false, &fake).await.unwrap().is_some());
}

/// Bug this prevents: a half-resolved backport pushed, or what was not committed in its worktree
/// deleted with it.
#[tokio::test]
async fn a_kept_conflict_is_finished_once_it_is_resolved() {
    let scene = merged();
    let clone = &scene.0;
    conflicting(clone, "release/1");
    let fake = accepting();
    let e = backport(&scene, "release/1", true, &fake).await.unwrap_err();
    let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
    let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
    let git = clone.git();
    let record = Record::unfinished(&git, None).unwrap();
    let dir = record.worktree.clone().expect("a worktree");
    assert_eq!(retry, ["fjo pr backport --continue --branch backport-42-release-1"]);
    let again = backport(&scene, "release/1", true, &fake).await.unwrap_err().to_string();
    assert!(again.contains("is an unfinished backport of o/r#42"), "{again}");

    let open = |dir: &Path| Box::new(GitCli::in_dir(dir)) as Box<dyn GitCtx>;
    let refused = |why: &str| {
        let e = finish_picking(&git, &record, open, YesArg::default()).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    };
    refused("conflicts in");
    std::fs::write(dir.join("b"), "both\n").unwrap();
    let there = |args: &[&str]| clone.sh(&[&["-C", dir.to_str().unwrap()], args].concat());
    refused("still, in b;");
    there(&["add", "b"]);
    std::fs::write(dir.join("b"), "one more thing\n").unwrap();
    refused("`git add` those that belong to it");
    there(&["checkout", "-q", "b"]);
    // Nothing asks for the message.
    clone.sh(&["config", "core.editor", "false"]);
    finish_picking(&git, &record, open, YesArg::default()).unwrap();
    assert_eq!(there(&["show", "HEAD:b"]), "both");
    let message = there(&["log", "-1", "--format=%B"]);
    assert!(message.starts_with("add b\n\n(cherry picked from"), "{message}");
    assert!(!message.contains("Conflicts"), "{message}");
    std::fs::write(dir.join("b"), "one more thing\n").unwrap();
    refused("commit those that belong to it");
    there(&["checkout", "-q", "b"]);
    std::fs::write(dir.join("notes"), "mine\n").unwrap();
    finish_picking(&git, &record, open, YesArg::default()).unwrap();

    let api = testing::api(Arc::clone(&fake));
    let opening =
        Opening { git: &git, api: &api, found: &scene.1, pushing: &origin(), milestone: None };
    opening.finish(&record).await.unwrap();
    let (tree, pushed) = (GitCli::in_dir(&dir), clone.at("refs/heads/backport-42-release-1"));
    let (branch, kept) = (&record.branch, Some(pushed.as_str()));
    let remove = || Leaving { dir: &dir, tree: &tree, branch, kept, ours: None }.remove(&git);
    remove();
    assert!(dir.join("notes").exists(), "a file nobody committed is not deleted");
    std::fs::write(clone.here().join(".git/info/exclude"), "notes\n").unwrap();
    remove();
    assert!(dir.join("notes").exists(), "and not when git ignores it");
    std::fs::remove_file(dir.join("notes")).unwrap();
    remove();
    clone.sh(&["branch", "-q", "-D", "backport-42-release-1"]);
    clone.assert_nothing_left();
}

/// Bug this prevents: only the commit at which it stopped in the backport, when others come after it,
/// or one of them with conflicts of its own taken for done.
#[tokio::test]
async fn going_on_picks_the_commits_that_are_left() {
    let scene = merged();
    let clone = &scene.0;
    clone.sh(&["checkout", "-q", "-b", "other", "origin/release/1"]);
    clone.commit("another a", "a", "other\n");
    clone.commit("another b", "b", "other\n");
    clone.sh(&["push", "-q", "origin", "HEAD:release/1"]);
    clone.sh(&["checkout", "-q", "main"]);
    backport(&scene, "release/1", true, &accepting()).await.unwrap_err();
    let git = clone.git();
    let record = Record::unfinished(&git, None).unwrap();
    let dir = record.worktree.clone().expect("a worktree");
    let open = |dir: &Path| Box::new(GitCli::in_dir(dir)) as Box<dyn GitCtx>;
    let there = |args: &[&str]| clone.sh(&[&["-C", dir.to_str().unwrap()], args].concat());

    std::fs::write(dir.join("a"), "both\n").unwrap();
    there(&["add", "a"]);
    let e = finish_picking(&git, &record, open, YesArg::default()).unwrap_err();
    assert!(format!("{e:?}").contains("conflicts in b"), "{e:?}");
    // As the target has it: nothing is left of that commit.
    there(&["checkout", "-q", "--ours", "b"]);
    there(&["add", "b"]);
    finish_picking(&git, &record, open, YesArg::default()).unwrap();
    let range = format!("{}..HEAD", record.onto);
    assert_eq!(there(&["log", "--format=%s", &range]), "add a");
}

/// Bug this prevents: a commit left out of the backport as one that changes nothing, because git had
/// resolved its conflict as it was once before, in favour of the target.
#[tokio::test]
async fn a_conflict_that_git_remembers_is_still_a_conflict() {
    let scene = merged();
    let clone = &scene.0;
    clone.sh(&["config", "rerere.enabled", "true"]);
    clone.sh(&["config", "rerere.autoupdate", "true"]);
    conflicting(clone, "release/1");
    clone.sh(&["checkout", "-q", "other"]);
    let picked = clone.git().try_run(&["cherry-pick", &scene.2[1]]).unwrap();
    assert!(!picked.ok, "a conflict");
    std::fs::write(clone.here().join("b"), "other\n").unwrap();
    clone.sh(&["add", "b"]);
    clone.sh(&["commit", "-q", "--allow-empty", "-m", "nothing of it"]);
    clone.sh(&["checkout", "-q", "main"]);

    let e = backport(&scene, "release/1", false, &accepting()).await.unwrap_err();
    assert!(format!("{e:?}").contains("conflicts in b"), "{e:?}");
    clone.assert_nothing_left();
}

/// Bug this prevents: a backport whose push failed picked again by the next try, or its commits
/// lost, when all that is left is to push it.
#[tokio::test]
async fn a_failed_push_or_request_is_finished_from_where_it_was() {
    let scene = merged();
    let clone = &scene.0;
    let hook = clone.dir.path().join("up.git/hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let left_with = |e: Error, step: &str| {
        let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(what, "branch backport-42-release-1 has the backport to release/1");
        assert_eq!(failed[0].0, step);
        assert_eq!(
            retry[0].to_string(),
            "fjo pr backport --continue --branch backport-42-release-1"
        );
    };
    let fake = accepting();
    left_with(backport(&scene, "release/1", false, &fake).await.unwrap_err(), "push it to origin");
    assert!(testing::requests(&fake).is_empty());
    std::fs::remove_file(&hook).unwrap();

    let git = clone.git();
    let record = Record::unfinished(&git, None).unwrap();
    assert_eq!(record.worktree, None, "it is picked");
    finish_picking(&git, &record, |_| panic!("no worktree"), YesArg::default()).unwrap();
    let finish = async |fake: &Arc<FakeTransport>| {
        let api = testing::api(Arc::clone(fake));
        let opening =
            Opening { git: &git, api: &api, found: &scene.1, pushing: &origin(), milestone: None };
        opening.finish(&record).await
    };
    let refused = forge(Canned::json(403, r#"{"message":"no"}"#));
    left_with(finish(&refused).await.unwrap_err(), "open its pull request");

    // The answer to the request that opened it was lost.
    let mut from = opened();
    from["head"] = json!({"ref": "backport-42-release-1", "repo": {"full_name": "o/r"}});
    let exists = forge(Canned::json(409, r#"{"message":"pull request already exists"}"#));
    let exists = Arc::into_inner(exists).unwrap();
    let list = testing::one_page(&json!([from]).to_string());
    let exists = testing::on(exists, "GET", PULLS, list);
    let one = Canned::json(200, from.to_string());
    let exists = Arc::new(testing::on(exists, "GET", &format!("{PULLS}/43"), one));
    assert_eq!(finish(&exists).await.unwrap().number.get(), 43);
    assert!(Record::unfinished(&git, None).is_err(), "forgotten");
}

#[tokio::test]
async fn a_target_that_has_the_change_is_left_out() {
    let scene = merged();
    let clone = &scene.0;
    let fake = accepting();
    assert!(backport(&scene, "main", false, &fake).await.unwrap().is_none());
    // In a commit of its own.
    clone.sh(&["checkout", "-q", "--detach", "origin/release/1"]);
    std::fs::write(clone.here().join("a"), "a\n").unwrap();
    clone.commit("a and b", "b", "b\n");
    clone.sh(&["push", "-q", "origin", "HEAD:release/1"]);
    clone.sh(&["checkout", "-q", "main"]);
    assert!(backport(&scene, "release/1", false, &fake).await.unwrap().is_none());
    assert!(testing::requests(&fake).is_empty());
    clone.assert_nothing_left();
}

/// Bug this prevents: a branch of somebody else's taken for the backport's, here or on the
/// server.
#[tokio::test]
async fn a_name_that_is_taken_is_refused_before_anything_is_made() {
    let scene = merged();
    let clone = &scene.0;
    let fake = accepting();
    let refused = async |to: &str, why: &str| {
        let e = backport(&scene, to, false, &fake).await.unwrap_err();
        assert!(e.to_string().contains(why), "{e}");
        assert_eq!(e.exit_code(), 2);
    };
    refused("release/9", "origin has no branch release/9").await;
    clone.sh(&["push", "-q", "origin", "main:refs/heads/backport-42-release-2"]);
    refused("release/2", "origin has a branch backport-42-release-2 already").await;
    clone.sh(&["branch", "backport-42-release-1"]);
    refused("release/1", "there is a branch backport-42-release-1 already").await;
    assert_eq!(clone.sh(&["worktree", "list"]).lines().count(), 1);
}

/// Bug this prevents: git's failure to commit, for want of a name to do it under, said to be a
/// conflict in no file.
#[tokio::test]
async fn a_commit_git_cannot_make_is_no_conflict() {
    let scene = merged();
    scene.0.sh(&["config", "user.useConfigOnly", "true"]);
    scene.0.sh(&["config", "user.email", ""]);
    scene.0.sh(&["config", "user.name", ""]);
    let e = backport(&scene, "release/1", true, &accepting()).await.unwrap_err();
    let ErrorKind::GitFailed { stderr, .. } = e.kind() else { panic!("{e:?}") };
    assert!(!stderr.contains("conflicts in"), "{stderr}");
    scene.0.assert_nothing_left();
}

#[test]
fn only_a_merged_pull_request_is_backported() {
    let run = |pr: Value| {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, pr.to_string()),
        );
        let argv = ["pr", "backport", "42", "--to", "release/1"];
        testing::run_argv(&argv, Arc::new(fake), testing::checkout).unwrap_err().to_string()
    };
    assert!(run(json!({"number": 42, "state": "closed"})).contains("#42 is not merged"));
    let no_base = json!({"number": 42, "merged": true, "merge_commit_sha": "abc"});
    assert!(run(no_base).contains("does not say which branch"));
}

/// Bug this prevents: a backport made and then pushed to the fork that `origin` pushes to, or not
/// at all.
#[test]
fn a_backport_needs_a_remote_that_pushes_to_the_repository() {
    const BASE: &str = "https://forge.test/o/r.git";
    let git = || {
        let git = forgejo_core::context::git::FakeGit::repo().with_branch("main");
        git.with_split_remote("origin", BASE, "https://forge.test/me/r.git")
    };
    let pr = json!({
        "number": 42, "merged": true, "merge_commit_sha": "abc",
        "base": {"ref": "main", "repo": {"full_name": "o/r", "clone_url": BASE}},
    });
    let one = Canned::json(200, pr.to_string());
    let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/42", one);
    let argv = ["pr", "backport", "42", "--to", "release/1", "-R", "o/r"];
    let e = testing::run_argv(&argv, Arc::new(fake), git).unwrap_err();
    assert!(e.to_string().contains("no git remote in this checkout pushes to o/r"), "{e}");
    assert_eq!(e.exit_code(), 2);
}

#[test]
fn what_the_flags_contradict_is_refused() {
    #[derive(clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }
    let parsed = |words: &[&str]| <Harness as clap::Parser>::try_parse_from(words).map(|h| h.args);
    for words in [
        &["x", "42", "--continue"][..],
        &["x", "--continue", "--to", "a"],
        &["x", "--continue", "--keep"],
    ] {
        assert!(parsed(words).is_err(), "{words:?}");
    }
    assert!(check(&parsed(&["x", "42"]).unwrap()).is_err());
    let two = parsed(&["x", "42", "--to", "a", "--to", "b", "--branch", "n"]).unwrap();
    assert!(check(&two).is_err());
    assert!(check(&parsed(&["x", "42", "--to", "a", "--yes"]).unwrap()).is_err());
    assert!(check(&parsed(&["x", "--continue", "--yes"]).unwrap()).is_ok());
    assert!(check(&parsed(&["x", "--continue", "--branch", "n"]).unwrap()).is_ok());
}
