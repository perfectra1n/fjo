//! git refusing to move the work tree over files it would lose: one error for every command
//! that checks out or fast-forwards (`pr checkout`, `pr clean`, `pr backport`, `repo sync`).

use forgejo_core::Result;
use forgejo_core::context::git::{BranchName, Checkout, FetchSpec, GitCtx, Refspec, Rev};

/// How many times [`fetch_ref_commit`] asks for a ref and fetches it before giving up on one
/// that keeps moving.
pub const FETCH_ATTEMPTS: usize = 3;

/// What [`fetch_ref_commit`] found on the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCommit {
    /// The ref's commit, fetched and here.
    At(String),
    /// The remote has no such ref.
    NoRef,
    /// The ref moved between each `ls-remote` and its fetch, [`FETCH_ATTEMPTS`] times: it is
    /// being force-pushed.
    Moving,
}

impl RemoteCommit {
    /// The commit, `None` for no such ref, and a ref that kept moving as the usage error that
    /// says so.
    pub fn found(self, remote: &str, refname: &str) -> Result<Option<String>> {
        match self {
            Self::At(id) => Ok(Some(id)),
            Self::NoRef => Ok(None),
            Self::Moving => Err(forgejo_core::error::usage(format!(
                "{refname} on {remote} moved while it was being fetched ({FETCH_ATTEMPTS} times); \
                 it may be being force-pushed, so run this again in a moment"
            ))),
        }
    }
}

/// The commit `remote` has for `refname`, as `ls-remote` names it, fetched into this clone and
/// checked to be here (`<id>^{commit}`), so a merge, reset or cherry-pick can use it by id. Not
/// `<remote>/<branch>`, which a single-branch clone or a narrowed fetch refspec never updates,
/// nor `FETCH_HEAD`, which a dry run's fetch does not write; and not a fetch by id, which Forgejo's
/// `uploadpack.allowReachableSHA1InWant` (often off) would refuse.
///
/// A ref force-pushed between the `ls-remote` and the fetch leaves the advertised commit missing:
/// it is asked for again and fetched again, up to [`FETCH_ATTEMPTS`] times, then answered as
/// [`RemoteCommit::Moving`]. Every error (a refused login, the network, no such remote) is git's
/// own, returned as it is. The one way pr checkout, pr clean, pr backport and repo sync bring a
/// remote commit here.
pub fn fetch_ref_commit(
    git: &dyn GitCtx,
    remote: &str,
    refname: &str,
    quiet: bool,
) -> Result<RemoteCommit> {
    for _ in 0..FETCH_ATTEMPTS {
        let Some(tip) = git.ls_remote_ref(remote, refname)? else { return Ok(RemoteCommit::NoRef) };
        let spec = FetchSpec::new(remote).with_refspec(Refspec::new(refname)?);
        git.fetch(&if quiet { spec.quiet() } else { spec })?;
        if git.rev_exists(&format!("{tip}^{{commit}}"))? {
            return Ok(RemoteCommit::At(tip));
        }
    }
    Ok(RemoteCommit::Moving)
}

/// [`fetch_ref_commit`] for the branch `branch`, a branch that kept moving refused. Shared by
/// `pr clean` (bringing the base up) and `repo sync`.
pub fn fetch_remote_tip(
    git: &dyn GitCtx,
    remote: &str,
    branch: &str,
    quiet: bool,
) -> Result<Option<String>> {
    let refname = format!("refs/heads/{branch}");
    fetch_ref_commit(git, remote, &refname, quiet)?.found(remote, &refname)
}

/// How [`fast_forward_to`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forwarded {
    /// The checked-out branch is at the target now (or was already).
    Done,
    /// git refused: the branch only lags, and uncommitted changes to tracked files are in the
    /// way.
    Uncommitted,
    /// git refused: the branch has commits the target does not.
    Diverged,
}

