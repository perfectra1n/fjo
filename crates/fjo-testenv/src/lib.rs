//! How the tests start `git` and `fjo`: through [`command`] or [`git`], always.
//!
//! Whoever runs the tests may have git's repository variables set: a git hook does, and so does
//! `git rebase --exec`. They outrank the directory a command runs in, so a test's `git init` in a
//! temporary directory would act on the repository being rebased instead. `fjo` itself goes by
//! them, as git does, and the tests must not.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variables that belong to one repository, as `git rev-parse --local-env-vars` lists them:
/// those that point git at it, and those that hand it that repository's settings.
pub const REPOSITORY_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Settings of a user, each legitimate, that change what git prints where fjo reads it. A test sets
/// them in its repository and expects the same answers.
pub const HOSTILE: [(&str, &str); 21] = [
    ("color.ui", "always"),
    ("color.branch", "always"),
    ("color.diff", "always"),
    ("color.status", "always"),
    ("color.advice", "always"),
    ("color.push", "always"),
    ("column.ui", "always"),
    ("core.quotePath", "true"),
    ("diff.ignoreSubmodules", "all"),
    ("diff.mnemonicPrefix", "true"),
    ("diff.noprefix", "true"),
    ("diff.relative", "true"),
    // Whatever git is told to check signatures with prints something: here, how to use git.
    ("gpg.program", "git"),
    ("i18n.logOutputEncoding", "ISO-8859-1"),
    ("log.decorate", "full"),
    ("log.diffMerges", "first-parent"),
    ("log.showSignature", "true"),
    ("status.branch", "true"),
    ("status.relativePaths", "false"),
    ("status.short", "true"),
    ("status.showUntrackedFiles", "no"),
];

/// `program`, without the variables that would point it at the repository of whoever runs the
/// tests.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for var in REPOSITORY_VARS {
        command.env_remove(var);
    }
    command
}

/// `git`, as [`command`] starts it.
pub fn git() -> Command {
    command("git")
}

/// Run the calling test binary's tests whose names contain one of `filters` again, with the
/// [`REPOSITORY_VARS`] pointing at a throwaway repository, and check that they pass and leave that
/// repository as it was. The settings among them are ones git stops at.
///
/// # Panics
///
/// When they fail, when there are none, or when anything in the repository changed.
pub fn assert_tests_leave_the_callers_repository_alone(filters: &[&str]) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let theirs = dir.path();
    let made = git().current_dir(theirs).args(["init", "-q", "."]).status().expect("git runs");
    assert!(made.success(), "could not make the throwaway repository");
    std::fs::write(theirs.join("kept"), "as it was").expect("write a file");
    let staged = git().current_dir(theirs).args(["add", "kept"]).status().expect("git runs");
    assert!(staged.success(), "could not fill the throwaway repository");
    let before = contents(theirs);

    let dot_git = theirs.join(".git");
    let out = Command::new(std::env::current_exe().expect("this test binary"))
        .args(filters)
        .env("GIT_DIR", &dot_git)
        .env("GIT_COMMON_DIR", &dot_git)
        .env("GIT_WORK_TREE", theirs)
        .env("GIT_INDEX_FILE", dot_git.join("index"))
        .env("GIT_OBJECT_DIRECTORY", dot_git.join("objects"))
        .env("GIT_PREFIX", "sub/")
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", dot_git.join("objects"))
        .env("GIT_SHALLOW_FILE", dot_git.join("shallow"))
        .env("GIT_CONFIG_PARAMETERS", "not quoted")
        .env("GIT_CONFIG_COUNT", "not a number")
        .output()
        .expect("this test binary runs again");
    let said = String::from_utf8_lossy(&out.stdout);

    let after = contents(theirs);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the tests changed the caller's repository: {changed:?}\n{said}");
    assert!(out.status.success(), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(!said.contains("running 0 tests"), "no test is called like {filters:?}");
}

/// Every file and directory under `dir`, with what the files hold.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_owned()];
    while let Some(dir) = left.pop() {
        for entry in std::fs::read_dir(&dir).expect("a readable directory") {
            let path = entry.expect("a readable entry").path();
            if path.is_dir() {
                left.push(path.clone());
                found.insert(path, None);
            } else {
                let held = std::fs::read(&path).expect("a readable file");
                found.insert(path, Some(held));
            }
        }
    }
    found
}
