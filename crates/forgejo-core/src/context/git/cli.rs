//! `git` on `$PATH`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::trust::{RedirectsOff, TrustedRoots};
use crate::error::{Error, ErrorKind, Result, usage};

use super::spec::{GitIo, GitOutput};
use super::{GitCtx, Remote};

/// The real thing: `git` on `$PATH`.
#[derive(Debug, Clone, Default)]
pub struct GitCli {
    /// Directory to run in. `None` means the process's current directory.
    cwd: Option<PathBuf>,
    /// The instance roots git skips certificate checks for under `--insecure-skip-tls-verify`;
    /// empty verifies everything. See [`TrustedRoots`].
    trusted: TrustedRoots,
    /// Whether this runs in another repository than the one fjo was started for, whose variables
    /// are then not its own.
    elsewhere: bool,
    /// Whether git, and the ssh and askpass programs it runs, may ask for a password.
    silent: bool,
    /// How long a git whose output is read may take; `None` is for as long as it likes.
    limit: Option<Duration>,
    /// Whether the user has configured an ssh command of their own, asked of git at most once.
    custom_ssh: std::sync::OnceLock<bool>,
}

/// The git subcommands that may talk to a remote, and so may authenticate.
const NETWORK_COMMANDS: &[&str] =
    &["clone", "fetch", "ls-remote", "pull", "push", "remote", "submodule"];

/// The variables that point git at one repository, by which it goes before the directory it runs in.
///
/// A git hook and a `!` alias hand them to what they start. They are what `git rev-parse
/// --local-env-vars` lists, but for `GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT`: those are
/// settings of whoever runs git (`git -c user.name=…`), which git itself hands on to the
/// repositories of submodules.
const REPOSITORY_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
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

/// Settings under which captured output is what fjo parses, whatever the user's say.
///
/// fjo reads git's output everywhere: a branch name with a color code in it is another name, a
/// signature check printed by `log.showSignature` is no commit, and a status that hides the
/// untracked files lets them be deleted with their worktree. They go on the command line, which
/// also reaches the git that git itself runs, such as the `status` of `git worktree remove`. A
/// `-c` or an option of the command itself still wins over them.
///
/// Not here: what decides what git *does* (`merge.*`, `rerere.*`, `commit.gpgSign`), which is the
/// user's business, and `diff.external`, which no value turns off (`--no-ext-diff` does).
const READABLE: [&str; 15] = [
    // Each command's own setting wins over `color.ui`.
    "color.ui=false",
    "color.branch=false",
    "color.diff=false",
    "color.status=false",
    "color.advice=false",
    "color.push=false",
    "color.remote=false",
    "color.transport=false",
    "column.ui=never",
    "log.showSignature=false",
    "status.showUntrackedFiles=normal",
    // From a subdirectory, the files outside it would be left out.
    "diff.relative=false",
    "diff.ignoreSubmodules=none",
    "core.quotePath=false",
    "i18n.logOutputEncoding=UTF-8",
];

impl GitCli {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs in `dir` instead of the current directory.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Self {
        Self { cwd: Some(dir.into()), ..Self::default() }
    }

    /// For a directory that is not the checkout fjo was started in: git is not told of the
    /// repository that a hook or an alias named in the environment (`REPOSITORY_VARS`). It
    /// would act on that one instead.
    #[must_use]
    pub fn elsewhere(mut self, elsewhere: bool) -> Self {
        self.elsewhere = elsewhere;
        self
    }

    /// Run every command under `trusted`: each git process carries
    /// `-c http.<root>.sslVerify=false` for each root in it, and nothing else is relaxed. The
    /// setting lives on that one process's command line and is never written to a configuration
    /// file.
    pub fn with_trusted_roots(mut self, trusted: TrustedRoots) -> Self {
        self.trusted = trusted;
        self
    }

    /// Never let git ask for a password or a passphrase.
    ///
    /// git does not ask on stdin, which is closed to it here: it opens `/dev/tty`, or runs an
    /// askpass program, so a command that promised not to prompt would still hang on one. With
    /// this it fails instead. Credential helpers still run — fjo's own among them — since they
    /// answer without asking.
    pub fn without_prompts(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }

    /// Give up on a git that has said nothing for `limit`, for what only looks: a hung file
    /// system or a wrapper that waits would hold up the report on it. The first to hang is the
    /// last to be waited for.
    pub fn limited(mut self, limit: Option<Duration>) -> Self {
        self.limit = limit;
        self
    }