/// Fast-forward the checked-out `branch` to `target` (a commit id): `git merge --ff-only` first,
/// which carries edits to files the move does not touch, and only when git refuses, the reason
/// read from the history and the tree, so uncommitted changes are never called a divergence.
/// Untracked or ignored files in the way are [`in_the_way`]'s error. Shared by `pr checkout`
/// and `repo sync`.
///
/// A branch that only lags, with a clean tree, that git still would not move (an `index.lock`
/// left behind, a failing hook) is neither: git's own failure is returned as it came.
pub fn fast_forward_to(git: &dyn GitCtx, branch: &str, target: &str) -> Result<Forwarded> {
    let to = Rev::new(target)?;
    let argv = forgejo_core::context::git::fast_forward_to(&to);
    let out = git.try_run(&argv)?;
    if out.ok {
        return Ok(Forwarded::Done);
    }
    let failure = || {
        forgejo_core::Error::new(forgejo_core::error::ErrorKind::GitFailed {
            command: format!("git {}", argv.join(" ")),
            stderr: out.stderr.trim().to_owned(),
            status: out.code,
            redirects_off: git.redirects_off(),
        })
    };
    if forgejo_core::context::git::files_in_the_way(&out.stderr).is_some()
        || forgejo_core::context::git::files_git_would_remove(&out.stderr).is_some()
    {
        return in_the_way(Err(failure()), "fast-forward");
    }
    if !git.is_ancestor(&format!("refs/heads/{branch}"), target)? {
        return Ok(Forwarded::Diverged);
    }
    if !git.tracked_clean()? {
        return Ok(Forwarded::Uncommitted);
    }
    Err(failure())
}

/// Refuse to move this work tree while git is in the middle of something in it. `instead` is what
/// can be done meanwhile, if anything.
pub fn refuse_amid(git: &dyn GitCtx, instead: Option<&str>) -> Result<()> {
    let Some(operation) = git.operation()? else { return Ok(()) };
    let or = instead.map_or_else(String::new, |instead| format!(", or {instead}"));
    Err(super::usage(format!(
        "a {} is in progress here, and a checkout would disturb it; finish it first ({}){or}",
        operation.command(),
        operation.ways_out()
    )))
}

/// `git checkout` of `what`. The error is git's own: [`in_the_way`] says what to do about files.
///
/// A `post-checkout` hook that fails makes git fail as well, once it has switched. What follows a
/// checkout has to follow that one too, so it is a warning.
pub fn switch(git: &dyn GitCtx, what: &Checkout) -> Result<()> {
    let e = match git.checkout(what) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    if !matches!(e.kind(), forgejo_core::error::ErrorKind::GitFailed { .. }) || !is_on(git, what)? {
        return Err(e);
    }
    hook_failed("checkout", &e);
    Ok(())
}

/// Whether HEAD is where `what` leads.
fn is_on(git: &dyn GitCtx, what: &Checkout) -> Result<bool> {
    let commit = |rev: &str| -> Result<Option<String>> {
        let out = git.try_run(&["rev-parse", "--verify", "--quiet", rev])?;
        Ok(out.ok.then(|| out.stdout.trim().to_owned()))
    };
    let (branch, start) = match what {
        Checkout::Branch(branch) => (Some(branch), None),
        Checkout::Detach(rev) => (None, Some(rev)),
        Checkout::NewBranch { branch, start_point, .. } => (Some(branch), start_point.as_ref()),
    };
    if git.current_branch()?.as_deref() != branch.map(|b| b.as_str()) {
        return Ok(false);
    }
    let Some(start) = start else { return Ok(true) };
    let at = commit("HEAD")?;
    Ok(at.is_some() && at == commit(&format!("{}^{{commit}}", start.as_str()))?)
}

/// `made`, the answer of `git worktree add` at `path` for `what`, which a hook can fail as in
/// [`switch`]: the worktree is there all the same.
pub fn made_worktree(
    git: &dyn GitCtx,
    path: &std::path::Path,
    what: &Checkout,
    made: Result<()>,
) -> Result<()> {
    let Err(e) = made else { return Ok(()) };
    if !matches!(e.kind(), forgejo_core::error::ErrorKind::GitFailed { .. })
        || !has_worktree(git, path, what)?
    {
        return Err(e);
    }
    hook_failed("worktree", &e);
    Ok(())
}

