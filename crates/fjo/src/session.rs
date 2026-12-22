//! The modes one invocation runs under, set once before the command starts.
//!
//! `--dry-run` and `--no-input` change what happens deep inside shared helpers — whether a
//! confirmation is asked, whether a prompt may appear, which transport a client is built on,
//! and what `exit` prints at the end. Threading [`GlobalOpts`] down to every one of those would
//! touch forty files and still leave a helper that forgot to ask. So `main` calls [`begin`] once
//! and the helpers ask this module.
//!
//! # Thread-local, on purpose
//!
//! Every command runs on the main thread: [`crate::runtime::block_on`] builds a current-thread
//! runtime, so the futures a command joins are polled where it started. A thread-local is
//! therefore exactly as global as the process for the binary, and it keeps parallel unit tests —
//! each on its own test thread — from seeing each other's dry runs.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use forgejo_core::config::ColorPref;
use forgejo_core::dry_run::DryRunLog;

use crate::global::GlobalOpts;
use crate::output::Dest;

thread_local! {
    static CURRENT: RefCell<Session> = RefCell::new(Session::default());
}

#[derive(Debug, Clone, Default)]
struct Session {
    dry_run: Option<DryRun>,
    no_input: bool,
    /// `prompt = "disabled"` for the host this command talks to. See [`adopt_host_prompt`].
    host_prompt_disabled: bool,
    /// `--cwd`: the directory git runs in, and the base a checkout path is relative to.
    work_dir: Option<PathBuf>,
    /// `--output`'s file, as given.
    output: Option<PathBuf>,
    /// Whether the command itself has written to `--output`'s file. See [`note_opened`].
    output_written: bool,
    /// Whether the command has sent a write. See [`note_write`].
    wrote: bool,
    /// What a terminal may be sent. See [`Escapes`].
    color: Option<bool>,
    links: bool,
    escapes_allowed: bool,
    /// The saved name of the host the command ran against. See [`ran_against`].
    instance: Option<forgejo_core::config::HostFlag>,
    /// Set by [`begin_inspect`]: this process only looks. See there.
    inspect: Option<Arc<DryRunLog>>,
    /// See [`give_git_until`].
    git_until: Option<Instant>,
}

/// Which escape sequences in the output are fjo's own, and so may reach a terminal. Everything
/// else is shown rather than sent; see [`crate::output::escape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Escapes {
    /// Colour codes: colour is on.
    pub color: bool,
    /// Links: fjo has written one.
    pub links: bool,
}

/// An active dry run: where its withheld writes go, and how they are reported.
#[derive(Debug, Clone)]
pub struct DryRun {
    log: Arc<DryRunLog>,
    report: Report,
    /// Whether the leaf can write. A dry run of one that cannot changes nothing about how it
    /// runs: it prompts, and opens an editor, as usual.
    effect: crate::global::Effect,
    /// `--output`, which the report honours like any other output.
    dest: Dest,
}

/// How a dry run's report is written, decided once by [`GlobalOpts::validate`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Report {
    /// One `Dry run: would …` block per withheld write.
    #[default]
    Text,
    /// `{"dry_run":true,"requests":[…]}`, through `--jq` when one was given. Chosen by `--json`
    /// or `--jq`: a script that asked for JSON from the command gets JSON from its dry run.
    Json { jq: Option<String> },
}

impl DryRun {
    /// The log every transport and git wrapper in this invocation writes into.
    pub fn log(&self) -> Arc<DryRunLog> {
        Arc::clone(&self.log)
    }

    pub fn report(&self) -> &Report {
        &self.report
    }

    /// Where the report goes: `--output`'s file, or stdout.
    pub fn dest(&self) -> &Dest {
        &self.dest
    }
}

