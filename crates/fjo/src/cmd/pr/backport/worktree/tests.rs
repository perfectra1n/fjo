//! What becomes of a worktree that somebody may have worked in.

use std::sync::Arc;

use forgejo_core::context::git::GitCli;
use forgejo_core::http::FakeTransport;

use super::super::tests::{Clone, accepting, conflicting, merged, origin};
use super::super::*;
use crate::cmd::support::testing;
use crate::output::capture::said_by;

/// A backport of 42 to `release/1` that is stopped at a conflict in `b`, its worktree kept.
struct Stopped {
    scene: (Clone, Found, Vec<String>),
    record: Record,
    dir: std::path::PathBuf,
}

impl Stopped {
    async fn on(branch: &str) -> Self {
        let scene = merged();
        conflicting(&scene.0, "release/1");
        make(&scene, branch, true, &accepting()).await.unwrap_err();
        let record = Record::unfinished(&scene.0.git(), Some(&branch.parse().unwrap())).unwrap();
        let dir = record.worktree.clone().expect("a worktree");
        Self { scene, record, dir }
    }

    fn there(&self, args: &[&str]) -> String {
        self.scene.0.sh(&[&["-C", self.dir.to_str().unwrap()], args].concat())
    }

    fn resolve(&self) {
        std::fs::write(self.dir.join("b"), "both\n").unwrap();
        self.there(&["add", "b"]);
    }

    fn go_on(&self) -> Result<String> {
        finish_picking(&self.scene.0.git(), &self.record, open, YesArg::default())
    }

    /// Remove the worktree as after a push of what `finish_picking` answered, and what is said.
    fn remove(&self, pushed: &str) -> (bool, String) {
        let (dir, tree) = (&self.dir, GitCli::in_dir(&self.dir));
        let branch = &self.record.branch;
        let leaving = Leaving { dir, tree: &tree, branch, kept: Some(pushed), ours: None };
        said_by(|| leaving.remove(&self.scene.0.git()))
    }
}

fn open(dir: &Path) -> Box<dyn GitCtx> {
    Box::new(GitCli::in_dir(dir))
}

/// The backport of 42 to `release/1` on `branch`.
async fn make(
    (clone, found, picks): &(Clone, Found, Vec<String>),
    branch: &str,
    keep: bool,
    fake: &Arc<FakeTransport>,
) -> Result<Option<PullRequest>> {
    let (git, api) = (clone.git(), testing::api(Arc::clone(fake)));
    let to = Opening { git: &git, api: &api, found, pushing: &origin(), milestone: None };
    let host = "forge.test".into();
    let (named_milestone, remote) = (None, "origin");
    let cx = Backport { open: &open, picks, keep, named_milestone, host, remote, to };
    let target = cx.target("release/1", Some(&branch.parse().unwrap()))?;
    cx.make(&target).await
}

/// Bug this prevents: the worktree of an unfinished backport removed, with the resolution in it, by
/// one whose branch has a name that gave the same directory.
#[tokio::test]
async fn backports_do_not_share_a_worktree() {
    let first = Stopped::on("fix/five").await;
    first.resolve();
    std::fs::write(first.dir.join("notes"), "mine\n").unwrap();
    for name in ["fix-five", "fix%2Ffive"] {
        make(&first.scene, name, false, &accepting()).await.unwrap_err();
        let kept = make(&first.scene, name, true, &accepting()).await.unwrap_err();
        assert!(!matches!(kept.kind(), ErrorKind::Usage(_)), "{kept:?}");
    }
    assert_eq!(std::fs::read_to_string(first.dir.join("notes")).unwrap(), "mine\n");

    // Renamed, the first one is still where it was.
    first.scene.0.sh(&["branch", "-m", "fix/five", "fix/six"]);
    let e = make(&first.scene, "fix/five", false, &accepting()).await.unwrap_err();
    assert_eq!(e.exit_code(), 2);
    let said = e.to_string();
    assert!(said.contains("where fix/six is, an unfinished backport of o/r#42"), "{said}");
    assert!(said.contains("fjo pr backport --continue --branch fix/six"), "{said}");
    assert_eq!(first.there(&["show", ":b"]), "both");
    assert!(first.dir.join("notes").exists());
    let branches = first.scene.0.sh(&["branch", "--format=%(refname:short)"]);
    assert!(!branches.lines().any(|b| b == "fix/five"), "nothing was made: {branches}");

    // Nor is one that no backport is recorded for anybody else's to remove.
    first.scene.0.sh(&["config", "--remove-section", "branch.fix/six"]);
    let e = make(&first.scene, "fix/five", false, &accepting()).await.unwrap_err();
    assert!(e.to_string().contains("is there already"), "{e}");
    assert!(first.dir.join("notes").exists());
}