/// Whether git has a worktree at `path` that is on what it was made for.
fn has_worktree(git: &dyn GitCtx, path: &std::path::Path, what: &Checkout) -> Result<bool> {
    let real = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    let Some(path) = real(path) else { return Ok(false) };
    let on = match what {
        Checkout::Branch(branch) | Checkout::NewBranch { branch, .. } => {
            format!("branch {}", branch.full())
        }
        Checkout::Detach(_) => "detached".to_owned(),
    };
    let list = git.stdout_of(&["worktree", "list", "--porcelain"])?;
    Ok(list.split("\n\n").any(|worktree| {
        let mut lines = worktree.lines();
        let at = lines.next().and_then(|line| line.strip_prefix("worktree "));
        at.and_then(|at| real(std::path::Path::new(at))).is_some_and(|at| at == path)
            && lines.any(|line| line == on)
    }))
}

/// Say that git made the `what` it reports `e` of.
fn hook_failed(what: &str, e: &forgejo_core::Error) {
    let said = match e.kind() {
        forgejo_core::error::ErrorKind::GitFailed { stderr, .. } => stderr.trim(),
        _ => "",
    };
    let said = if said.is_empty() { String::new() } else { format!(":\n{said}") };
    super::warn(&format!(
        "the {what} was made, but git reports a failure after it, as when a post-checkout hook \
         fails{said}"
    ));
}

/// The commits that only a detached HEAD holds, looked up before it is moved.
///
/// What was fetched last does not count: after `pr checkout --detach` that is the pull request,
/// whose commits are the server's.
#[derive(Debug, Default)]
pub struct Adrift {
    head: Option<String>,
    fetched: Option<String>,
}

impl Adrift {
    pub fn of(git: &dyn GitCtx) -> Result<Self> {
        if git.current_branch()?.is_some() {
            return Ok(Self::default());
        }
        let commit = |rev: &str| -> Result<Option<String>> {
            let out = git.try_run(&["rev-parse", "--verify", "--quiet", rev])?;
            Ok(out.ok.then(|| out.stdout.trim().to_owned()).filter(|id| !id.is_empty()))
        };
        Ok(Self { head: commit("HEAD^{commit}")?, fetched: commit("FETCH_HEAD^{commit}")? })
    }

    /// Now that HEAD is elsewhere, name the commits that nothing leads to any more, and the
    /// command that keeps them. git names them as well, where fjo's user does not see it.
    pub fn report(&self, git: &dyn GitCtx) {
        if let Some(said) = self.left_behind(git) {
            super::warn(&said);
        }
    }

    fn left_behind(&self, git: &dyn GitCtx) -> Option<String> {
        let left = Loose::of(git, self.head.as_ref()?, self.fetched.as_deref())?;
        Some(left.said(|commits| format!("HEAD was detached, and {commits} made there")))
    }
}

/// Reset `branch`, which is checked out, with `to`, and name the commits it alone had.
pub fn reset(git: &dyn GitCtx, branch: &BranchName, to: &Checkout) -> Result<()> {
    let full = branch.full();
    let old = git.ref_id(&full)?;
    in_the_way(switch(git, to), "checkout")?;
    let Some(old) = old else { return Ok(()) };
    // git moves it from wherever it is by then, and its reflog has where that was. Without one, or
    // where a hook has moved it since, it is where it was read.
    let before = git.try_run(&["rev-parse", "--verify", "--quiet", &format!("{full}@{{1}}")]);
    let before = before.ok().filter(|out| out.ok).map(|out| out.stdout.trim().to_owned());
    let later = before.filter(|id| git.is_ancestor(&old, id).unwrap_or(false));
    report_dropped(git, branch.as_str(), &later.unwrap_or(old));
    Ok(())
}

/// Name the commits that `branch`, reset from `old`, was the only one to have, and the command that
/// brings them back. Asked once it is reset. git says nothing about them.
pub fn report_dropped(git: &dyn GitCtx, branch: &str, old: &str) {
    if let Some(left) = Loose::of(git, old, None) {
        super::warn(&left.said(|commits| format!("{branch} was reset, and {commits} it had")));
    }
}