    /// Where this will run. `None` is the process's current directory.
    pub fn dir(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn command(&self, argv: &[OsString], io: GitIo) -> Command {
        #[cfg(not(test))]
        let mut cmd = Command::new("git");
        // The unit tests are often run by git, which then names the repository it is in.
        #[cfg(test)]
        let mut cmd = fjo_testenv::git();
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        self.leave_the_callers_repository(&mut cmd, argv);
        if io == GitIo::Capture {
            cmd.args(READABLE.iter().flat_map(|setting| ["-c", setting]));
        }
        cmd.args(self.trusted.git_args());
        cmd.args(argv)
            // Do not take index.lock for a read: it races with an editor's background
            // `git status` and can make an `fjo` invocation fail for no reason. Harmless on a
            // write, which takes the locks it actually needs explicitly.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .stdin(Stdio::null());
        if self.silent {
            self.silence(&mut cmd, argv);
        }
        cmd
    }

    fn leave_the_callers_repository(&self, cmd: &mut Command, argv: &[OsString]) {
        if self.elsewhere {
            for var in REPOSITORY_VARS {
                cmd.env_remove(var);
            }
        } else if argv.first().is_some_and(|sub| sub == "worktree") {
            // `worktree add` fills the new worktree with a git that is told of its directory, but
            // that still writes this index: the one of the checkout.
            cmd.env_remove("GIT_INDEX_FILE");
        }
    }

    fn silence(&self, cmd: &mut Command, argv: &[OsString]) {
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            // Set and empty: git then runs no askpass program at all. Unset, it would go on to
            // `core.askPass` and `SSH_ASKPASS`.
            .env("GIT_ASKPASS", "")
            // For ssh, which has a passphrase dialog of its own, and Git Credential Manager.
            .env_remove("SSH_ASKPASS")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never");
        // ssh asks on the terminal unless it is told not to. Only the plain `ssh` git would have
        // run is told: a command the user chose may be a wrapper, or not OpenSSH at all.
        let networked = argv.iter().any(|a| NETWORK_COMMANDS.iter().any(|n| a == n));
        if networked && !self.has_custom_ssh(argv) {
            cmd.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes");
        }
    }

    /// Whether git would run an ssh command the user chose: `GIT_SSH_COMMAND`, `GIT_SSH`, or
    /// `core.sshCommand` from the configuration or from this very command line.
    fn has_custom_ssh(&self, argv: &[OsString]) -> bool {
        let given = argv
            .iter()
            .any(|a| a.to_string_lossy().to_ascii_lowercase().contains("core.sshcommand"));
        given
            || *self.custom_ssh.get_or_init(|| {
                ["GIT_SSH_COMMAND", "GIT_SSH"].iter().any(|v| std::env::var_os(v).is_some())
                    || self.config_get("core.sshCommand").ok().flatten().is_some()
            })
    }
}

impl GitCtx for GitCli {
    fn redirects_off(&self) -> Option<RedirectsOff> {
        self.trusted.redirects_off()
    }

    fn instance_args(&self) -> Vec<String> {
        self.trusted.git_args()
    }

    /// Asked of the `git` on `PATH` once per process, and remembered: it is the same program
    /// for every checkout, and a dry run may build many contexts.
    fn git_version(&self) -> Option<super::GitVersion> {
        static VERSION: std::sync::OnceLock<Option<super::GitVersion>> = std::sync::OnceLock::new();
        *VERSION.get_or_init(|| {
            let out = self.try_run(&["version"]).ok()?;
            super::GitVersion::parse(&out.stdout)
        })
    }

    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        let mut cmd = self.command(argv, io);
        match io {
            GitIo::Capture => {
                // `LC_ALL=C` only here. Captured output is output we parse or match against —
                // `AgitRemedy::from_stderr` looks for "non-fast-forward", `is_clean()` looks at porcelain
                // status — and under a translated locale those matches silently stop working,
                // which is a bug nobody would ever report because it looks like the feature
                // simply does not exist. Inherited output goes straight to the user, so it
                // stays in the user's own language; see the other arm.
                cmd.env("LC_ALL", "C");
                let out = match self.limit {
                    Some(limit) => output_within(&mut cmd, limit)?,
                    None => cmd.output().map_err(spawn_error)?,
                };
                Ok(GitOutput {
                    ok: out.status.success(),
                    code: out.status.code(),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                })
            }
            GitIo::Inherit => {
                // Deliberately *not* `LC_ALL=C`: this is `clone` and `fetch`, whose progress
                // meter the user reads. Forcing the C locale would un-translate it for
                // everyone who set a locale, to no benefit — nothing parses it.
                let status = cmd
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .map_err(spawn_error)?;
                Ok(GitOutput {
                    ok: status.success(),
                    code: status.code(),
                    // Nothing was captured; git already printed it.
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        let out = self.try_run(&["rev-parse", "--git-dir"])?;
        let dir = out.stdout.trim();
        Ok(if out.ok && !dir.is_empty() { Some(PathBuf::from(dir)) } else { None })
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        let out = self.try_run(&["remote", "-v"])?;
        if !out.ok {
            return Ok(Vec::new());
        }
        Ok(parse_remote_v(&out.stdout))
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        let out = self.try_run(&["config", "--get", key])?;
        Ok(if out.ok { Some(out.stdout.trim().to_owned()) } else { None })
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        let out = self.try_run(&["config", "--get-regexp", pattern])?;
        if !out.ok {
            // Exit 1 simply means no key matched.
            return Ok(Vec::new());
        }
        Ok(out
            .stdout
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
            .collect())
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        let out = self.try_run(&["config", "--local", key, value])?;
        if !out.ok {
            return Err(super::failed(&["config", "--local", key, value], &out, None));
        }
        Ok(())
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        let out = self.try_run(&["config", "--local", "--unset-all", key])?;
        // git exits 5 for "the key did not exist", which is success for an idempotent unset.
        // Matching on the exit code rather than on empty stderr, because a *real* failure with
        // a quiet git would otherwise be swallowed.
        if !out.ok && out.code != Some(5) {
            return Err(super::failed(&["config", "--local", "--unset-all", key], &out, None));
        }
        Ok(())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        let out = self.try_run(&["branch", "--show-current"])?;
        let name = out.stdout.trim();
        Ok(if out.ok && !name.is_empty() { Some(name.to_owned()) } else { None })
    }
}

/// Whether a git was given up on: see [`GitCli::limited`].
static HUNG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a git this process ran did not finish within its limit, so that what it would have
/// said of the checkout is not known.
pub fn hung() -> bool {
    HUNG.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`Command::output`], with the process stopped after `limit`.
fn output_within(cmd: &mut Command, limit: Duration) -> Result<std::process::Output> {
    use std::io::Read;
    let gave_up = || {
        HUNG.store(true, std::sync::atomic::Ordering::Relaxed);
        let said = format!("git did not finish within {} s", limit.as_secs());
        Error::new(ErrorKind::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, said)))
    };
    if hung() {
        return Err(gave_up());
    }
    fn drain(pipe: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut read = Vec::new();
            let _ = pipe.map(|mut pipe| pipe.read_to_end(&mut read));
            let _ = tx.send(read);
        });
        rx
    }
    let mut child =
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(spawn_error)?;
    let until = std::time::Instant::now() + limit;
    let left = || until.saturating_duration_since(std::time::Instant::now());
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    // The pipes close when git is done, or when what it left running is.
    let read = stdout.recv_timeout(left()).and_then(|o| Ok((o, stderr.recv_timeout(left())?)));
    let Ok((stdout, stderr)) = read else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(gave_up());
    };
    Ok(std::process::Output { status: child.wait().map_err(spawn_error)?, stdout, stderr })
}

