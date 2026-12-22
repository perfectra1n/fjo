//! Canned git state for tests.
//!
//! Every test in this crate that touches git uses this: no temporary repositories, no
//! `git init`, no process spawns, so the suite runs in microseconds and cannot be affected by
//! the developer's global gitconfig — or by whether `git` is installed at all.
//!
//! The fake does **not** reimplement git. It answers the reads from canned state and records
//! the writes as the argv they would have produced. That is deliberate: the thing worth
//! testing about `push_agit` is that it produces
//! `push --force origin HEAD:refs/for/main/topic -o title=…`, and a fake that simulated a
//! receive-pack would be testing itself.
//!
//! Because the derived reads go through [`GitCtx::exec`] like everything else, the fake
//! recognises them **by their exact argv**. If a provided method's argv changes, the fake
//! stops recognising it and the test fails — which is the coupling we want, not an accident.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use crate::error::Result;

use super::spec::{CommitMessage, GitIo, GitOutput};
use super::{GitCtx, LocalBranch, Remote};

/// One recorded `git` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitAction {
    pub argv: Vec<String>,
    pub io: GitIo,
}

impl GitAction {
    /// The argv as one space-separated line, for a readable assertion.
    pub fn line(&self) -> String {
        self.argv.join(" ")
    }

    /// Whether this invocation starts with `prefix`.
    pub fn starts_with(&self, prefix: &[&str]) -> bool {
        self.argv.len() >= prefix.len() && self.argv.iter().zip(prefix).all(|(a, b)| a == b)
    }
}

/// A programmable [`GitCtx`].
///
/// A clone is another handle on the same repository: a remote added through one is there for the
/// other, and what one runs the other lists.
#[derive(Debug, Default, Clone)]
pub struct FakeGit {
    git_dir: Option<PathBuf>,
    remotes: Rc<RefCell<Vec<Remote>>>,
    config: Rc<RefCell<BTreeMap<String, String>>>,
    branch: Option<String>,
    /// What `git rev-parse --show-prefix` prints in a repository.
    prefix: String,
    /// What `git ls-remote <remote> <ref>` advertises, by ref: one id per call, in order, the
    /// last repeated — so a test can stage a ref that moves between two calls.
    advertised: Rc<RefCell<BTreeMap<String, VecDeque<String>>>>,

    // ---- canned answers for the derived reads
    revs: BTreeSet<String>,
    ancestors: BTreeSet<(String, String)>,
    status: String,
    log: BTreeMap<String, Vec<CommitMessage>>,
    ff_only_succeeds: bool,
    branches: RefCell<Vec<LocalBranch>>,
    /// Untracked or ignored files `checkout` and `merge --ff-only` refuse to overwrite.
    in_the_way: Vec<String>,
    /// Untracked files `merge --ff-only` refuses to remove.
    removed_in_the_way: Vec<String>,
    /// Branches checked out in other worktrees, for `git worktree list --porcelain`.
    worktree_branches: Vec<String>,

    // ---- what an unrecognised invocation returns
    responses: Rc<RefCell<VecDeque<GitOutput>>>,

    /// What `git version` says; `None` is a current git.
    version: Option<String>,

    actions: Rc<RefCell<Vec<GitAction>>>,
}

impl FakeGit {
    /// A directory that is not a git repository.
    pub fn not_a_repo() -> Self {
        Self::default()
    }

    /// A repository with no remotes.
    pub fn repo() -> Self {
        Self {
            git_dir: Some(PathBuf::from(".git")),
            // A fast-forward works unless a test says otherwise; the interesting case is the
            // divergence, and it should have to be asked for.
            ff_only_succeeds: true,
            ..Self::default()
        }
    }

    /// What `git version` answers, e.g. `git version 2.28.0`, for code that adapts to an older
    /// git. The answer is not recorded as an action: asking is not something a command does.
    #[must_use]
    pub fn with_version(mut self, line: &str) -> Self {
        self.version = Some(line.to_owned());
        self
    }

    /// Adds a remote whose fetch and push URLs are the same, which is the usual case.
    #[must_use]
    pub fn with_remote(self, name: &str, url: &str) -> Self {
        self.remotes.borrow_mut().push(Remote {
            name: name.to_owned(),
            fetch: Some(url.to_owned()),
            push: vec![url.to_owned()],
        });
        self
    }