/// Commits that no ref leads to.
struct Loose {
    /// The last of them.
    tip: String,
    /// Each as `<id> <subject>`, the last first.
    commits: Vec<String>,
}

impl Loose {
    /// Those `tip` leads to, except what `but` does; `None` for none. Best effort: whatever moved
    /// has moved, and git's reflog has them.
    fn of(git: &dyn GitCtx, tip: &str, but: Option<&str>) -> Option<Self> {
        let mut argv = vec!["log", "--format=%h %s", tip, "--not", "HEAD", "--glob=refs/*"];
        argv.extend(but);
        argv.push("--");
        let commits: Vec<String> = git.stdout_of(&argv).ok()?.lines().map(str::to_owned).collect();
        (!commits.is_empty()).then(|| Self { tip: tip.to_owned(), commits })
    }

    /// `whose` says where they were, given "a commit" or "2 commits".
    fn said(&self, whose: impl FnOnce(&str) -> String) -> String {
        const SHOWN: usize = 5;
        let (whose, are, them) = match self.commits.len() {
            1 => (whose("a commit"), "is", "it"),
            n => (whose(&format!("{n} commits")), "are", "them"),
        };
        let mut list: Vec<String> =
            self.commits.iter().take(SHOWN).map(|c| format!("  {c}")).collect();
        if self.commits.len() > SHOWN {
            list.push(format!("  and {} more", self.commits.len() - SHOWN));
        }
        format!(
            "{whose} {are} on no branch now:\n{}\n`{}` keeps {them}; git deletes {them} in time \
             otherwise",
            list.join("\n"),
            super::steps::git(None, &["branch", "NAME", &self.tip])
        )
    }
}

/// `moved`, with git's refusal to overwrite untracked or ignored files (fjo's checkouts and
/// fast-forwards run with `--no-overwrite-ignore`) as a usage error that names them and says
/// what to do. `what` is git's word for the move: `checkout`, `fast-forward`. Any other
/// failure is returned as it was.
///
/// Files git would *remove* instead (a tracked directory going where an untracked file sits) are
/// said as such: the {what} would remove them.
pub fn in_the_way<T>(moved: Result<T>, what: &str) -> Result<T> {
    moved.map_err(|err| match Blocked::of(&err) {
        Some(blocked) => {
            let them = blocked.them();
            super::usage(format!(
                "the {what} would {}; move {them} aside (or delete {them}), then run the command \
                 again",
                blocked.said()
            ))
        }
        None => err,
    })
}

/// The local files git refused a checkout or fast-forward over: untracked or ignored files it
/// would overwrite, and untracked files it would remove. git names each kind under its own line
/// and may refuse for both at once, so both are kept: moving one kind aside would only meet the
/// refusal over the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    /// Untracked or ignored files the move would overwrite.
    pub overwrite: Vec<String>,
    /// Untracked files the move would remove.
    pub remove: Vec<String>,
}

impl Blocked {
    /// The files `err` is git refusing over, or `None` when it is any other failure.
    pub fn of(err: &forgejo_core::Error) -> Option<Self> {
        let overwrite = forgejo_core::context::git::in_the_way(err).unwrap_or_default();
        let remove = forgejo_core::context::git::removed_in_the_way(err).unwrap_or_default();
        (!overwrite.is_empty() || !remove.is_empty()).then_some(Self { overwrite, remove })
    }

    /// What the move would do to them: "overwrite 1 untracked or ignored file you have locally:
    /// a, and remove 1 untracked file you have locally: b", at most five of each named.
    pub fn said(&self) -> String {
        let kinds = [
            (&self.overwrite, "overwrite", "untracked or ignored"),
            (&self.remove, "remove", "untracked"),
        ];
        let said: Vec<String> = kinds
            .into_iter()
            .filter(|(paths, ..)| !paths.is_empty())
            .map(|(paths, does, which)| refused_as(paths, does, which))
            .collect();
        said.join(", and ")
    }

    /// `it` for one file, `them` for several.
    pub fn them(&self) -> &'static str {
        if self.overwrite.len() + self.remove.len() == 1 { "it" } else { "them" }
    }
}

