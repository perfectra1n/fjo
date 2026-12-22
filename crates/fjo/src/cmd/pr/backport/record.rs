//! An unfinished backport, as it is recorded on its branch.

use std::path::{Path, PathBuf};

use forgejo_core::Result;
use forgejo_core::context::git::{BranchName, GitCtx};
use forgejo_core::types::RepoSlug;

use super::worktree::check_branch;
use crate::args::{RefName, YesArg};
use crate::cmd::support::interact::{Action, confirm};
use crate::cmd::support::{self, steps, usage};

/// `branch.NAME.fjo-backport`: `HOST OWNER/NAME#N COMMIT TARGET`.
const KEY: &str = "fjo-backport";
/// The worktree, until the pick in it is known to be done.
const KEY_WORKTREE: &str = "fjo-backport-worktree";
const KEY_MILESTONE: &str = "fjo-backport-milestone";
const KEY_PICKS: &str = "fjo-backport-picks";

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
    /// The commits it is made of, oldest first, but for those that turned out to change nothing.
    pub picks: Vec<String>,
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
        match &self.picks[..] {
            [] => git.config_unset_local(&key(KEY_PICKS))?,
            picks => git.config_set_local(&key(KEY_PICKS), &picks.join(" "))?,
        }
        let Self { host, slug, number, onto, to, .. } = self;
        git.config_set_local(&key(KEY), &format!("{host} {slug}#{number} {onto} {to}"))
    }

    /// What finishes it did, or its branch could not be deleted. What stays is harmless.
    pub fn forget(&self, git: &dyn GitCtx) {
        for key in [KEY, KEY_WORKTREE, KEY_MILESTONE, KEY_PICKS] {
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
            picks: get(KEY_PICKS)?
                .map(|picks| picks.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
        }))
    }

    /// Every branch of this clone with a backport recorded on it.
    fn branches(git: &dyn GitCtx) -> Result<Vec<String>> {
        let end = format!(".{KEY}");
        let recorded = git.config_get_regexp(&format!(r"^branch\..*\.{KEY}$"))?;
        let branch = |key: &str| Some(key.strip_prefix("branch.")?.strip_suffix(&end)?.to_owned());
        Ok(recorded.iter().filter_map(|(key, _)| branch(key)).collect())
    }

    /// The backport that is being made in `dir`, whatever its branch is called by now.
    pub fn made_in(git: &dyn GitCtx, dir: &Path) -> Result<Option<Self>> {
        let real = |dir: &Path| std::fs::canonicalize(dir).ok();
        for branch in Self::branches(git)? {
            let Some(record) = Self::of(git, &branch)? else { continue };
            let its = record.worktree.as_deref();
            if its == Some(dir)
                || its.is_some_and(|its| real(its).is_some_and(|r| real(dir) == Some(r)))
            {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// This one keeps another from being made: `what` it is already, its branch or its worktree.
    pub fn in_the_way(&self, what: &str) -> forgejo_core::Error {
        let Self { branch, slug, number, .. } = self;
        let of =
            if what == branch.as_str() { String::new() } else { format!("where {branch} is, ") };
        usage(format!(
            "{what} is {of}an unfinished backport of {slug}#{number}; `{}` finishes it, and `{}` \
             drops it",
            super::finish_command(branch.as_str()),
            self.drop_command()
        ))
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
        let branches = Self::branches(git)?;
        match &branches[..] {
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

    /// The worktree it is being picked in, when there is more to pick. Refuses while anything there
    /// is neither resolved nor committed on the branch: nothing of a half-made one is pushed.
    pub fn to_go_on_in(
        &self,
        open: impl Fn(&Path) -> Box<dyn GitCtx>,
    ) -> Result<Option<Box<dyn GitCtx>>> {
        let Some(dir) = &self.worktree else { return Ok(None) };
        let shown = dir.display();
        if !dir.is_dir() {
            return Err(usage(format!(
                "{shown}, where {} was being picked, is gone; `{}` drops what is left of it, and \
                 then the backport can be made again",
                self.branch,
                self.drop_command()
            )));
        }
        let tree = open(dir);
        check_branch(tree.as_ref(), dir, &self.branch, false)?;
        let conflicts = tree.stdout_of(&["diff", "--name-only", "--diff-filter=U"])?;
        if !conflicts.is_empty() {
            let files = conflicts.lines().collect::<Vec<_>>().join(", ");
            return Err(usage(format!(
                "there are conflicts in {shown} still, in {files}; resolve them, `git add` the \
                 files, and run this again"
            )));
        }
        let picking = tree.cherry_pick_in_progress()?;
        let clean = if picking {
            tree.succeeds(&["diff", "--no-ext-diff", "--quiet"])?
        } else {
            tree.tracked_clean()?
        };
        if clean {
            return Ok(picking.then_some(tree));
        }
        let what_to_do = if picking { "`git add`" } else { "commit" };
        Err(usage(format!(
            "{shown} has changes that would not be in the backport; {what_to_do} those that belong \
             to it there, and undo only the others"
        )))
    }

    /// `passed` turned out to change nothing, so the backport is complete without them.
    pub fn pass_over(&mut self, git: &dyn GitCtx, passed: &[String]) -> Result<()> {
        if passed.is_empty() {
            return Ok(());
        }
        self.picks.retain(|pick| !passed.contains(pick));
        self.write(git)
    }

    /// Refuse to push a branch with no backport on it, and ask about one with a part of it.
    pub fn check_picked(&self, git: &dyn GitCtx, yes: YesArg) -> Result<()> {
        if self.has_commits(git)? {
            return self.check_complete(git, yes);
        }
        Err(usage(format!(
            "{} has nothing that {} does not; `{}` drops it",
            self.branch,
            self.to,
            self.drop_command()
        )))
    }

    fn check_complete(&self, git: &dyn GitCtx, yes: YesArg) -> Result<()> {
        let missing = self.missing(git)?;
        if missing.is_empty() {
            return Ok(());
        }
        let name = |pick: &String| {
            git.stdout_of(&["log", "--max-count=1", "--format=%h (%s)", pick, "--"])
        };
        let named = missing.iter().map(name).collect::<Result<Vec<_>>>()?.join(", ");
        let branch = &self.branch;
        let lacks = format!("{branch} does not have all of the backport: it lacks {named}");
        if yes.given() {
            support::warn(&lacks);
        }
        let asked = confirm(yes, Action::Question(&format!("{lacks}. Push it all the same?")));
        asked.map_err(|e| {
            let picks: Vec<&str> = ["cherry-pick", "-x"]
                .into_iter()
                .chain(missing.iter().map(String::as_str))
                .collect();
            let place = match &self.worktree {
                Some(dir) => format!("in {}", dir.display()),
                None => format!("with {branch} checked out"),
            };
            e.with_hint(format!(
                "`{}` {place} picks what is missing; a commit whose message no longer says what it \
                 was picked from may have it already",
                steps::git(None, &picks)
            ))
        })
    }

    /// The commits of the backport that its branch has no sign of: neither a commit that says it was
    /// picked from it (`cherry-pick -x`), nor all that it changes.
    fn missing(&self, git: &dyn GitCtx) -> Result<Vec<String>> {
        let range = format!("{}..{}", self.onto, self.branch.full());
        let messages = git.stdout_of(&["log", "--format=%B", &range, "--"])?;
        let said = |pick: &str| {
            let line = format!("(cherry picked from commit {pick})");
            messages.lines().any(|l| l.trim() == line)
        };
        let mut missing = Vec::new();
        for pick in &self.picks {
            if !said(pick) && !self.changes_nothing(git, pick)? {
                missing.push(pick.clone());
            }
        }
        Ok(missing)
    }

    /// Whether picking `pick` onto the branch would leave it as it is. No where that cannot be told:
    /// at a conflict, or before git 2.40.
    fn changes_nothing(&self, git: &dyn GitCtx, pick: &str) -> Result<bool> {
        let (base, branch) = (format!("--merge-base={pick}^"), self.branch.full());
        let merged = git.try_run(&["merge-tree", "--write-tree", &base, &branch, pick])?;
        let tree = git.stdout_of(&["rev-parse", &format!("{branch}^{{tree}}")])?;
        Ok(merged.ok && merged.stdout.trim() == tree)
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