    /// Adds a remote with distinct fetch and push URLs, as `pushInsteadOf` or an explicit
    /// `pushurl` produces.
    #[must_use]
    pub fn with_split_remote(self, name: &str, fetch: &str, push: &str) -> Self {
        self.with_push_urls(name, fetch, &[push])
    }

    /// Adds a remote with any number of `pushurl`s: git pushes to each.
    #[must_use]
    pub fn with_push_urls(self, name: &str, fetch: &str, push: &[&str]) -> Self {
        self.remotes.borrow_mut().push(Remote {
            name: name.to_owned(),
            fetch: Some(fetch.to_owned()),
            push: push.iter().map(ToString::to_string).collect(),
        });
        self
    }

    #[must_use]
    pub fn with_config(self, key: &str, value: &str) -> Self {
        self.config.borrow_mut().insert(key.to_owned(), value.to_owned());
        self
    }

    /// Where the working directory is in the work tree, as `git rev-parse --show-prefix`
    /// prints it (`docs/`); a repository's root, the empty prefix, unless a test says otherwise.
    #[must_use]
    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.to_owned();
        self
    }

    #[must_use]
    pub fn with_branch(mut self, name: &str) -> Self {
        self.branch = Some(name.to_owned());
        self
    }

    /// A revision that resolves — `git rev-parse --verify` will succeed for it.
    #[must_use]
    pub fn with_rev(mut self, rev: &str) -> Self {
        self.revs.insert(rev.to_owned());
        self
    }

    /// The remote advertises `refname` at `id` (`git ls-remote`). Called again for the same
    /// ref, the next `ls-remote` answers with the next id: a ref force-pushed in between.
    #[must_use]
    pub fn with_advertised(self, refname: &str, id: &str) -> Self {
        self.advertised
            .borrow_mut()
            .entry(refname.to_owned())
            .or_default()
            .push_back(id.to_owned());
        self
    }

    /// `ancestor` is reachable from `descendant`, so a fast-forward between them is possible.
    #[must_use]
    pub fn with_ancestor(mut self, ancestor: &str, descendant: &str) -> Self {
        self.ancestors.insert((ancestor.to_owned(), descendant.to_owned()));
        self
    }

    /// What `git status --porcelain` says. Non-empty means a dirty work tree.
    #[must_use]
    pub fn with_status(mut self, porcelain: &str) -> Self {
        self.status = porcelain.to_owned();
        self
    }

    /// The commits in a revision range, oldest first.
    #[must_use]
    pub fn with_log(mut self, range: &str, commits: &[(&str, &str)]) -> Self {
        self.log.insert(
            range.to_owned(),
            commits
                .iter()
                .map(|(s, b)| CommitMessage { subject: (*s).to_owned(), body: (*b).to_owned() })
                .collect(),
        );
        self
    }

    /// A local branch at `tip`, tracking `remote` if given, for `git for-each-ref refs/heads`.
    /// `git branch -D` removes it again.
    #[must_use]
    pub fn with_local_branch(self, name: &str, tip: &str, remote: Option<&str>) -> Self {
        match remote {
            Some(remote) => self.with_tracking_branch(name, tip, remote, name),
            None => {
                self.branches.borrow_mut().push(LocalBranch {
                    name: name.to_owned(),
                    tip: tip.to_owned(),
                    remote: None,
                    upstream: None,
                });
                self
            }
        }
    }

    /// A local branch at `tip` that tracks `remote`'s branch `upstream`, under another name.
    #[must_use]
    pub fn with_tracking_branch(self, name: &str, tip: &str, remote: &str, upstream: &str) -> Self {
        self.branches.borrow_mut().push(LocalBranch {
            name: name.to_owned(),
            tip: tip.to_owned(),
            remote: Some(remote.to_owned()),
            upstream: Some(upstream.to_owned()),
        });
        // Where `local_branches` reads the tracking from, as `git branch -u` writes it.
        self.with_config(&format!("branch.{name}.remote"), remote)
            .with_config(&format!("branch.{name}.merge"), &format!("refs/heads/{upstream}"))
    }

    /// Files in the way of the next `checkout` or `merge --ff-only`, which git refuses to
    /// overwrite (with `--no-overwrite-ignore`, ignored ones too), naming them.
    #[must_use]
    pub fn with_in_the_way(mut self, paths: &[&str]) -> Self {
        self.in_the_way.extend(paths.iter().map(|p| (*p).to_owned()));
        self
    }

    /// Untracked files the next `merge --ff-only` or checkout would remove, which git refuses
    /// to do, naming them (a file deleted from the index but kept on disk, that the target deletes).
    #[must_use]
    pub fn with_removed_in_the_way(mut self, paths: &[&str]) -> Self {
        self.removed_in_the_way.extend(paths.iter().map(|p| (*p).to_owned()));
        self
    }

    /// A branch checked out in another worktree of the clone.
    #[must_use]
    pub fn with_worktree_branch(mut self, branch: &str) -> Self {
        self.worktree_branches.push(branch.to_owned());
        self
    }

    /// git's refusal over [`FakeGit::with_in_the_way`]'s files and
    /// [`FakeGit::with_removed_in_the_way`]'s, as `what` says it: each kind under its own line,
    /// both at once when there are both, as git does.
    fn refused(&self, what: &str) -> GitOutput {
        let section = |paths: &[String], does: &str| {
            if paths.is_empty() {
                return String::new();
            }
            let listed: String = paths.iter().map(|p| format!("\t{p}\n")).collect();
            format!(
                "error: The following untracked working tree files would be {does} by \
                 {what}:\n{listed}Please move or remove them before you {what}.\n"
            )
        };
        let said = section(&self.in_the_way, "overwritten")
            + &section(&self.removed_in_the_way, "removed");
        GitOutput::failure(1, format!("{said}Aborting"))
    }

    /// Make `git merge --ff-only` refuse, as it does on a diverged branch.
    #[must_use]
    pub fn with_diverged_branch(mut self) -> Self {
        self.ff_only_succeeds = false;
        self
    }

    /// Queue what the next unrecognised invocation (a push, a clone, a checkout) returns.
    /// Queued in order; once the queue is empty, invocations succeed silently.
    #[must_use]
    pub fn with_response(self, out: GitOutput) -> Self {
        self.responses.borrow_mut().push_back(out);
        self
    }

    /// What `config_set_local` recorded, so a test can assert on what would have been
    /// written.
    pub fn config_snapshot(&self) -> BTreeMap<String, String> {
        self.config.borrow().clone()
    }

    /// Every `git` invocation, in order.
    pub fn actions(&self) -> Vec<GitAction> {
        self.actions.borrow().clone()
    }

    /// Every invocation rendered as a command line, for a readable assertion.
    pub fn command_lines(&self) -> Vec<String> {
        self.actions.borrow().iter().map(GitAction::line).collect()
    }

    /// The first invocation starting with `prefix`, if any.
    pub fn action_starting_with(&self, prefix: &[&str]) -> Option<GitAction> {
        self.actions.borrow().iter().find(|a| a.starts_with(prefix)).cloned()
    }
}