/// Install the modes `globals` asks for, replacing whatever this thread had before.
pub fn begin(globals: &GlobalOpts) {
    let dry_run = globals.dry_run.then(|| DryRun {
        log: DryRunLog::new(),
        report: globals.report.clone(),
        effect: globals.effect,
        dest: crate::output::dest_for(globals.output.as_deref()),
    });
    forgejo_core::error::render::act_as(globals.identity());
    let work_dir = globals.cwd.as_ref().map(|d| d.path().to_path_buf());
    forgejo_core::error::render::work_in(work_dir.clone());
    CURRENT.with(|s| {
        *s.borrow_mut() = Session {
            dry_run,
            no_input: globals.no_input,
            host_prompt_disabled: false,
            work_dir,
            output: globals.output.clone(),
            output_written: false,
            wrote: false,
            color: match globals.color {
                Some(ColorPref::Always) => Some(true),
                Some(ColorPref::Never) => Some(false),
                Some(ColorPref::Auto) | None => None,
            },
            links: false,
            escapes_allowed: false,
            instance: None,
            inspect: None,
            git_until: None,
        }
    });
}

/// Whether colour was asked for or refused, by `--color` or, once it has been read, by the
/// configuration. `None` leaves it to the environment and the terminal.
pub fn color() -> Option<bool> {
    CURRENT.with(|s| s.borrow().color)
}

/// Record what the configuration and `--color` came to. See [`color`].
pub fn set_color(color: Option<bool>) {
    CURRENT.with(|s| s.borrow_mut().color = color);
}

/// Record that fjo has written a link of its own.
pub fn note_link() {
    CURRENT.with(|s| s.borrow_mut().links = true);
}

/// `--allow-escape-sequences`: from here on, output reaches the terminal as it is.
pub fn allow_escapes() {
    CURRENT.with(|s| s.borrow_mut().escapes_allowed = true);
}

/// Whether [`allow_escapes`] was called.
pub fn escapes_allowed() -> bool {
    CURRENT.with(|s| s.borrow().escapes_allowed)
}

/// Which escape sequences may reach a terminal now.
pub fn escapes() -> Escapes {
    let (color, links) = CURRENT.with(|s| (s.borrow().color, s.borrow().links));
    Escapes { color: color.unwrap_or_else(|| crate::output::Term::detect().color), links }
}

/// Where this invocation's output goes: `--output`'s file, or stdout.
pub fn dest() -> Dest {
    CURRENT.with(|s| crate::output::dest_for(s.borrow().output.as_deref()))
}

/// Make this invocation one that only looks: `fjo doctor`, and the shell completion engine.
///
/// Every client and git context built from now on withholds whatever would write, as a dry run
/// does, into a log nobody prints (a `--dry-run` already in force keeps its own log, which is
/// printed as usual), and nothing may be asked ([`inspecting`] is what
/// `support::interact::refusal` reads). The runtime these build, `Runtime::inspect`, adds the
/// rest: no token refresh, nothing saved, no warning printed.
pub fn begin_inspect() {
    CURRENT.with(|s| s.borrow_mut().inspect = Some(DryRunLog::new()));
}

/// Whether [`begin_inspect`] made this an invocation that only looks.
pub fn inspecting() -> bool {
    CURRENT.with(|s| s.borrow().inspect.is_some())
}

/// Every git this thread runs from here on is stopped at `until`: a TAB has one end for all it
/// looks up.
pub fn give_git_until(until: Instant) {
    CURRENT.with(|s| s.borrow_mut().git_until = Some(until));
}

/// How long a git run now may take: until [`give_git_until`]'s end, five seconds for anything
/// else that only looks, and as long as it likes for a command.
pub fn git_limit() -> Option<Duration> {
    let until = CURRENT.with(|s| s.borrow().git_until);
    until
        .map(|until| until.saturating_duration_since(Instant::now()))
        .or_else(|| inspecting().then_some(Duration::from_secs(5)))
}