/// Bug this prevents: half a backport published, and the commits made in its worktree dropped with
/// it, when something else than its branch is checked out there.
#[tokio::test]
async fn going_on_needs_the_branch_of_the_backport_checked_out() {
    for (how, why) in [
        (&["checkout", "-q", "--detach"][..], "no branch is checked out"),
        (&["checkout", "-q", "-b", "mine"], "mine is checked out"),
    ] {
        let stopped = Stopped::on("back").await;
        stopped.resolve();
        // As its user may finish it, in one's own way.
        stopped.there(&["commit", "-q", "-m", "add b"]);
        stopped.there(how);
        stopped.there(&["commit", "-q", "--allow-empty", "-m", "more"]);
        let e = stopped.go_on().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains(why), "{e}");
        // Nor does it go once something was pushed.
        let (gone, said) = stopped.remove(&stopped.there(&["rev-parse", "HEAD"]));
        assert!(!gone && stopped.dir.exists() && said.contains(why), "{said}");
        assert!(said.contains(stopped.dir.to_str().unwrap()), "{said}");
    }

    // In the middle of a rebase of its own.
    let stopped = Stopped::on("back").await;
    stopped.resolve();
    stopped.there(&["commit", "-q", "-m", "add b"]);
    let rebase = GitCli::in_dir(&stopped.dir)
        .try_run(&["rebase", "-q", "--onto", "HEAD~1", "HEAD~1", "--exec", "false"])
        .unwrap();
    assert!(!rebase.ok, "stopped");
    let e = stopped.go_on().unwrap_err();
    assert!(e.to_string().contains("a rebase is in progress"), "{e}");
    let (gone, said) = stopped.remove(&stopped.there(&["rev-parse", "HEAD"]));
    assert!(!gone && stopped.dir.exists() && said.contains("a rebase"), "{said}");
}

/// Bug this prevents: a file that was never committed deleted with the worktree, because its user
/// has git not show such files, or not look at it. The same for a commit that was made after the
/// push.
#[tokio::test]
async fn a_worktree_goes_with_nothing_in_it_that_is_not_pushed() {
    let stopped = Stopped::on("back").await;
    stopped.resolve();
    for (key, value) in fjo_testenv::HOSTILE {
        stopped.scene.0.sh(&["config", key, value]);
    }
    let pushed = stopped.go_on().unwrap();
    let stays = |because: &str| {
        let (gone, said) = stopped.remove(&pushed);
        assert!(!gone && stopped.dir.exists() && said.contains(because), "{said}");
        assert!(said.contains("git worktree remove --force"), "{said}");
    };
    let notes = stopped.dir.join("notes");
    std::fs::write(&notes, "mine\n").unwrap();
    stays("not committed: notes");
    std::fs::write(stopped.scene.0.here().join(".git/info/exclude"), "notes\n").unwrap();
    stays("not committed: notes");
    std::fs::remove_file(&notes).unwrap();

    for flag in ["assume-unchanged", "skip-worktree"] {
        stopped.there(&["update-index", &format!("--{flag}"), "f"]);
        std::fs::write(stopped.dir.join("f"), "mine\n").unwrap();
        stays("not committed: f");
        stopped.there(&["update-index", &format!("--no-{flag}"), "f"]);
        stays("not committed: f");
        stopped.there(&["checkout", "-q", "f"]);
    }

    // Names that git writes in quotes, or that begin with what separates them.
    #[cfg(unix)]
    for name in ["q\"t", " x", "a\nb"] {
        std::fs::write(stopped.dir.join(name), "x\n").unwrap();
        stopped.there(&["add", "--", name]);
        stopped.there(&["commit", "-q", "-m", "odd"]);
        let pushed = stopped.there(&["rev-parse", "HEAD"]);
        stopped.there(&["update-index", "--skip-worktree", "--", name]);
        std::fs::write(stopped.dir.join(name), "mine\n").unwrap();
        let (gone, said) = stopped.remove(&pushed);
        assert!(!gone && stopped.dir.exists() && said.contains("not committed: "), "{said}");
        stopped.there(&["update-index", "--no-skip-worktree", "--", name]);
        stopped.there(&["checkout", "-q", "--", name]);
    }
    let pushed = stopped.there(&["rev-parse", "HEAD"]);
    let stays = |because: &str| {
        let (gone, said) = stopped.remove(&pushed);
        assert!(!gone && stopped.dir.exists() && said.contains(because), "{said}");
    };

    stopped.there(&["commit", "-q", "--allow-empty", "-m", "later"]);
    stays("commits that were not pushed");
    let (gone, said) = stopped.remove(&stopped.there(&["rev-parse", "HEAD"]));
    assert!(gone && said.is_empty() && !stopped.dir.exists(), "{said}");
}

