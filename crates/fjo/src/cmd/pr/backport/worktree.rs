//! The worktree a backport is made in: where it is, what has to hold in it, and when it goes.
//!
//! Somebody may have worked in it for a day. It is removed in one place, [`Leaving::remove`], and
//! only when nothing can be lost with it; in doubt it stays, and that is said.

use std::path::{Path, PathBuf};

use forgejo_core::Result;
use forgejo_core::context::git::{BranchName, GitCtx, Operation};

use super::record::Record;
use crate::cmd::diff_view::quoted;
use crate::cmd::support::{self, steps, usage};

/// Where the backport on `branch` is made. No two branches share it: `/`, which no file name can
/// have, is encoded, and so is what encodes it.
pub fn place(git: &dyn GitCtx, branch: &BranchName) -> Result<PathBuf> {
    let name = branch.as_str().replace('%', "%25").replace('/', "%2F");
    Ok(common_dir(git)?.join("fjo").join("backport").join(name))
}

/// Refuse to make the backport on `branch` where there is something already.
pub fn check_free(git: &dyn GitCtx, branch: &BranchName) -> Result<()> {
    let dir = place(git, branch)?;
    if dir.symlink_metadata().is_err() {
        return Ok(());
    }
    // One whose branch was renamed since.
    Err(match Record::made_in(git, &dir)? {
        Some(unfinished) => unfinished.in_the_way(&dir.display().to_string()),
        None => usage(format!(
            "{} is there already, and no unfinished backport is; `{}` removes it, once nothing \
             in it is needed, or name another branch with --branch",
            dir.display(),
            steps::git(None, &["worktree", "remove", "--force", &dir.to_string_lossy()])
        )),
    })
}

/// The git directory that the worktrees of this clone share.
fn common_dir(git: &dyn GitCtx) -> Result<PathBuf> {
    // The answer is relative to where git runs, so it runs at the top.
    let top = git.stdout_of(&["rev-parse", "--show-toplevel"])?;
    let common = git.stdout_of(&["-C", &top, "rev-parse", "--git-common-dir"])?;
    Ok(Path::new(&top).join(common))
}

/// Refuse to take what is in `tree` for the backport on `branch` when git has something else
/// checked out there, or is in the middle of something: the branch then lacks what was done there.
/// A cherry-pick is what is expected before it is `picked`.
pub fn check_branch(
    tree: &dyn GitCtx,
    dir: &Path,
    branch: &BranchName,
    picked: bool,
) -> Result<()> {
    let Some(why) = not_the_backport(tree, branch, picked)? else { return Ok(()) };
    Err(usage(format!(
        "in {} {why}, so {branch} may not have all of the backport; finish that, get its commits \
         onto {branch} and check that out there, then run this again",
        dir.display()
    )))
}

fn not_the_backport(
    tree: &dyn GitCtx,
    branch: &BranchName,
    picked: bool,
) -> Result<Option<String>> {
    match tree.operation()? {
        None => {}
        Some(Operation::CherryPick) if !picked => {}
        Some(other) => return Ok(Some(format!("a {} is in progress", other.command()))),
    }
    Ok(match tree.current_branch()? {
        Some(on) if on == branch.as_str() => None,
        Some(on) => Some(format!("{on} is checked out")),
        None => Some("no branch is checked out".to_owned()),
    })
}

/// A worktree that this very run has made.
pub struct Made {
    pub dir: PathBuf,
    /// Git in it.
    pub tree: Box<dyn GitCtx>,
    /// What a hook left in it when it was made.
    beside: Vec<String>,
}

impl Made {
    pub fn new(dir: PathBuf, tree: Box<dyn GitCtx>) -> Self {
        // Without the list, whatever is there keeps the worktree.
        let beside = uncommitted(tree.as_ref()).unwrap_or_default();
        Self { dir, tree, beside }
    }

    /// The worktree, to remove once it is done with. The commits in it are part of `kept`, or go
    /// with the branch, when it is undone.
    pub fn leaving<'a>(&'a self, branch: &'a BranchName, kept: Option<&'a str>) -> Leaving<'a> {
        let Self { dir, tree, beside } = self;
        Leaving { dir, tree: tree.as_ref(), branch, kept, ours: Some(beside) }
    }
}