/// The log every write is withheld into, when writes are withheld at all: a dry run's, or the
/// silent one [`begin_inspect`] installed. What every client and git context is built with.
pub fn withholding_log() -> Option<Arc<DryRunLog>> {
    CURRENT.with(|s| {
        let s = s.borrow();
        s.dry_run.as_ref().map(DryRun::log).or_else(|| s.inspect.clone())
    })
}

/// Record that the command opened `path` for writing. Only `--output`'s own file is
/// remembered, so the dry-run report knows to append to what the command wrote there rather than
/// replace it; every other file (a downloaded asset, say) is nobody's concern here.
pub fn note_opened(path: &Path) {
    CURRENT.with(|s| {
        let mut s = s.borrow_mut();
        if s.output.as_deref() == Some(path) {
            s.output_written = true;
        }
    });
}

/// Record that the command has sent a write, so that what ends it later can say that something
/// may have changed. The clients call it ([`crate::runtime::client_builder`]).
pub fn note_write() {
    CURRENT.with(|s| s.borrow_mut().wrote = true);
}

/// Whether the command has sent a write.
pub fn wrote() -> bool {
    CURRENT.with(|s| s.borrow().wrote)
}

/// Record that the command runs against `host`, as saved, so the failure it ends in names it
/// wherever a remedy names a repository with `-R` ([`instance`]).
pub fn ran_against(host: &forgejo_core::config::HostKey) {
    CURRENT.with(|s| s.borrow_mut().instance = Some(host.into()));
}

/// The saved name of the host this invocation runs against, once [`ran_against`] has said.
pub fn instance() -> Option<forgejo_core::config::HostFlag> {
    CURRENT.with(|s| s.borrow().instance.clone())
}

/// Whether the command has written to `--output`'s file in this invocation.
pub fn output_written() -> bool {
    CURRENT.with(|s| s.borrow().output_written)
}

/// Whether stdout belongs to the dry run's JSON report alone: a dry run of a write with `--json`
/// or `--jq`. The command's own output then goes to stderr ([`crate::output::stdout`] and
/// [`crate::output::open_dest`] route it), and nothing pages.
pub fn report_owns_stdout() -> bool {
    CURRENT.with(|s| {
        s.borrow().dry_run.as_ref().is_some_and(|d| matches!(d.report, Report::Json { .. }))
    })
}

/// Whether `path` is `--output`'s file and the JSON report owns it, as it owns stdout without
/// one ([`report_owns_stdout`]).
pub fn report_owns_output(path: &Path) -> bool {
    report_owns_stdout() && CURRENT.with(|s| s.borrow().output.as_deref() == Some(path))
}

/// Whether this is a dry run of a leaf that can write: the run in which nothing may be asked —
/// no prompt, no editor — because the command is previewed exactly as it was typed, and a
/// confirmation is answered yes, since nothing it guards will be sent. A dry run of a read is
/// just the read.
pub fn previews_writes() -> bool {
    CURRENT.with(|s| {
        s.borrow().dry_run.as_ref().is_some_and(|d| d.effect == crate::global::Effect::MayWrite)
    })
}

/// The active dry run, if this invocation is one.
pub fn dry_run() -> Option<DryRun> {
    CURRENT.with(|s| s.borrow().dry_run.clone())
}

/// A path naming a checkout, already resolved against `--cwd`.
///
/// Only [`checkout_path`] makes one, so a path cannot be resolved twice: a function that wants a
/// checkout's location takes this type, and a raw `Path` does not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath(PathBuf);

impl ResolvedPath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

/// Where a path naming a checkout — a clone's directory, a worktree, `--source` — really is.
///
/// git runs in `--cwd`, so a relative path it is given or hands back is relative to `--cwd`,
/// not to the shell. Every path that reaches [`crate::runtime::Runtime::git_in`] goes through
/// here, once. `None` is the work directory itself: `--cwd`, or `None` for the current directory.
pub fn checkout_path(path: Option<&Path>) -> Option<ResolvedPath> {
    let base = CURRENT.with(|s| s.borrow().work_dir.clone());
    let resolved = match (path, base) {
        (Some(p), Some(base)) if p.is_relative() => Some(base.join(p)),
        (Some(p), _) => Some(p.to_path_buf()),
        (None, base) => base,
    };
    resolved.map(ResolvedPath)
}