/// The full message git would print for `--pretty=format:%B`.
fn full_message(c: &CommitMessage) -> String {
    if c.body.is_empty() { c.subject.clone() } else { format!("{}\n\n{}", c.subject, c.body) }
}

impl GitCtx for FakeGit {
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        let args: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        if args == ["version"] {
            let line = self.version.clone().unwrap_or_else(|| "git version 2.99.0".to_owned());
            return Ok(GitOutput::success().with_stdout(line));
        }
        self.actions.borrow_mut().push(GitAction { argv: args.clone(), io });
        // A dry run prefixes every read with `--no-optional-locks` and `-c key=value` pairs; the
        // reads below are recognised the same with or without them.
        let mut start = 0;
        while let Some(word) = args.get(start) {
            match word.as_str() {
                "--no-optional-locks" => start += 1,
                "-c" => start += 2,
                _ => break,
            }
        }
        let as_str: Vec<&str> = args.iter().skip(start).map(String::as_str).collect();

        // The derived reads, recognised by the exact argv their provided method builds.
        match as_str.as_slice() {
            // A local branch's tip, as `with_local_branch` set it.
            ["show-ref", "--verify", "--hash", refname] => {
                let tip = refname.strip_prefix("refs/heads/").and_then(|name| {
                    self.branches.borrow().iter().find(|b| b.name == name).map(|b| b.tip.clone())
                });
                return Ok(match tip {
                    Some(tip) => GitOutput::success().with_stdout(format!("{tip}\n")),
                    None => GitOutput::failure(1, format!("fatal: '{refname}' - not a valid ref")),
                });
            }
            ["rev-parse", "--verify", "--quiet", rev] => {
                return Ok(ok_or_no(self.revs.contains(*rev)));
            }
            ["ls-remote", _remote, refname] => {
                let mut advertised = self.advertised.borrow_mut();
                let id = advertised.get_mut(*refname).and_then(|ids| {
                    if ids.len() > 1 { ids.pop_front() } else { ids.front().cloned() }
                });
                let line = id.map(|id| format!("{id}\t{refname}\n")).unwrap_or_default();
                return Ok(GitOutput::success().with_stdout(line));
            }
            ["merge-base", "--is-ancestor", a, b] => {
                let pair = ((*a).to_owned(), (*b).to_owned());
                return Ok(ok_or_no(self.ancestors.contains(&pair)));
            }
            // A git directory no backport worktree has been made in yet.
            ["worktree", "list", "--porcelain"] => {
                let main = self
                    .branch
                    .iter()
                    .map(|b| format!("worktree /fake/repo\nbranch refs/heads/{b}\n\n"));
                let others = self
                    .worktree_branches
                    .iter()
                    .map(|b| format!("worktree /fake/{b}\nbranch refs/heads/{b}\n\n"));
                return Ok(GitOutput::success().with_stdout(main.chain(others).collect::<String>()));
            }
            ["rev-parse", "--show-toplevel"] => {
                return Ok(GitOutput::success().with_stdout("/fake/repo\n".to_owned()));
            }
            ["-C", _, "rev-parse", "--git-common-dir"] => {
                return Ok(GitOutput::success().with_stdout(".git\n".to_owned()));
            }
            // No `sequencer` directory to find: a stopped pick is `with_rev("CHERRY_PICK_HEAD")`.
            ["rev-parse", "--absolute-git-dir"] | ["-C", _, "rev-parse", "--absolute-git-dir"] => {
                return Ok(GitOutput::failure(128, "fatal: not a real directory"));
            }
            ["rev-parse", "--show-prefix"] => {
                return Ok(match self.git_dir {
                    Some(_) => GitOutput::success().with_stdout(format!("{}\n", self.prefix)),
                    None => GitOutput::failure(128, "fatal: not a git repository"),
                });
            }
            ["status", "--porcelain", "--untracked-files=normal"] => {
                return Ok(GitOutput::success().with_stdout(self.status.clone()));
            }
            ["status", "--porcelain", "--untracked-files=no"] => {
                let tracked: Vec<&str> =
                    self.status.lines().filter(|l| !l.starts_with("??")).collect();
                return Ok(GitOutput::success().with_stdout(tracked.join("\n")));
            }
            // git checks a branch out in one worktree at a time.
            ["checkout", "--no-overwrite-ignore", rev, "--"]
                if self.worktree_branches.iter().any(|b| b == rev) =>
            {
                return Ok(GitOutput::failure(
                    128,
                    format!("fatal: '{rev}' is already used by worktree at '/fake/{rev}'"),
                ));
            }
            ["checkout", "--no-overwrite-ignore", ..]
                if !self.in_the_way.is_empty() || !self.removed_in_the_way.is_empty() =>
            {
                return Ok(self.refused("checkout"));
            }
            ["for-each-ref", format, "refs/heads"] if format.starts_with("--format=") => {
                let lines: Vec<String> = self
                    .branches
                    .borrow()
                    .iter()
                    .map(|b| format!("{}\0{}", b.name, b.tip))
                    .collect();
                return Ok(GitOutput::success().with_stdout(lines.join("\n")));
            }
            ["branch", "-D" | "-d", name] => {
                self.branches.borrow_mut().retain(|b| b.name != *name);
                return Ok(self
                    .responses
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(GitOutput::success));
            }
            ["merge", "--ff-only", "--no-squash", "--no-autostash", "--no-overwrite-ignore", _] => {
                if !self.in_the_way.is_empty() || !self.removed_in_the_way.is_empty() {
                    return Ok(self.refused("merge"));
                }
                return Ok(if self.ff_only_succeeds {
                    GitOutput::success()
                } else {
                    GitOutput::failure(1, "fatal: Not possible to fast-forward, aborting.")
                });
            }
            ["log", "--reverse", "--no-merges", pretty, range, "--"] => {
                let commits = self.log.get(*range).cloned().unwrap_or_default();
                let rendered = if *pretty == "--pretty=format:%s" {
                    commits.iter().map(|c| c.subject.clone()).collect::<Vec<_>>().join("\n")
                } else {
                    // `%B%x00`: each message followed by a NUL.
                    commits.iter().map(full_message).collect::<Vec<_>>().join("\0")
                };
                return Ok(GitOutput::success().with_stdout(rendered));
            }
            // Kept in sync with the fake's own remote list, so a test can add a remote and
            // then resolve against it.
            ["remote", "add", name, url] => {
                if self.remotes.borrow().iter().any(|r| r.name == *name) {
                    let said = format!("error: remote {name} already exists.");
                    return Ok(GitOutput::failure(3, said));
                }
                self.remotes.borrow_mut().push(Remote {
                    name: (*name).to_owned(),
                    fetch: Some((*url).to_owned()),
                    push: vec![(*url).to_owned()],
                });
                return Ok(GitOutput::success());
            }
            ["remote", "rename", from, to] => {
                let mut remotes = self.remotes.borrow_mut();
                match remotes.iter_mut().find(|r| r.name == *from) {
                    Some(r) => r.name = (*to).to_owned(),
                    None => {
                        return Ok(GitOutput::failure(
                            128,
                            format!("error: No such remote: '{from}'"),
                        ));
                    }
                }
                // Git renames the section, and so every key in it.
                let mut config = self.config.borrow_mut();
                *config = std::mem::take(&mut *config)
                    .into_iter()
                    .map(|(key, value)| match key.strip_prefix(&format!("remote.{from}.")) {
                        Some(rest) => (format!("remote.{to}.{rest}"), value),
                        None => (key, value),
                    })
                    .collect();
                return Ok(GitOutput::success());
            }
            ["config", "--local", "--unset-all", key] => {
                self.config.borrow_mut().remove(*key);
                return Ok(GitOutput::success());
            }
            ["config", "--local", key, value] => {
                self.config.borrow_mut().insert((*key).to_owned(), (*value).to_owned());
                return Ok(GitOutput::success());
            }
            _ => {}
        }