/// "overwrite 2 untracked or ignored files you have locally: a, b", at most five named.
fn refused_as(paths: &[String], does: &str, which: &str) -> String {
    const SHOWN: usize = 5;
    let mut list: Vec<String> = paths.iter().take(SHOWN).cloned().collect();
    if paths.len() > SHOWN {
        list.push(format!("and {} more", paths.len() - SHOWN));
    }
    let s = if paths.len() == 1 { "" } else { "s" };
    format!("{does} {} {which} file{s} you have locally: {}", paths.len(), list.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::context::git::{GitCli, GitIo, GitOutput, Remote};
    use std::path::{Path, PathBuf};

    /// Real git, in a clone where somebody commits right before a checkout.
    struct Busy<'a>(GitCli, &'a Path);

    impl GitCtx for Busy<'_> {
        fn exec(&self, argv: &[std::ffi::OsString], io: GitIo) -> Result<GitOutput> {
            if argv.first().is_some_and(|sub| sub == "checkout") {
                let late = ["commit", "-q", "--allow-empty", "-m", "late"];
                crate::cmd::support::testing::git_in(self.1, &late);
            }
            self.0.exec(argv, io)
        }
        fn git_dir(&self) -> Result<Option<PathBuf>> {
            self.0.git_dir()
        }
        fn remotes(&self) -> Result<Vec<Remote>> {
            self.0.remotes()
        }
        fn config_get(&self, key: &str) -> Result<Option<String>> {
            self.0.config_get(key)
        }
        fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
            self.0.config_get_regexp(pattern)
        }
        fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
            self.0.config_set_local(key, value)
        }
        fn config_unset_local(&self, key: &str) -> Result<()> {
            self.0.config_unset_local(key)
        }
        fn current_branch(&self) -> Result<Option<String>> {
            self.0.current_branch()
        }
    }

    /// Bug this prevents: a commit made between fjo's look at the branch and git's reset of it
    /// dropped and not named. Without a reflog, what fjo saw is.
    #[test]
    fn a_reset_names_a_commit_made_just_before_it() {
        for reflog in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let sh = |args: &[&str]| crate::cmd::support::testing::git_in(dir.path(), args);
            sh(&["init", "-q", "-b", "main"]);
            sh(&["config", "core.logAllRefUpdates", if reflog { "true" } else { "false" }]);
            sh(&["commit", "-q", "--allow-empty", "-m", "base"]);
            let base = sh(&["rev-parse", "HEAD"]);
            sh(&["commit", "-q", "--allow-empty", "-m", "early"]);
            let git = Busy(GitCli::in_dir(dir.path()), dir.path());
            let main = BranchName::new("main").unwrap();
            let to = Checkout::new_branch(main.clone()).from_point(Rev::new(&*base).unwrap());
            let to = to.forced(true);
            let moved = || reset(&git, &main, &to).unwrap();
            let ((), said) = crate::output::capture::said_by(moved);
            assert_eq!(sh(&["rev-parse", "HEAD"]), base);
            assert!(said.contains(" early\n"), "{said}");
            assert_eq!(said.contains(" late\n"), reflog, "{said}");
            assert!(said.contains("git deletes"), "{said}");
        }
    }

    /// Bug this prevents: a ref force-pushed between `ls-remote` and the fetch, so the id fjo
    /// went on to merge, reset to or cherry-pick onto was one the clone never received. The
    /// commit is checked after the fetch; one that is missing is asked for again and fetched
    /// again, a bounded number of times, then refused saying it moved.
    #[test]
    fn a_ref_that_moves_under_the_fetch_is_asked_for_again() {
        use forgejo_core::context::git::FakeGit;
        let raced = FakeGit::repo()
            .with_advertised("refs/heads/main", "gone")
            .with_advertised("refs/heads/main", "new")
            .with_rev("new^{commit}");
        assert_eq!(
            fetch_ref_commit(&raced, "origin", "refs/heads/main", true).unwrap(),
            RemoteCommit::At("new".to_owned())
        );
        let lines = raced.command_lines();
        assert_eq!(lines.iter().filter(|l| l.starts_with("ls-remote")).count(), 2, "{lines:?}");
        assert_eq!(lines.iter().filter(|l| l.starts_with("fetch")).count(), 2, "{lines:?}");

        let lost = FakeGit::repo().with_advertised("refs/heads/main", "never-here");
        let moving = fetch_ref_commit(&lost, "origin", "refs/heads/main", true).unwrap();
        assert_eq!(moving, RemoteCommit::Moving);
        let e = moving.found("origin", "refs/heads/main").unwrap_err();
        assert!(e.to_string().contains("moved"), "{e}");
        let fetches = lost.command_lines().iter().filter(|l| l.starts_with("fetch")).count();
        assert_eq!(fetches, FETCH_ATTEMPTS, "bounded");

        let none = FakeGit::repo();
        assert_eq!(
            fetch_ref_commit(&none, "origin", "refs/heads/main", true).unwrap(),
            RemoteCommit::NoRef
        );
        assert!(!none.command_lines().iter().any(|l| l.starts_with("fetch")), "nothing to fetch");
    }

    /// Bug this prevents: a fast-forward git refused for some other reason (an `index.lock`
    /// left behind, say) on a branch that only lags and has a clean tree, reported as a
    /// divergence ("it has commits … does not"). Only a branch that does not lag is diverged;
    /// otherwise git's own failure comes through as it was.
    #[test]
    fn a_lagging_clean_branch_git_would_not_move_is_gits_failure() {
        use forgejo_core::context::git::FakeGit;
        let git = FakeGit::repo()
            .with_branch("main")
            .with_ancestor("refs/heads/main", "tip")
            .with_diverged_branch();
        let e = fast_forward_to(&git, "main", "tip").expect_err("git's failure");
        let said = format!("{e:?}");
        assert!(said.contains("Not possible to fast-forward"), "{said}");
        let diverged = FakeGit::repo().with_branch("main").with_diverged_branch();
        assert_eq!(fast_forward_to(&diverged, "main", "tip").unwrap(), Forwarded::Diverged);
        let dirty = FakeGit::repo()
            .with_branch("main")
            .with_ancestor("refs/heads/main", "tip")
            .with_status(" M a\n")
            .with_diverged_branch();
        assert_eq!(fast_forward_to(&dirty, "main", "tip").unwrap(), Forwarded::Uncommitted);
    }

    /// Bug this prevents: `merge.autoStash` and `mergeOptions` counting for a fast-forward of fjo's: a
    /// stash whose changes came back as conflicts, or a squash that left the branch where it was
    /// and was reported as done.
    #[test]
    fn a_fast_forward_takes_no_option_from_the_users_merges() {
        use crate::cmd::support::testing::git_in;
        use forgejo_core::context::git::GitCli;
        let dir = tempfile::tempdir().unwrap();
        let at = |args: &[&str]| git_in(dir.path(), args);
        let write = |text: &str| std::fs::write(dir.path().join("a"), text).unwrap();
        at(&["init", "-q", "-b", "main"]);
        write("1\n");
        at(&["add", "."]);
        at(&["commit", "-qm", "one"]);
        at(&["checkout", "-q", "-b", "next"]);
        write("2\n");
        at(&["commit", "-qam", "two"]);
        let tip = at(&["rev-parse", "HEAD"]);
        at(&["checkout", "-q", "main"]);
        at(&["config", "merge.autoStash", "true"]);
        let git = GitCli::in_dir(dir.path());

        write("mine\n");
        assert_eq!(fast_forward_to(&git, "main", &tip).unwrap(), Forwarded::Uncommitted);
        assert_eq!(std::fs::read_to_string(dir.path().join("a")).unwrap(), "mine\n");
        assert_eq!(at(&["stash", "list"]), "");

        write("1\n");
        at(&["config", "branch.main.mergeOptions", "--squash --no-ff --autostash"]);
        assert_eq!(fast_forward_to(&git, "main", &tip).unwrap(), Forwarded::Done);
        assert_eq!(at(&["rev-parse", "main"]), tip);
    }

    /// A repository with `main` (one commit), and `other`, which has a commit more.
    fn two_branches() -> (tempfile::TempDir, forgejo_core::context::git::GitCli) {
        use crate::cmd::support::testing::git_in;
        let dir = tempfile::tempdir().unwrap();
        let at = |args: &[&str]| git_in(dir.path(), args);
        std::fs::write(dir.path().join("a"), "1\n").unwrap();
        at(&["init", "-q", "-b", "main"]);
        at(&["add", "."]);
        at(&["commit", "-qm", "one"]);
        at(&["checkout", "-q", "-b", "other"]);
        std::fs::write(dir.path().join("a"), "2\n").unwrap();
        at(&["commit", "-qam", "two"]);
        at(&["checkout", "-q", "main"]);
        let git = forgejo_core::context::git::GitCli::in_dir(dir.path());
        (dir, git)
    }

    /// Bug this prevents: a checkout in the middle of a merge, rebase, cherry-pick, revert or
    /// bisect. git lets most of them through, and the commit that ends the operation then lands on
    /// the pull request's branch.
    #[test]
    fn a_checkout_waits_for_what_git_is_in_the_middle_of() {
        use crate::cmd::support::testing::git_in;
        let (dir, git) = two_branches();
        let at = |args: &[&str]| git_in(dir.path(), args);
        refuse_amid(&git, None).expect("nothing in progress");

        let ongoing: [(&[&str], &str, &[&str]); 5] = [
            (&["merge", "--no-ff", "--no-commit", "other"], "merge", &["merge", "--abort"]),
            (&["cherry-pick", "-n", "other"], "", &["reset", "-q", "--hard"]),
            (&["bisect", "start"], "bisect", &["bisect", "reset"]),
            (
                &["-c", "sequence.editor=sed -i 1ibreak", "rebase", "-q", "-i", "main", "other"],
                "rebase",
                &["rebase", "--abort"],
            ),
            (&["checkout", "-q", "main"], "", &["status"]),
        ];
        for (begin, named, end) in ongoing {
            at(begin);
            let answer = refuse_amid(&git, Some("go elsewhere"));
            if named.is_empty() {
                answer.expect("no operation that a checkout disturbs");
            } else {
                let said = answer.expect_err(named).to_string();
                assert!(said.contains(&format!("a {named} is in progress here")), "{said}");
                assert!(said.contains("--abort") || said.contains("bisect reset"), "{said}");
                assert!(said.ends_with(", or go elsewhere"), "{said}");
            }
            at(end);
        }

        // One pick, or one revert, that stopped at a conflict.
        std::fs::write(dir.path().join("a"), "3\n").unwrap();
        at(&["checkout", "-q", "main"]);
        at(&["commit", "-qam", "three"]);
        for (verb, what) in [("cherry-pick", "other"), ("revert", "other")] {
            assert!(!git.try_run(&[verb, what]).unwrap().ok, "a conflict");
            let said = refuse_amid(&git, None).expect_err(verb).to_string();
            assert!(said.contains(&format!("a {verb} is in progress here")), "{said}");
            at(&[verb, "--abort"]);
        }
    }

    /// Bug this prevents: a `post-checkout` hook that failed taken for a refused checkout, though
    /// HEAD was on the branch by then: no upstream and no record of the pull request for it.
    #[cfg(unix)]
    #[test]
    fn a_checkout_whose_hook_failed_is_still_a_checkout() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, git) = two_branches();
        let hooks = dir.path().join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("post-checkout");
        std::fs::write(&hook, "#!/bin/sh\necho no >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let other = Checkout::Branch(BranchName::new("other").unwrap());
        assert!(git.checkout(&other).is_err(), "git says it failed");
        crate::cmd::support::testing::git_in(
            dir.path(),
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        );
        crate::cmd::support::testing::git_in(dir.path(), &["reset", "-q", "--hard"]);
        switch(&git, &other).expect("on the branch");
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("other"));
        switch(&git, &Checkout::Detach(Rev::new("main").unwrap())).expect("at main");
        assert_eq!(git.current_branch().unwrap(), None);

        let tree = dir.path().join("tree");
        let made = git.worktree_add(&tree, &BranchName::new("other").unwrap());
        assert!(made.is_err(), "git says it failed");
        made_worktree(&git, &tree, &other, made).expect("the worktree is there");
        // One that was not made stays an error, as a switch that was refused does.
        let made = git.worktree_add(&dir.path().join("two"), &BranchName::new("other").unwrap());
        made_worktree(&git, &dir.path().join("two"), &other, made).expect_err("in use");
        std::fs::write(dir.path().join("a"), "mine\n").unwrap();
        switch(&git, &Checkout::Detach(Rev::new("other").unwrap())).expect_err("an edit");
    }

    /// Bug this prevents: commits made on a detached HEAD left behind without a word, because git's
    /// own warning is not shown.
    #[test]
    fn commits_only_a_detached_head_holds_are_named() {
        use crate::cmd::support::testing::git_in;
        let (dir, git) = two_branches();
        let at = |args: &[&str]| git_in(dir.path(), args);
        let left = |adrift: &Adrift| adrift.left_behind(&git);

        assert_eq!(left(&Adrift::of(&git).unwrap()), None, "on a branch");
        at(&["checkout", "-q", "--detach", "other"]);
        let on_a_branch = Adrift::of(&git).unwrap();
        for n in 1..=7 {
            at(&["commit", "-q", "--allow-empty", "-m", &format!("mine {n}")]);
        }
        let head = at(&["rev-parse", "HEAD"]);
        let mine = Adrift::of(&git).unwrap();
        assert_eq!(left(&mine), None, "HEAD is still there");
        at(&["checkout", "-q", "main"]);
        assert_eq!(left(&on_a_branch), None, "other has that commit");
        let said = left(&mine).expect("seven commits");
        assert!(said.contains("7 commits made there are on no branch now"), "{said}");
        assert!(said.contains("mine 7") && said.contains("and 2 more"), "{said}");
        assert!(said.contains(&format!("git branch NAME {head}")), "{said}");

        // A pull request that was looked at with --detach is the server's to keep.
        at(&["fetch", "-q", ".", &head]);
        at(&["checkout", "-q", "--detach", &head]);
        let looked_at = Adrift::of(&git).unwrap();
        at(&["checkout", "-q", "main"]);
        assert_eq!(left(&looked_at), None);
    }

    /// Files git would remove are said as removed, not as overwritten.
    #[test]
    fn files_git_would_remove_are_said_as_removed() {
        let err = forgejo_core::Error::new(forgejo_core::error::ErrorKind::GitFailed {
            command: "git checkout x".to_owned(),
            stderr: "error: The following untracked working tree files would be removed by \
                     checkout:\n\told/file\nAborting"
                .to_owned(),
            status: Some(1),
            redirects_off: None,
        });
        let e = in_the_way::<()>(Err(err), "checkout").unwrap_err();
        let said = e.to_string();
        assert!(
            said.contains("would remove 1 untracked file") && said.contains("old/file"),
            "{said}"
        );
    }

    /// Bug this prevents: git refusing over files it would overwrite *and* files it would
    /// remove, said as the first kind alone, so moving those aside met the second refusal.
    /// Both kinds are named in one message.
    #[test]
    fn files_git_would_overwrite_and_remove_are_both_said() {
        let err = forgejo_core::Error::new(forgejo_core::error::ErrorKind::GitFailed {
            command: "git checkout x".to_owned(),
            stderr: "error: The following untracked working tree files would be overwritten by \
                     checkout:\n\tlocal.toml\nPlease move or remove them before you switch \
                     branches.\nerror: The following untracked working tree files would be \
                     removed by checkout:\n\told/file\nPlease move or remove them before you \
                     switch branches.\nAborting"
                .to_owned(),
            status: Some(1),
            redirects_off: None,
        });
        let said = in_the_way::<()>(Err(err), "checkout").unwrap_err().to_string();
        assert!(said.contains("would overwrite 1 untracked or ignored file"), "{said}");
        assert!(said.contains("local.toml") && said.contains("old/file"), "{said}");
        assert!(said.contains("remove 1 untracked file"), "{said}");
    }
}