/// `--no-input` was given. Prefer `cmd::support::interact::prompting`, which also accounts for
/// a dry run, the environment, the configuration and the terminal.
pub fn no_input() -> bool {
    CURRENT.with(|s| s.borrow().no_input)
}

/// Record whether the configuration for the host this command talks to says
/// `prompt = "disabled"`, once that host is known ([`crate::runtime::Runtime::new`]).
///
/// From then on every question helper honours it, including the ones handed nothing but a
/// terminal description: a per-host setting that only the callers holding a `Config` respected
/// was a setting half the commands ignored.
pub fn adopt_host_prompt(prompt: forgejo_core::config::Prompt) {
    use forgejo_core::config::Prompt;
    let disabled = match prompt {
        Prompt::Enabled => false,
        Prompt::Disabled => true,
    };
    CURRENT.with(|s| s.borrow_mut().host_prompt_disabled = disabled);
}

/// Whether [`adopt_host_prompt`] recorded `prompt = "disabled"` for this command's host.
pub fn host_prompt_disabled() -> bool {
    CURRENT.with(|s| s.borrow().host_prompt_disabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: every file opened after the first being appended to — so `release
    /// download --clobber` corrupted every asset after the first. Only `--output` is tracked.
    #[test]
    fn only_the_output_file_is_remembered() {
        let out = PathBuf::from("/tmp/report.txt");
        begin(&GlobalOpts { output: Some(out.clone()), ..GlobalOpts::default() });
        note_opened(Path::new("/tmp/asset-1.tar.gz"));
        assert!(!output_written(), "another file is not --output");
        note_opened(&out);
        assert!(output_written());
        begin(&GlobalOpts { output: Some(out), ..GlobalOpts::default() });
        assert!(!output_written(), "a new invocation starts over");
    }

    #[test]
    fn begin_installs_and_replaces_the_modes() {
        begin(&GlobalOpts { dry_run: true, no_input: true, ..GlobalOpts::default() });
        let dr = dry_run().expect("a dry run");
        assert_eq!(dr.report(), &Report::Text);
        assert!(no_input());

        begin(&GlobalOpts {
            dry_run: true,
            report: Report::Json { jq: Some(".requests".into()) },
            ..GlobalOpts::default()
        });
        assert_eq!(
            dry_run().map(|d| d.report().clone()),
            Some(Report::Json { jq: Some(".requests".into()) })
        );
        assert!(!no_input());

        begin(&GlobalOpts::default());
        assert!(dry_run().is_none());
    }

    /// Bug this prevents: `fjo --cwd ../other repo clone o/r dir` cloning into `../other/dir`
    /// (git runs in --cwd) and then configuring `./dir`, which does not exist.
    #[test]
    fn a_checkout_path_is_relative_to_cwd() {
        let base = std::env::temp_dir();
        let cwd = base.to_string_lossy().parse().ok();
        begin(&GlobalOpts { cwd, ..GlobalOpts::default() });
        let at = |p: Option<&str>| checkout_path(p.map(Path::new)).map(ResolvedPath::into_path_buf);
        // `--cwd` is made absolute, not canonical; compared like with like.
        let base = std::path::absolute(&base).unwrap();
        assert_eq!(at(Some("clone")), Some(base.join("clone")));
        assert_eq!(at(Some("/abs")), Some(PathBuf::from("/abs")));
        assert_eq!(at(None), Some(base.clone()));
        begin(&GlobalOpts::default());
        assert_eq!(at(Some("clone")), Some(PathBuf::from("clone")));
        assert_eq!(at(None), None);
    }
}