/// A worktree that is no longer needed.
pub struct Leaving<'a> {
    pub dir: &'a Path,
    /// Git in it.
    pub tree: &'a dyn GitCtx,
    /// The backport's, which its record names, or this run made.
    pub branch: &'a BranchName,
    /// The commit that has everything which was committed there. `None` for a backport that is
    /// undone: what was picked goes, finished or not.
    pub kept: Option<&'a str>,
    /// What was in it from the start, when it was made by this very run. Nobody but this command
    /// has been at work in it then.
    pub ours: Option<&'a [String]>,
}

impl Leaving<'_> {
    /// Remove it, unless something would be lost: then it stays, which is said. Whether it is gone.
    pub fn remove(&self, git: &dyn GitCtx) -> bool {
        let there = self.dir.exists();
        let stays = match self.what_would_be_lost() {
            _ if !there => None,
            Ok(why) => why,
            Err(e) => Some(format!("whether anything in it would be lost is not known ({e})")),
        };
        let dir = self.dir.to_string_lossy();
        let mut argv = vec!["worktree", "remove"];
        // git's own refusal of files that are not committed, except for a hook's.
        argv.extend(self.ours.is_some().then_some("--force"));
        argv.push(&dir);
        let stays = stays.or_else(|| match git.try_run(&argv) {
            Ok(out) if out.ok => None,
            // It was gone before.
            _ if !self.dir.exists() => None,
            Ok(out) => Some(out.stderr.trim().to_owned()),
            Err(e) => Some(e.to_string()),
        });
        let Some(why) = stays else {
            // `fjo/backport`, once the last is gone.
            let _ = self.dir.ancestors().skip(1).take(2).all(|d| std::fs::remove_dir(d).is_ok());
            return true;
        };
        support::warn(&format!(
            "the backport's worktree {dir} was kept: {why}; once nothing in it is needed, `{}` \
             removes it",
            steps::git(None, &["worktree", "remove", "--force", &dir])
        ));
        false
    }

    /// Why it has to stay.
    fn what_would_be_lost(&self) -> Result<Option<String>> {
        const SHOWN: usize = 5;
        let undone = self.kept.is_none();
        if let Some(why) = not_the_backport(self.tree, self.branch, !undone)? {
            return Ok(Some(why));
        }
        let from_the_start = self.ours.unwrap_or_default();
        let files: Vec<String> = uncommitted(self.tree)?
            .into_iter()
            .filter(|line| !from_the_start.contains(line))
            // A pick that is undone may have stopped half-way through its files.
            .filter(|line| !undone || line.starts_with("??") || line.starts_with("!!"))
            .chain(hidden(self.tree, self.dir)?)
            .collect();
        if !files.is_empty() {
            let mut shown: Vec<String> =
                files.iter().take(SHOWN).map(|line| line[2..].trim().to_owned()).collect();
            if files.len() > SHOWN {
                shown.push(format!("and {} more", files.len() - SHOWN));
            }
            return Ok(Some(format!("it has what is not committed: {}", shown.join(", "))));
        }
        let Some(kept) = self.kept else { return Ok(None) };
        let all = self.tree.is_ancestor("HEAD", kept)?;
        Ok((!all).then(|| format!("it has commits that were not pushed with {}", self.branch)))
    }
}

/// A line of `git status` for each file in `tree` that is not as it was committed, or not
/// committed at all, ignored ones among them: git deletes those with a worktree without a word.
fn uncommitted(tree: &dyn GitCtx) -> Result<Vec<String>> {
    let files = tree.stdout_of(&[
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--ignored",
        "--ignore-submodules=none",
    ])?;
    Ok(files.lines().map(str::to_owned).collect())
}

/// The files that git was told to look away from (`update-index --assume-unchanged` and
/// `--skip-worktree`): nothing it says about the worktree covers them.
fn hidden(tree: &dyn GitCtx, dir: &Path) -> Result<Vec<String>> {
    // Without -z git puts a name like `q"t` in quotes.
    let files = tree.stdout_of(&["ls-files", "-v", "-z"])?;
    let there = |name: &str| {
        // One that is not UTF-8 was not read as it is, so whether it is there is not known.
        name.contains(char::REPLACEMENT_CHARACTER) || dir.join(name).symlink_metadata().is_ok()
    };
    let hidden =
        files.split('\0').filter_map(|entry| entry.split_once(' ')).filter(|(tag, name)| {
            // What a sparse checkout leaves out is marked too, and is not there.
            tag.chars().all(|c| c.is_ascii_lowercase()) || (*tag == "S" && there(name))
        });
    Ok(hidden.map(|(_, name)| format!("   {}", quoted(name))).collect())
}

#[cfg(test)]
mod tests;