/// `git` itself could not be started. Distinguished from "git ran and refused", because the
/// remedy is completely different and a caller that conflates them prints the wrong one.
fn spawn_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        return usage(
            "`git` was not found on PATH; install git, or pass -R owner/name to skip repository \
             detection",
        );
    }
    Error::new(ErrorKind::Io(e))
}

/// Parses `git remote -v` output.
///
/// ```text
/// origin  https://git.example.org/o/r.git (fetch)
/// origin  ssh://git@git.example.org/o/r.git (push)
/// ```
///
/// The separator is a tab, but the URL may itself contain spaces (a local path remote), so
/// the trailing `(fetch)`/`(push)` marker is stripped from the end rather than split on.
pub(super) fn parse_remote_v(out: &str) -> Vec<Remote> {
    let mut by_name: BTreeMap<String, Remote> = BTreeMap::new();
    for line in out.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let mut rest = rest.trim_end();
        // Of a partial clone git says which objects it leaves out: `(fetch) [blob:none]`.
        if let Some((line, filter)) = rest.rsplit_once(" [")
            && filter.ends_with(']')
            && line.ends_with("(fetch)")
        {
            rest = line;
        }
        let (url, kind) = match rest.rsplit_once(' ') {
            Some((u, k)) => (u.trim(), k),
            None => (rest, ""),
        };
        let entry = by_name.entry(name.to_owned()).or_insert_with(|| Remote {
            name: name.to_owned(),
            fetch: None,
            push: Vec::new(),
        });
        match kind {
            "(fetch)" => entry.fetch = Some(url.to_owned()),
            // A line for each: git pushes to them all.
            "(push)" => entry.push.push(url.to_owned()),
            // No marker at all: treat it as both, so a future git format change degrades
            // into something usable rather than into "no remotes".
            _ => {
                let whole = rest.to_owned();
                entry.fetch.get_or_insert_with(|| whole.clone());
                if entry.push.is_empty() {
                    entry.push.push(whole);
                }
            }
        }
    }
    by_name.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::super::trust::GitTls;
    use super::*;
    use crate::config::Insecure;
    use crate::context::git::name::testing::{branch, rev};
    use crate::context::git::{Checkout, in_the_way};

    fn args_of(git: &GitCli) -> Vec<String> {
        git.command(&[OsString::from("fetch"), OsString::from("origin")], GitIo::Inherit)
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn insecure() -> GitTls {
        GitTls { insecure: Insecure::SkipVerification, ..GitTls::default() }
    }

    /// Bug this prevents: `--insecure-skip-tls-verify` reaching the API client but not the
    /// `git clone`/`fetch`/`push` the same command runs. The roots precede the subcommand, or
    /// git reads them as the subcommand's own options; with none, nothing is added.
    #[test]
    fn trusted_roots_reach_every_git_invocation_before_the_subcommand() {
        assert_eq!(args_of(&GitCli::new()), ["fetch", "origin"]);
        let roots =
            TrustedRoots::for_instance("https://git.example.org/forgejo/api/v1", insecure());
        assert_eq!(
            args_of(&GitCli::in_dir("/tmp").with_trusted_roots(roots)),
            [
                "-c",
                "http.https://git.example.org/forgejo/.sslVerify=false",
                "-c",
                "http.https://git.example.org/forgejo/.followRedirects=false",
                "fetch",
                "origin"
            ]
        );
    }

    /// Bug this prevents: `pr backport` run from a git alias picking in the user's own checkout,
    /// since `GIT_DIR` outranks the directory of the backport's worktree. In the checkout itself
    /// git keeps being told of it.
    #[test]
    fn another_directory_is_not_the_repository_the_environment_names() {
        let listed = GitCli::new().stdout_of(&["rev-parse", "--local-env-vars"]).unwrap();
        let settings = ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"];
        for var in listed.lines().filter(|var| !settings.contains(var)) {
            assert!(REPOSITORY_VARS.contains(&var), "git lists {var}");
        }
        // The tests' own `git` removes them already, so what the program removes is looked at, on a
        // command that is not run.
        let removed = |git: GitCli, sub: &str| {
            let mut cmd = Command::new("not-run");
            git.leave_the_callers_repository(&mut cmd, &[sub.into()]);
            let gone = cmd.get_envs().filter(|(_, value)| value.is_none());
            gone.map(|(name, _)| name.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        let there = GitCli::in_dir("/tmp").elsewhere(true);
        assert_eq!(removed(there, "status"), REPOSITORY_VARS);
        assert!(removed(GitCli::in_dir("/tmp"), "status").is_empty());
        assert_eq!(removed(GitCli::in_dir("/tmp"), "worktree"), ["GIT_INDEX_FILE"]);
    }

    /// `git` in `dir`, which must succeed.
    fn git_ok(dir: &Path, args: &[&str]) {
        let out = fjo_testenv::git()
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repository on `main` whose branch `other` tracks `local.toml` and `dir/f`, while the
    /// work tree holds an ignored `local.toml` and an ignored *file* named `dir`, where `other`
    /// needs a directory. Answers its root.
    fn ignored_in_the_way_of_other() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("sub")).expect("a subdirectory");
        std::fs::write(root.join("sub/keep.txt"), "k\n").expect("a tracked file");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "base"]);
        git_ok(root, &["checkout", "-q", "-b", "other"]);
        std::fs::create_dir(root.join("dir")).expect("dir/");
        std::fs::write(root.join("dir/f"), "theirs\n").expect("the target's dir/f");
        std::fs::write(root.join("local.toml"), "theirs\n").expect("the target's file");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "track local.toml and dir/f"]);
        git_ok(root, &["checkout", "-q", "main"]);
        std::fs::write(root.join(".git/info/exclude"), "local.toml\ndir\n").expect("ignore");
        std::fs::write(root.join("local.toml"), "mine\n").expect("the ignored file");
        std::fs::write(root.join("dir"), "mine\n").expect("a file where a directory goes");
        repo
    }

    /// Bug this prevents: git replacing ignored files a checkout or a fast-forward brings in,
    /// which a guard predicting it missed from a subdirectory, under `diff.relative`, or for a
    /// file where the target needs a directory. git itself refuses now, naming every one, from
    /// wherever fjo runs, and nothing is touched.
    #[test]
    fn git_refuses_to_overwrite_ignored_files_from_anywhere() {
        let repo = ignored_in_the_way_of_other();
        let root = repo.path();
        git_ok(root, &["config", "diff.relative", "true"]);
        for dir in [root.to_path_buf(), root.join("sub")] {
            let git = GitCli::in_dir(&dir);
            let e = git.checkout(&Checkout::Branch(branch("other"))).expect_err("in the way");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
            let e = git.merge_ff_only(&rev("other")).expect_err("in the way, not diverged");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
            let reset = Checkout::new_branch(branch("main")).from_point(rev("other")).forced(true);
            let e = git.checkout(&reset).expect_err("in the way");
            assert_eq!(in_the_way(&e).unwrap(), ["dir", "local.toml"], "from {dir:?}");
        }
        assert_eq!(std::fs::read_to_string(root.join("local.toml")).unwrap(), "mine\n");
        assert_eq!(std::fs::read_to_string(root.join("dir")).unwrap(), "mine\n");
        let git = GitCli::in_dir(root);
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("main"));
        // Moved aside, the same commands go through.
        std::fs::remove_file(root.join("local.toml")).expect("move it aside");
        std::fs::remove_file(root.join("dir")).expect("move it aside");
        assert!(git.merge_ff_only(&rev("other")).unwrap(), "a fast-forward");
    }

    /// Bug this prevents: a fast-forward git refused because it would remove untracked files
    /// (`f`, deleted from the index and kept on disk, which the target deletes) read as a
    /// divergence, so the caller could not name them. It is git's failure, naming them.
    #[test]
    fn a_fast_forward_that_would_remove_untracked_files_is_refused_naming_them() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "mine\n").expect("f");
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-q", "-m", "base"]);
        git_ok(root, &["checkout", "-q", "-b", "other"]);
        git_ok(root, &["rm", "-q", "f"]);
        git_ok(root, &["commit", "-q", "-m", "no f"]);
        git_ok(root, &["checkout", "-q", "main"]);
        git_ok(root, &["rm", "-q", "--cached", "f"]);
        let git = GitCli::in_dir(root);
        let e = git.merge_ff_only(&rev("other")).expect_err("f would be removed");
        assert_eq!(super::super::removed_in_the_way(&e).unwrap(), ["f"]);
        assert_eq!(std::fs::read_to_string(root.join("f")).unwrap(), "mine\n");
    }

    /// A repository on `main` with a branch `src` of two commits, `one` and `two`, each adding
    /// that file; committer identity set in the repository, so a pick needs nothing from the
    /// environment (CI has no global identity, and a pick git cannot commit stops elsewhere).
    fn two_to_pick() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        git_ok(root, &["config", "user.name", "t"]);
        git_ok(root, &["config", "user.email", "t@example.org"]);
        std::fs::write(root.join("a"), "a\n").expect("a");
        git_ok(root, &["add", "a"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        git_ok(root, &["checkout", "-q", "-b", "src"]);
        for name in ["one", "two"] {
            std::fs::write(root.join(name), "x\n").expect("a file");
            git_ok(root, &["add", name]);
            git_ok(root, &["commit", "-q", "-m", name]);
        }
        git_ok(root, &["checkout", "-q", "main"]);
        repo
    }

    /// A cherry-pick sequence is in progress however it stopped, whatever state files this git
    /// leaves for it: before a commit began (an untracked file in the way, where git keeps only
    /// the sequence), and on a commit (a conflict, where it keeps the commit being picked too).
    /// Either way `cherry-pick --abort` ends it.
    #[test]
    fn a_stopped_cherry_pick_sequence_is_in_progress_however_it_stopped() {
        // Stopped on an untracked file in the way of `two`.
        let repo = two_to_pick();
        let root = repo.path();
        std::fs::write(root.join("two"), "mine\n").expect("untracked, in the way");
        let git = GitCli::in_dir(root);
        assert!(!git.cherry_pick_in_progress().unwrap());
        let picked = git.try_run(&["cherry-pick", "src~1", "src"]).unwrap();
        assert!(!picked.ok, "stopped on two");
        assert!(git.cherry_pick_in_progress().unwrap(), "the sequence is in progress");
        assert!(git.run(&["cherry-pick", "--abort"]).is_ok());
        assert!(!git.cherry_pick_in_progress().unwrap());

        // Stopped on a conflict in `two`.
        let repo = two_to_pick();
        let root = repo.path();
        std::fs::write(root.join("two"), "mine\n").expect("a clashing file");
        git_ok(root, &["add", "two"]);
        git_ok(root, &["commit", "-q", "-m", "mine"]);
        let git = GitCli::in_dir(root);
        let picked = git.try_run(&["cherry-pick", "src~1", "src"]).unwrap();
        assert!(!picked.ok, "stopped on two");
        assert!(git.cherry_pick_in_progress().unwrap(), "the conflicted pick is in progress");
        assert!(git.run(&["cherry-pick", "--abort"]).is_ok());
        assert!(!git.cherry_pick_in_progress().unwrap());
    }

    /// Bug this prevents: `repo sync -f` in a fork clone moving `main` with `checkout -B main
    /// upstream/main`, which rewrites `main`'s upstream to the parent, so the next `git push`
    /// went there. `--no-track` leaves `branch.main.remote` and `.merge` as they were.
    #[test]
    fn a_no_track_reset_keeps_the_branch_upstream() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a"), "a\n").expect("a");
        git_ok(root, &["add", "a"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        git_ok(root, &["update-ref", "refs/remotes/upstream/main", "HEAD"]);
        git_ok(root, &["config", "remote.upstream.url", "https://example.org/parent.git"]);
        git_ok(root, &["config", "remote.upstream.fetch", "+refs/heads/*:refs/remotes/upstream/*"]);
        git_ok(root, &["config", "branch.main.remote", "origin"]);
        git_ok(root, &["config", "branch.main.merge", "refs/heads/main"]);
        let git = GitCli::in_dir(root);
        let reset =
            Checkout::new_branch(branch("main")).from_point(rev("upstream/main")).forced(true);
        git.checkout(&reset.clone().no_track()).expect("the reset");
        assert_eq!(git.config_get("branch.main.remote").unwrap().as_deref(), Some("origin"));
        assert_eq!(
            git.config_get("branch.main.merge").unwrap().as_deref(),
            Some("refs/heads/main")
        );
        // Without it, git rewrites the upstream: the bug.
        git.checkout(&reset).expect("the reset");
        assert_eq!(git.config_get("branch.main.remote").unwrap().as_deref(), Some("upstream"));
    }

    /// A branch a rebase is stopped on in another worktree has a detached `HEAD` there, so it
    /// is checked out nowhere by `worktree list`, and yet git refuses to move or delete it:
    /// `branch_in_use` finds it as git's own check does (the rebase's `head-name`, or the
    /// branch a bisect started from), naming that worktree.
    #[test]
    fn a_branch_a_rebase_is_stopped_on_elsewhere_is_in_use() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        std::fs::create_dir(&root).unwrap();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        git_ok(&root, &["config", "user.name", "t"]);
        git_ok(&root, &["config", "user.email", "t@example.org"]);
        std::fs::write(root.join("a"), "a\n").unwrap();
        git_ok(&root, &["add", "a"]);
        git_ok(&root, &["commit", "-q", "-m", "a"]);
        git_ok(&root, &["branch", "topic"]);
        std::fs::write(root.join("a"), "main\n").unwrap();
        git_ok(&root, &["commit", "-q", "-am", "main"]);
        let other = repo.path().join("other");
        git_ok(&root, &["worktree", "add", "-q", other.to_str().unwrap(), "topic"]);
        std::fs::write(other.join("a"), "topic\n").unwrap();
        git_ok(&other, &["commit", "-q", "-am", "topic"]);
        let rebase = fjo_testenv::git()
            .current_dir(&other)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org", "rebase", "main"])
            .output()
            .unwrap();
        assert!(!rebase.status.success(), "stopped on the conflict");
        let git = GitCli::in_dir(&root);
        let at = git.branch_in_use("topic").unwrap().map(|p| p.canonicalize().unwrap());
        assert_eq!(at, Some(other.canonicalize().unwrap()));
        assert_eq!(
            git.branch_in_use("main").unwrap().map(|p| p.canonicalize().unwrap()),
            Some(root.canonicalize().unwrap())
        );
        assert_eq!(git.branch_in_use("nothing").unwrap(), None);
        // `--update-refs` moves other branches too, and git keeps the list of them there.
        let dir = git.stdout_of(&[
            "-C",
            at.unwrap().to_str().unwrap(),
            "rev-parse",
            "--absolute-git-dir",
        ]);
        let list = Path::new(dir.unwrap().trim_end()).join("rebase-merge/update-refs");
        std::fs::write(list, "refs/heads/stacked\n0000\n0000\n").unwrap();
        assert!(git.branch_in_use("stacked").unwrap().is_some());
    }

    /// A checkout names a revision, never a path: `docs`, with no branch of that name but a
    /// directory, is refused rather than read as a pathspec that would replace the edits in it.
    #[test]
    fn a_checkout_of_a_name_that_is_only_a_path_is_refused() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        git_ok(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/x"), "original\n").unwrap();
        git_ok(root, &["add", "docs/x"]);
        git_ok(root, &["commit", "-q", "-m", "a"]);
        std::fs::write(root.join("docs/x"), "my edit\n").unwrap();
        let git = GitCli::in_dir(root);
        assert!(git.checkout(&Checkout::Branch(branch("docs"))).is_err(), "no branch docs");
        assert!(git.checkout(&Checkout::Detach(rev("docs"))).is_err());
        assert_eq!(std::fs::read_to_string(root.join("docs/x")).unwrap(), "my edit\n");
    }

    /// A ref moved only from where it was read: `update_ref` refuses one that has moved since
    /// (or, with no old id, one that exists), and `ref_id` reads where one is.
    #[test]
    fn update_ref_is_a_compare_and_swap() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().to_path_buf();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git_ok(&root, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let git = GitCli::in_dir(&root);
        let b = git.ref_id("refs/heads/main").unwrap().expect("main is somewhere");
        let a = git.stdout_of(&["rev-parse", "HEAD~1"]).unwrap();
        assert_eq!(git.ref_id("refs/heads/x").unwrap(), None);
        git.update_ref("refs/heads/x", &format!("{a}^{{commit}}"), None).expect("x is new");
        assert!(git.update_ref("refs/heads/x", &b, None).is_err(), "x exists now");
        assert!(git.update_ref("refs/heads/x", &b, Some(&b)).is_err(), "x is not at b");
        git.update_ref("refs/heads/x", &b, Some(&a)).expect("x is at a");
        assert_eq!(git.ref_id("refs/heads/x").unwrap().as_deref(), Some(b.as_str()));
    }

    /// What fjo reads of a repository, in the words of git: every read of [`GitCtx`], and of the
    /// commands that others run, those whose answer a setting can change.
    fn all_that_is_read(git: &GitCli) -> Vec<String> {
        let raw = |args: &[&str]| format!("{args:?}: {:?}", git.stdout_of(args).unwrap());
        vec![
            format!("{:?}", git.current_branch().unwrap()),
            format!("{:?}", git.remotes().unwrap()),
            format!("{:?}", git.local_branches().unwrap()),
            format!("{:?}", git.porcelain_status().unwrap()),
            format!("{:?}", git.tracked_clean().unwrap()),
            format!("{:?}", git.commit_records("HEAD~1..HEAD").unwrap()),
            format!("{:?}", git.show_prefix().unwrap()),
            format!("{:?}", git.branch_in_use("other").unwrap()),
            format!("{:?}", git.operation().unwrap()),
            format!(
                "{:?}",
                git.checkout(&Checkout::Branch(branch("moves"))).map_err(|e| in_the_way(&e))
            ),
            raw(&["log", "--format=%H %h %s", "HEAD", "--"]),
            raw(&["show", "--format=", "--name-only", "HEAD", "--"]),
            raw(&["diff", "--name-only"]),
            raw(&["rev-list", "--format=%an <%ae> %at%n%s", "HEAD", "--"]),
            raw(&["worktree", "list", "--porcelain"]),
            raw(&["ls-files", "--others", "--exclude-standard"]),
            raw(&["branch", "--list"]),
        ]
    }

    /// Bug this prevents: what fjo reads of a repository changed by how its user has git print:
    /// a signature check taken for commits, colors in names, untracked files that are not shown and
    /// so are lost, the files outside a subdirectory left out.
    #[test]
    fn the_users_settings_do_not_change_what_is_read() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("here");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        git_ok(&root, &["remote", "add", "origin", "https://git.example.org/o/r.git"]);
        for (file, text) in [("na\u{ef}ve", "a\n"), ("sub/in", "a\n")] {
            std::fs::write(root.join(file), text).unwrap();
        }
        git_ok(&root, &["add", "."]);
        git_ok(&root, &["commit", "-q", "-m", "first"]);
        git_ok(&root, &["worktree", "add", "-q", "-b", "other", "../other"]);
        git_ok(&root, &["checkout", "-q", "-b", "moves"]);
        std::fs::write(root.join("untracked\u{e9}"), "theirs\n").unwrap();
        git_ok(&root, &["add", "."]);
        git_ok(&root, &["commit", "-q", "-m", "brings a file"]);
        git_ok(&root, &["checkout", "-q", "main"]);
        // Signed, by nobody: whatever checks it has something to say.
        std::fs::write(root.join("na\u{ef}ve"), "b\n").unwrap();
        git_ok(&root, &["commit", "-q", "-a", "-m", "d\u{e9}j\u{e0} vu"]);
        let git = GitCli::in_dir(&root);
        let commit = git.stdout_of(&["cat-file", "commit", "HEAD"]).unwrap();
        let signature =
            "gpgsig -----BEGIN PGP SIGNATURE-----\n x\n -----END PGP SIGNATURE-----\n\n";
        let signed = repo.path().join("signed");
        std::fs::write(&signed, commit.replacen("\n\n", &format!("\n{signature}"), 1)).unwrap();
        let id = git
            .stdout_of(&["hash-object", "-t", "commit", "-w", signed.to_str().unwrap()])
            .unwrap();
        git_ok(&root, &["update-ref", "refs/heads/main", &id]);
        std::fs::write(root.join("na\u{ef}ve"), "c\n").unwrap();
        std::fs::write(root.join("untracked\u{e9}"), "mine\n").unwrap();

        let from = [GitCli::in_dir(&root), GitCli::in_dir(root.join("sub"))];
        let plain = from.each_ref().map(all_that_is_read);
        for (key, value) in fjo_testenv::HOSTILE {
            git_ok(&root, &["config", key, value]);
        }
        // They do change what git says to anybody else.
        let said = |args: &[&str]| {
            let out = fjo_testenv::git().current_dir(&root).args(args).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        assert!(said(&["log", "-1", "--format=%s"]).lines().count() > 1);
        assert!(!said(&["status", "--porcelain"]).contains("untracked"));
        assert!(said(&["branch"]).contains('\u{1b}'));
        for (git, plain) in from.iter().zip(&plain) {
            assert_eq!(&all_that_is_read(git), plain);
        }
        // git asks its own `status`, which hides them from it as well.
        std::fs::write(repo.path().join("other/notes"), "mine\n").unwrap();
        assert!(!git.try_run(&["worktree", "remove", "../other"]).unwrap().ok);
        assert!(repo.path().join("other/notes").exists());
    }

    /// Bug this prevents: of several push URLs only the last one known, or the filter of a partial
    /// clone read as part of the URL.
    #[test]
    fn every_push_url_and_no_filter_is_read() {
        let repo = tempfile::tempdir().expect("a scratch directory");
        let git = GitCli::in_dir(repo.path());
        git_ok(repo.path(), &["init", "-q"]);
        let (a, b) = ("https://git.example.org/o/r.git", "https://mirror.example.org/r.git");
        git_ok(repo.path(), &["remote", "add", "origin", a]);
        for url in [a, b] {
            git_ok(repo.path(), &["config", "--add", "remote.origin.pushurl", url]);
        }
        git_ok(repo.path(), &["config", "remote.origin.promisor", "true"]);
        git_ok(repo.path(), &["config", "remote.origin.partialclonefilter", "blob:none"]);
        assert!(git.stdout_of(&["remote", "-v"]).unwrap().contains("(fetch) [blob:none]"));
        let origin =
            Remote { name: "origin".into(), fetch: Some(a.into()), push: vec![a.into(), b.into()] };
        assert_eq!(git.remotes().unwrap(), [origin]);
    }

    #[test]
    fn parses_remote_v_with_split_urls() {
        // The triangular-workflow case: pushurl differs from the fetch URL, and reading the
        // wrong one sends a PR to the wrong repository.
        let out = "origin\thttps://git.example.org/me/fork.git (fetch)\n\
                   origin\tssh://git@git.example.org/me/fork.git (push)\n\
                   upstream\thttps://git.example.org/them/proj.git (fetch)\n\
                   upstream\thttps://git.example.org/them/proj.git (push)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].name, "origin");
        assert_eq!(remotes[0].fetch.as_deref(), Some("https://git.example.org/me/fork.git"));
        assert_eq!(remotes[0].push, ["ssh://git@git.example.org/me/fork.git"]);
        // Fetch is tried first.
        assert_eq!(
            remotes[0].urls().collect::<Vec<_>>(),
            ["https://git.example.org/me/fork.git", "ssh://git@git.example.org/me/fork.git"]
        );
    }

    #[test]
    fn remote_url_containing_a_space_survives() {
        // A local-path remote can contain spaces; splitting on whitespace truncates it.
        let out = "local\t/home/me/my repos/x.git (fetch)\n";
        let remotes = parse_remote_v(out);
        assert_eq!(remotes[0].fetch.as_deref(), Some("/home/me/my repos/x.git"));
    }

    /// Bug this prevents: `clone` and `fetch` fail on a refused redirect with nothing captured, so
    /// a hint that looked for git's words would never be shown.
    #[test]
    fn a_failed_remote_command_records_that_checks_were_off() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let why = |git: &GitCli, args: &[&str]| match git.run(args).expect_err("fails").kind() {
            ErrorKind::GitFailed { redirects_off, .. } => *redirects_off,
            other => panic!("expected GitFailed, got {other:?}"),
        };
        let on = GitCli::in_dir(dir.path())
            .with_trusted_roots(TrustedRoots::for_instance("https://git.example.org", insecure()));
        assert_eq!(why(&on, &["ls-remote", "./missing"]), Some(RedirectsOff::Unverified));
        assert_eq!(why(&on, &["rev-parse", "missing"]), None, "no remote involved");
        assert_eq!(why(&GitCli::in_dir(dir.path()), &["ls-remote", "./missing"]), None);
    }

    /// What a git child process would see: `alias.x='!env'` prints the environment git itself was
    /// given and passes on to ssh, askpass and the credential helpers.
    #[cfg(unix)]
    fn environment(git: &GitCli, extra: &[&str]) -> BTreeMap<String, String> {
        let mut argv = vec!["-c", "alias.show-env=!env"];
        argv.extend(extra);
        // A word the network check looks for, as an unused positional of the alias's `env`.
        argv.extend(["show-env", "-u", "push"]);
        let out = git.try_run(&argv).unwrap();
        assert!(out.ok, "{}", out.stderr);
        out.stdout
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    /// Bug this prevents: `fjo repo clone --no-input` hanging on git's own `Username for
    /// 'https://…':`, which git asks on /dev/tty however closed its stdin is.
    #[cfg(unix)]
    #[test]
    fn without_prompts_git_and_what_it_runs_are_told_not_to_ask() {
        let dir = tempfile::tempdir().unwrap();
        let silent = || GitCli::in_dir(dir.path()).without_prompts(true);
        let env = environment(&silent(), &[]);
        assert_eq!(env.get("GIT_TERMINAL_PROMPT").map(String::as_str), Some("0"));
        assert_eq!(env.get("GIT_ASKPASS").map(String::as_str), Some(""), "set, and empty");
        assert_eq!(env.get("SSH_ASKPASS"), None);
        assert_eq!(env.get("SSH_ASKPASS_REQUIRE").map(String::as_str), Some("never"));

        let asks = environment(&GitCli::in_dir(dir.path()), &[]);
        assert_eq!(
            asks.get("GIT_TERMINAL_PROMPT"),
            std::env::var("GIT_TERMINAL_PROMPT").ok().as_ref()
        );

        // The user's own ssh command is left alone, wherever it is set.
        let own = ["-c", "core.sshCommand=my-ssh"];
        let batch = Some("ssh -oBatchMode=yes".to_owned());
        assert_ne!(environment(&silent(), &own).get("GIT_SSH_COMMAND").cloned(), batch);
        assert!(silent().try_run(&["init", "-q"]).unwrap().ok);
        silent().config_set_local("core.sshCommand", "my-ssh").unwrap();
        assert_ne!(environment(&silent(), &[]).get("GIT_SSH_COMMAND").cloned(), batch);
        silent().config_unset_local("core.sshCommand").unwrap();
        // Only when this process has neither variable is the plain `ssh` git's choice.
        if std::env::var_os("GIT_SSH_COMMAND").is_none()
            && std::env::var_os("GIT_SSH").is_none()
            && silent().config_get("core.sshCommand").unwrap().is_none()
        {
            assert_eq!(environment(&silent(), &[]).get("GIT_SSH_COMMAND").cloned(), batch);
        }
    }

    /// Silencing the prompts must not silence the credential helper `auth setup-git` installs:
    /// git still runs it and sends what it answers, and without one it fails instead of asking.
    #[cfg(unix)]
    #[test]
    fn without_prompts_a_credential_helper_still_answers() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/o/r.git", server.local_addr().unwrap());
        // Asks for a password until it gets one, then says there is no such repository.
        let answers = std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let authorized = request.to_lowercase().contains("authorization: basic");
                let reply = if authorized {
                    "HTTP/1.1 404 Not Found\r\n"
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\n"
                };
                let _ = write!(stream, "{reply}Content-Length: 0\r\nConnection: close\r\n\r\n");
                if authorized {
                    return request;
                }
            }
            String::new()
        });
        // Not the checkout the tests are run from, whose configuration and remotes git would read.
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::in_dir(dir.path()).without_prompts(true);
        let no_helper = git.try_run(&["-c", "credential.helper=", "ls-remote", &url]).unwrap();
        assert!(!no_helper.ok);
        assert!(no_helper.stderr.contains("terminal prompts disabled"), "{}", no_helper.stderr);

        let helper = "credential.helper=!f() { echo username=u; echo password=p; }; f";
        let out =
            git.try_run(&["-c", "credential.helper=", "-c", helper, "ls-remote", &url]).unwrap();
        assert!(!out.ok, "the server says 404 in the end");
        // `u:p` in base64.
        assert!(answers.join().unwrap().contains("Basic dTpw"), "{}", out.stderr);
    }
}