/// Bug this prevents: undoing a backport taken as leave to delete what this command did not make. A
/// hook's files, there before anything was picked, are no reason to keep it.
#[cfg(unix)]
#[tokio::test]
async fn an_undone_backport_takes_only_what_the_run_made() {
    let hook = |clone: &Clone, name: &str, does: &str| {
        let path = clone.here().join(".git/hooks").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    };
    let scene = merged();
    conflicting(&scene.0, "release/1");
    hook(&scene.0, "post-checkout", "echo x >installed");
    make(&scene, "back", false, &accepting()).await.unwrap_err();
    scene.0.assert_nothing_left();

    // Whatever writes a file while it is picked may be somebody.
    hook(&scene.0, "post-commit", "echo x >meanwhile");
    let git = scene.0.git();
    let e = make(&scene, "back", false, &accepting()).await.unwrap_err();
    assert!(!format!("{e:?}").contains("was undone"), "{e:?}");
    let record = Record::unfinished(&git, None).unwrap();
    let dir = record.worktree.expect("still being picked");
    assert!(dir.join("meanwhile").exists());
}

/// Bug this prevents: the lines of a message that begin with `#` dropped, as if somebody had been
/// asked for it in an editor.
#[tokio::test]
async fn the_message_and_the_author_stay_as_they_were() {
    const MESSAGE: &str = "add b\n\n# Why\n#12 needs it.";
    let mut scene = merged();
    let clone = &scene.0;
    // Of the two picked, each has such a line; the second is picked by going on.
    clone.sh(&["checkout", "-q", "--detach", "origin/release/2"]);
    let mut picks = Vec::new();
    for file in ["b", "c"] {
        std::fs::write(clone.here().join(file), "x\n").unwrap();
        clone.sh(&["add", file]);
        let author = "--author=Ada <ada@example.org>";
        clone.sh(&["commit", "-q", "--cleanup=verbatim", author, "-m", MESSAGE]);
        picks.push(clone.sh(&["rev-parse", "HEAD"]));
    }
    clone.sh(&["checkout", "-q", "main"]);
    conflicting(clone, "release/1");
    clone.sh(&["config", "commit.cleanup", "strip"]);
    scene.2 = picks;
    make(&scene, "back", true, &accepting()).await.unwrap_err();
    let record = Record::unfinished(&scene.0.git(), None).unwrap();
    let dir = record.worktree.clone().unwrap();
    let stopped = Stopped { scene, record, dir };
    stopped.resolve();
    stopped.go_on().unwrap();
    for (rev, of) in [("HEAD~1", 0), ("HEAD", 1)] {
        let made = stopped.there(&["log", "-1", "--format=%an%n%B", rev]);
        let picked = &stopped.scene.2[of];
        assert_eq!(made, format!("Ada\n{MESSAGE}\n\n(cherry picked from commit {picked})"));
    }
}

/// Bug this prevents: half a backport published, once the pick it stopped at was given up, or its
/// changes thrown away, in the worktree.
#[tokio::test]
async fn a_backport_that_lacks_a_commit_is_not_pushed_without_asking() {
    const YES: YesArg = YesArg { yes: true };
    for given_up in [
        &[&["reset", "-q", "--hard"][..]][..],
        &[&["cherry-pick", "--quit"], &["checkout", "-q", "-f", "HEAD", "--", "."]],
        &[&["cherry-pick", "--skip"]],
    ] {
        let stopped = Stopped::on("back").await;
        for how in given_up {
            stopped.there(how);
        }
        let e = stopped.go_on().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let pick = &stopped.scene.2[1];
        let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
        assert!(
            said.contains(&format!("it lacks {}", &pick[..7])) && said.contains("(add b)"),
            "{said}"
        );
        assert!(!said.contains("(add a)") && said.contains("--yes"), "{said}");
        assert!(said.contains(&format!("git cherry-pick -x {pick}` in ")), "{said}");

        let git = stopped.scene.0.git();
        let (went, said) = said_by(|| finish_picking(&git, &stopped.record, open, YES));
        went.unwrap();
        assert!(said.contains("(add b)"), "{said}");

        // As it says.
        let argv = ["cherry-pick", "-x", pick];
        assert!(!GitCli::in_dir(&stopped.dir).try_run(&argv).unwrap().ok, "a conflict");
        stopped.resolve();
        stopped.go_on().unwrap();
    }

    // Where a message was changed, it goes by the changes.
    let stopped = Stopped::on("back").await;
    stopped.resolve();
    stopped.go_on().unwrap();
    let last = stopped.there(&["log", "-1", "--format=%B"]);
    stopped.there(&["reset", "-q", "--soft", "HEAD~1"]);
    stopped.there(&["commit", "-q", "--amend", "-m", "both", "-m", &last]);
    stopped.go_on().unwrap();
    stopped.there(&["commit", "-q", "--amend", "-m", "both"]);
    let said = stopped.go_on().unwrap_err().to_string();
    assert!(said.contains("(add b)") && !said.contains("(add a)"), "{said}");
}