        Ok(self.responses.borrow_mut().pop_front().unwrap_or_else(GitOutput::success))
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        Ok(self.git_dir.clone())
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        Ok(self.remotes.borrow().clone())
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.config.borrow().get(key).cloned())
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        // A deliberately tiny subset of regex: `^prefix`, `suffix$`, and plain substrings.
        // That covers every pattern this crate uses, and a fake that implemented real regex
        // would be testing the regex engine rather than the caller.
        let anchored_start = pattern.strip_prefix('^');
        let pattern_body = anchored_start.unwrap_or(pattern);
        let (body, anchored_end) = match pattern_body.strip_suffix('$') {
            Some(b) => (b, true),
            None => (pattern_body, false),
        };
        let literal = body.replace("\\.", ".").replace(".*", "\u{0}");
        let (head, tail) = literal.split_once('\u{0}').unwrap_or((literal.as_str(), ""));

        let mut all: Vec<(String, String)> =
            self.config.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        // A remote's addresses are configuration too.
        for Remote { name, fetch, push } in self.remotes.borrow().iter() {
            all.extend(fetch.iter().map(|url| (format!("remote.{name}.url"), url.clone())));
            let own = push.iter().filter(|_| push.first() != fetch.as_ref() || push.len() > 1);
            all.extend(own.map(|url| (format!("remote.{name}.pushurl"), url.clone())));
        }
        all.retain(|(k, _)| {
            let head_ok =
                if anchored_start.is_some() { k.starts_with(head) } else { k.contains(head) };
            let tail_ok = if anchored_end { k.ends_with(tail) } else { k.contains(tail) };
            head_ok && tail_ok
        });
        Ok(all)
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        self.actions.borrow_mut().push(GitAction {
            argv: vec!["config".to_owned(), "--local".to_owned(), key.to_owned(), value.to_owned()],
            io: GitIo::Capture,
        });
        self.config.borrow_mut().insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        self.actions.borrow_mut().push(GitAction {
            argv: vec![
                "config".to_owned(),
                "--local".to_owned(),
                "--unset-all".to_owned(),
                key.to_owned(),
            ],
            io: GitIo::Capture,
        });
        // Idempotent, like the real thing: removing an absent key is success.
        self.config.borrow_mut().remove(key);
        Ok(())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        Ok(self.branch.clone())
    }
}

/// git's "no" — exit 1 with nothing on stderr — versus its "yes".
fn ok_or_no(yes: bool) -> GitOutput {
    if yes { GitOutput::success() } else { GitOutput::failure(1, String::new()) }
}
