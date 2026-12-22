//! An unfinished backport, as it is recorded on its branch.

use std::path::{Path, PathBuf};

use forgejo_core::Result;
use forgejo_core::context::git::{BranchName, GitCtx};
use forgejo_core::types::RepoSlug;

use crate::args::RefName;
use crate::cmd::support::steps;
use crate::cmd::support::usage;

/// `branch.NAME.fjo-backport`: `HOST OWNER/NAME#N COMMIT TARGET`.
const KEY: &str = "fjo-backport";
/// The worktree, until the pick in it is known to be done.
const KEY_WORKTREE: &str = "fjo-backport-worktree";
const KEY_MILESTONE: &str = "fjo-backport-milestone";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub branch: BranchName,
    /// The pull request that is backported.
    pub host: String,
    pub slug: RepoSlug,
    pub number: i64,
    /// The commit the branch was started from.
    pub onto: String,
    /// The branch it goes into.
    pub to: String,
    /// Where it is being picked. `None` once it is, and the branch can be pushed.
    pub worktree: Option<PathBuf>,
    /// The milestone that was asked for.
    pub milestone: Option<String>,
}

impl Record {
    pub fn write(&self, git: &dyn GitCtx) -> Result<()> {
        let key = |key: &str| format!("branch.{}.{key}", self.branch);
        match &self.worktree {
            Some(dir) => git.config_set_local(&key(KEY_WORKTREE), &dir.to_string_lossy())?,
            None => git.config_unset_local(&key(KEY_WORKTREE))?,
        }
        if let Some(title) = &self.milestone {
            git.config_set_local(&key(KEY_MILESTONE), title)?;
        }
        let Self { host, slug, number, onto, to, .. } = self;
        git.config_set_local(&key(KEY), &format!("{host} {slug}#{number} {onto} {to}"))
    }

    /// What finishes it did, or its branch could not be deleted. What stays is harmless.
    pub fn forget(&self, git: &dyn GitCtx) {
        for key in [KEY, KEY_WORKTREE, KEY_MILESTONE] {
            let _ = git.config_unset_local(&format!("branch.{}.{key}", self.branch));
        }
    }

    /// The backport recorded on `branch`, if one is.
    pub fn of(git: &dyn GitCtx, branch: &str) -> Result<Option<Self>> {
        let get = |key: &str| git.config_get(&format!("branch.{branch}.{key}"));
        let Some(value) = get(KEY)? else { return Ok(None) };
        let words: Vec<&str> = value.split(' ').collect();
        let [host, pull, onto, to] = words[..] else { return Ok(None) };
        let parsed =
            pull.rsplit_once('#').and_then(|(s, n)| Some((s.parse().ok()?, n.parse().ok()?)));
        let Some((slug, number)) = parsed else { return Ok(None) };
        Ok(Some(Self {
            branch: BranchName::new(branch)?,
            host: host.to_owned(),
            slug,
            number,
            onto: onto.to_owned(),
            to: to.to_owned(),
            worktree: get(KEY_WORKTREE)?.map(PathBuf::from),
            milestone: get(KEY_MILESTONE)?,
        }))
    }

    /// The backport to finish: the one on the branch `named`, on the one checked out here, or the
    /// only one of this clone.
    pub fn unfinished(git: &dyn GitCtx, named: Option<&RefName>) -> Result<Self> {
        if let Some(branch) = named {
            return Self::of(git, branch.as_str())?
                .ok_or_else(|| usage(format!("{branch} is not an unfinished backport")));
        }
        if let Some(branch) = git.current_branch()?
            && let Some(here) = Self::of(git, &branch)?
        {
            return Ok(here);
        }
        let end = format!(".{KEY}");
        let recorded = git.config_get_regexp(&format!(r"^branch\..*\.{KEY}$"))?;
        let branches: Vec<&str> = recorded
            .iter()
            .filter_map(|(key, _)| key.strip_prefix("branch.")?.strip_suffix(&end))
            .collect();
        match branches[..] {
            [] => Err(usage("there is no unfinished backport in this clone")),
            [branch] => Self::of(git, branch)?
                .ok_or_else(|| usage(format!("what is recorded on {branch} is no backport"))),
            _ => Err(usage(format!(
                "there are {} unfinished backports ({}); name the one to finish with --branch",
                branches.len(),
                branches.join(", ")
            ))),
        }
    }

    /// Refuse to finish it before its commits are all there: nothing of a half-made one is pushed,
    /// and nothing that was not committed is lost with the worktree.
    pub fn check_picked(
        &self,
        git: &dyn GitCtx,
        open: impl Fn(&Path) -> Box<dyn GitCtx>,
    ) -> Result<()> {
        let branch = &self.branch;
        if let Some(dir) = &self.worktree {
            let shown = dir.display();
            if !dir.is_dir() {
                return Err(usage(format!(
                    "{shown}, where {branch} was being picked, is gone; `{}` drops what is left \
                     of it, and then the backport can be made again",
                    self.drop_command()
                )));
            }
            let tree = open(dir);
            if tree.cherry_pick_in_progress()? {
                return Err(usage(format!(
                    "the cherry-pick in {shown} is not finished; resolve the conflicts there and \
                     `git add` them, and then run `{}`",
                    steps::git(Some(dir), &["cherry-pick", "--continue"])
                )));
            }
            if !tree.tracked_clean()? {
                return Err(usage(format!(
                    "{shown} has changes that are not committed, so they would not be in the \
                     backport; commit or discard them there first"
                )));
            }
        }
        if self.has_commits(git)? {
            return Ok(());
        }
        Err(usage(format!(
            "{branch} has nothing that {} does not; `{}` drops it",
            self.to,
            self.drop_command()
        )))
    }

    pub fn has_commits(&self, git: &dyn GitCtx) -> Result<bool> {
        let range = format!("{}..{}", self.onto, self.branch.full());
        Ok(!git.stdout_of(&["rev-list", "--max-count=1", &range, "--"])?.is_empty())
    }

    /// What drops it by hand.
    pub fn drop_command(&self) -> String {
        let branch = steps::git(None, &["branch", "-D", self.branch.as_str()]);
        match &self.worktree {
            Some(dir) => {
                let dir = dir.to_string_lossy();
                format!(
                    "{} && {branch}",
                    steps::git(None, &["worktree", "remove", "--force", &dir])
                )
            }
            None => branch.to_string(),
        }
    }
}
