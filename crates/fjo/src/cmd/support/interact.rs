//! When a command may ask a question, and what to do with the answer.
//!
//! # The gate
//!
//! **stdin *and* stdout must both be real terminals**, and prompting must not have been switched
//! off. `docs/porcelain-conventions.md` makes that binding, and both halves matter:
//!
//! - stdin alone is not enough. With stdout redirected the question itself is captured into the
//!   file and the user stares at a command that looks hung with no visible prompt.
//! - stdout alone is not enough. `fjo repo delete x < /dev/null` in a CI job that allocates a
//!   TTY has a terminal on stdout and nothing on stdin: the prompt blocks until the job times
//!   out. This is the failure the rule exists to prevent, and the reason the check here uses
//!   the *real* `stdout().is_terminal()` and not [`crate::output::Term::tty`] — `FJO_FORCE_TTY`
//!   asks for padded columns in a pipe, which is a rendering request and not a claim that a
//!   human is watching.
//!
//! # Cancellation is not failure
//!
//! Ctrl-C or Ctrl-D at a prompt is [`ErrorKind::Cancelled`] — exit 130, which is what a shell
//! expects from an interrupted interactive program — and not a generic error. A script wrapping
//! `fjo` has to be able to tell "the user said no" from "the command broke", so the
//! classification lives in exactly one function here.

use std::io::{IsTerminal, Write as _};

use forgejo_core::config::{Config, Prompt};
use forgejo_core::context::GitCtx;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result};

use super::usage;
use super::value_file::{self, FileArg, Shape};
use crate::args::YesArg;
use crate::output::Term;
use crate::output::escape::visible;
use crate::runtime::Runtime;

/// Whether this invocation may ask a question, and if not, why not.
///
/// The one answer to "may I prompt?". Every gate below — [`may_prompt`], [`may_prompt_for`],
/// [`can_prompt`] — is this with fewer inputs, so a new reason not to ask (`--no-input` was the
/// last one) is added here once and holds everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompting {
    Allowed,
    Disabled(Why),
}

/// Why a prompt is not allowed. Ordered by precedence: the first that applies is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// `--dry-run`: the command is previewed exactly as it was typed.
    DryRun,
    /// `--no-input`.
    NoInput,
    /// `FJO_PROMPT_DISABLED` is set.
    Env,
    /// `prompt = "disabled"` in the configuration.
    Config,
    /// stdin or stdout is not a terminal.
    NotATerminal,
    /// `fjo doctor` or shell completion, which only look (see `crate::session::begin_inspect`).
    Inspect,
}

impl Prompting {
    pub fn allowed(self) -> bool {
        self == Self::Allowed
    }
}

impl std::fmt::Display for Why {
    /// The clause a refusal appends: "…, and prompting is off because of --no-input".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DryRun => "--dry-run previews the command as typed",
            Self::NoInput => "--no-input was given",
            Self::Env => "FJO_PROMPT_DISABLED is set",
            Self::Config => "prompt = \"disabled\" is configured",
            Self::NotATerminal => "stdin or stdout is not a terminal",
            Self::Inspect => "fjo doctor and shell completion never ask",
        })
    }
}

/// Decide, from the session, the environment, the terminal and (when there is one) the
/// configuration for `host`.
///
/// Once a [`Runtime`] exists the session already carries its host's `prompt` setting (see
/// [`crate::session::adopt_host_prompt`]), so `config` matters only to a command that has a
/// configuration and no runtime yet (`auth`'s).
pub fn prompting(config: Option<(&Config, Option<&str>)>) -> Prompting {
    let disabled = config.is_some_and(|(c, host)| c.prompt(host) == Prompt::Disabled);
    refusal(Asking::Question, disabled).map_or(Prompting::Allowed, Prompting::Disabled)
}

/// The switch that turns every prompt off, whatever the configuration says.
pub const PROMPT_VAR: &str = "FJO_PROMPT_DISABLED";

/// What is about to be asked of the person at the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asking {
    /// A prompt: needs stdin and stdout to be terminals.
    Question,
    /// An editor: needs no terminal at all (a GUI editor runs without one; see [`editor_stdio`]).
    Editor,
}

/// The one decision behind every prompt and every editor: why the person may not be asked, if
/// they may not. A dry run of a write, `--no-input`, `FJO_PROMPT_DISABLED` and a host's
/// `prompt = "disabled"` stop both alike, as the docs promise; only a question also needs the
/// streams to be terminals. `config_disabled` is that host setting, read by a caller that has
/// the configuration; once a runtime has adopted its host's setting the session carries it too.
pub fn refusal(asking: Asking, config_disabled: bool) -> Option<Why> {
    if crate::session::inspecting() {
        Some(Why::Inspect)
    } else if crate::session::previews_writes() {
        Some(Why::DryRun)
    } else if let Some(why) = switched_off(config_disabled) {
        Some(why)
    } else if asking == Asking::Question && !streams_are_terminals() {
        Some(Why::NotATerminal)
    } else {
        None
    }
}

/// Whether git may ask for a password or a passphrase, which it does on `/dev/tty` rather than
/// through fjo: not once prompting has been switched off (`--no-input`, `FJO_PROMPT_DISABLED`,
/// `prompt = "disabled"`), and not in a dry run or while only looking. A redirected stdin or stdout does not stop it, as
/// it does not stop git itself.
pub fn git_may_prompt(config_disabled: bool) -> bool {
    crate::session::withholding_log().is_none() && switched_off(config_disabled).is_none()
}

/// Why prompting has been switched off, if it has: `--no-input`, `FJO_PROMPT_DISABLED`, or the
/// host's `prompt = "disabled"`. Not whether a question could be asked; see [`refusal`].
pub fn switched_off(config_disabled: bool) -> Option<Why> {
    if crate::session::no_input() {
        Some(Why::NoInput)
    } else if prompting_disabled() {
        Some(Why::Env)
    } else if config_disabled || crate::session::host_prompt_disabled() {
        Some(Why::Config)
    } else {
        None
    }
}

/// Whether prompting has been switched off by the environment: `FJO_PROMPT_DISABLED` read as a
/// switch (see [`crate::env::switch`]), so even an empty value disables prompting.
pub fn prompting_disabled() -> bool {
    crate::env::switch(PROMPT_VAR)
}

/// Both streams are terminals. See the module docs for why both.
pub fn streams_are_terminals() -> bool {
    std::io::stdin().is_terminal() && crate::output::tty::stdout_is_terminal()
}

/// The gate, for a command that has no [`Config`] to hand (`auth login` runs before one exists
/// for the host, and the unit-testable helpers take only a terminal description).
pub fn may_prompt() -> bool {
    prompting(None).allowed()
}

/// The gate, honouring `prompt = "disabled"` for this host as well.
pub fn may_prompt_for(config: &Config, host: Option<&str>) -> bool {
    prompting(Some((config, host))).allowed()
}

/// The gate, for a command that has a [`Runtime`].
pub fn can_prompt(rt: &Runtime) -> bool {
    may_prompt_for(rt.config(), Some(rt.host().as_str()))
}

/// Why fjo cannot ask, as the clause a refusal quotes: `--no-input was given`, `FJO_PROMPT_DISABLED
/// is set`, `stdin or stdout is not a terminal`, … — so a refusal names the real reason rather
/// than assuming there is no terminal. A caller whose own gate said no while [`prompting`] would
/// allow it (a terminal description forced by `FJO_FORCE_TTY`) gets the terminal reason.
pub fn why_not_asked(config: Option<(&Config, Option<&str>)>) -> String {
    match prompting(config) {
        Prompting::Disabled(why) => why.to_string(),
        Prompting::Allowed => Why::NotATerminal.to_string(),
    }
}

/// [`why_not_asked`] for a command that has a [`Runtime`].
pub fn why_not_asked_rt(rt: &Runtime) -> String {
    why_not_asked(Some((rt.config(), Some(rt.host().as_str()))))
}

/// What a question supplies, as a refusal or a failed prompt names it — never the prompt's own
/// wording, which reads wrongly in a sentence ("could not prompt for Forgejo instance::").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needed<'a> {
    /// The flag that answers the question without a prompt, e.g. `--host`.
    Flag(&'a str),
    /// A value no flag carries, described for a sentence, e.g. "the redirect URL".
    Value(&'a str),
}

impl std::fmt::Display for Needed<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flag(s) | Self::Value(s) => f.write_str(s),
        }
    }
}

impl Needed<'_> {
    /// The usage error for a question that may not be asked.
    fn refused(self, why: Why) -> Error {
        match self {
            Self::Flag(flag) => usage(format!("pass {flag}: fjo cannot ask for it, as {why}")),
            Self::Value(what) => {
                usage(format!("{what} is needed, and fjo cannot ask for it: {why}"))
            }
        }
    }
}

/// Turn an `inquire` outcome into the taxonomy. See the module docs.
pub fn prompted<T>(needed: Needed<'_>, r: inquire::error::InquireResult<T>) -> Result<T> {
    r.map_err(|e| prompt_error(needed, e))
}

/// The answer of a command its user stopped: a no, a prompt left, or nothing written.
pub fn cancelled() -> Error {
    Error::new(ErrorKind::Cancelled { after_write: crate::session::wrote() })
}

/// Classify an `inquire` failure.
pub fn prompt_error(needed: Needed<'_>, e: inquire::InquireError) -> Error {
    use inquire::InquireError as E;
    match e {
        E::OperationCanceled | E::OperationInterrupted => cancelled(),
        other => usage(format!("could not prompt for {needed}: {other}")),
    }
}

/// What a confirmation names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action<'a> {
    /// A fragment, `"delete webhook 4"`: the question mark and the refusal sentence are supplied
    /// here. Five waves each wrote their own wording for that refusal — "is destructive",
    /// "cannot be undone", "pass --yes to confirm it non-interactively" — and a tool that phrases
    /// the same refusal five ways reads like five tools.
    Fragment(&'a str),
    /// A whole question, `"Log ada out of git.example.org?"`, asked as written.
    Question(&'a str),
    /// Several fragments confirmed by one answer, one per target of a multi-target command
    /// (see [`super::targets::Plan::confirm`]).
    Several(&'a [String]),
}

impl Action<'_> {
    fn question(self) -> String {
        match self {
            Self::Fragment(action) => format!("{}?", one_line(action)),
            Self::Question(question) => question.to_owned(),
            Self::Several(actions) => {
                let mut q = format!("{} changes:\n", actions.len());
                for action in actions {
                    q.push_str(&format!("  {}\n", one_line(action)));
                }
                q.push_str(&format!("Go ahead with all {}?", actions.len()));
                q
            }
        }
    }

    /// The usage error's message when there is nobody to ask. It must **name `--yes`**: "this is
    /// destructive" with no way forward sends the reader to the manual.
    fn refusal(self) -> String {
        match self {
            Self::Fragment(action) => {
                format!("{} is destructive; pass --yes to confirm", one_line(action))
            }
            Self::Question(question) => format!("{question} Pass --yes to confirm."),
            Self::Several(actions) => format!(
                "these {} changes are destructive ({}); pass --yes to confirm",
                actions.len(),
                actions.iter().map(|a| one_line(a)).collect::<Vec<_>>().join("; ")
            ),
        }
    }
}

/// A fragment on the one line it is given: a title may hold a line break, and what follows one
/// would read as another change in the list, or as the question itself.
fn one_line(fragment: &str) -> String {
    fragment.replace('\r', "\\r").replace('\n', "\\n")
}

/// The one confirmation, for every destructive command.
///
/// `--yes` skips it. When there is nobody to ask — `--no-input`, `FJO_PROMPT_DISABLED`,
/// `prompt = "disabled"` for the host, or no terminal on stdin and stdout — it is a usage error
/// naming `--yes`. Answering "no" (or Ctrl-C) is [`ErrorKind::Cancelled`], not an error about
/// the action.
///
/// A dry run is answered yes without asking: nothing it confirms will be sent, and the point of
/// the preview is to show the request the confirmation guards.
pub fn confirm(yes: YesArg, action: Action<'_>) -> Result<()> {
    if yes.given() || crate::session::previews_writes() {
        return Ok(());
    }
    if !prompting(None).allowed() {
        return Err(usage(action.refusal()));
    }
    let answered = prompted(
        CONFIRMATION,
        inquire::Confirm::new(&visible(&action.question())).with_default(false).prompt(),
    )?;
    if answered { Ok(()) } else { Err(cancelled()) }
}

/// Refuse to ask when prompting is off, naming why — the backstop behind every asking helper
/// here, so a caller that forgot to check the gate fails with a usage error instead of reading
/// a terminal that `--no-input` or a dry run promised would not be read.
///
/// The session's reasons are checked (`--no-input`, a dry run, the environment, the host's
/// `prompt` setting once a runtime has adopted it, the terminal); a command with a
/// configuration and no runtime yet checks [`may_prompt_for`] first.
fn ensure_allowed(needed: Needed<'_>) -> Result<()> {
    match prompting(None) {
        Prompting::Allowed => Ok(()),
        Prompting::Disabled(why) => Err(needed.refused(why)),
    }
}

/// What a confirmation supplies, for the rare failure to show one.
const CONFIRMATION: Needed<'static> = Needed::Value("a confirmation");

/// A free-text question with an optional default. `needed` is how an error names what was being
/// asked for.
pub fn ask(needed: Needed<'_>, prompt: &str, default: Option<&str>) -> Result<String> {
    ask_with_help(needed, prompt, default, None)
}

/// [`ask`], with a help line under the question.
pub fn ask_with_help(
    needed: Needed<'_>,
    prompt: &str,
    default: Option<&str>,
    help: Option<&str>,
) -> Result<String> {
    ensure_allowed(needed)?;
    let prompt = visible(prompt);
    let shown = default.map(visible);
    let help = help.map(visible);
    let mut q = inquire::Text::new(&prompt);
    if let Some(d) = &shown {
        q = q.with_default(d);
    }
    if let Some(h) = &help {
        q = q.with_help_message(h);
    }
    let answer = prompted(needed, q.prompt())?;
    // What is taken as offered is the default itself, not the form it was shown in.
    Ok(match (default, shown) {
        (Some(default), Some(shown)) if answer == shown => default.to_owned(),
        _ => answer,
    })
}

/// Whether an editor may be opened: the one rule every `-e/--editor` and every editor fallback
/// shares, [`refusal`] for an [`Asking::Editor`]. Everything that stops a prompt stops it —
/// a dry run of a write, `--no-input`, `FJO_PROMPT_DISABLED`, the host's `prompt = "disabled"`
/// (which the session carries once a runtime has adopted it) — except the lack of a terminal: a
/// GUI editor (`code --wait`) needs none. Where the editor's streams go is [`editor_stdio`]'s
/// question.
pub fn editor_allowed() -> Result<()> {
    match refusal(Asking::Editor, false) {
        None => Ok(()),
        Some(why) => Err(usage(format!("an editor cannot be opened: {why}"))),
    }
}

/// Where an editor's stdin, stdout and stderr go.
#[derive(Debug)]
enum EditorStdio {
    /// fjo's own.
    Inherit,
    /// The controlling terminal, opened for reading and writing.
    Tty(std::fs::File),
}

/// The one rule for an editor's streams:
///
/// 1. stdin **and** stdout are terminals: the editor inherits them. The common case, and the one
///    that works on every platform, mintty included.
/// 2. otherwise, on Unix, if `/dev/tty` opens: the editor runs on it, so `-e --json | jq` (or a
///    JSON dry-run report, which points stdout at stderr) still gets a working editor.
/// 3. otherwise, if stdin is a terminal (Windows with stdout redirected) or the editor was chosen
///    for fjo or git (`FJO_EDITOR`, `editor` in config.toml, `GIT_EDITOR`, `core.editor`; see
///    [`EditorSource::is_chosen`]): the editor inherits fjo's streams and runs. A
///    chosen editor may be a GUI one (`code --wait`) that needs no terminal.
/// 4. otherwise — no terminal at all, and only `VISUAL`, `EDITOR` or the platform default to run,
///    which CI images export without meaning anything by it — a usage error naming `-b/--body`
///    and `-F/--body-file`. A terminal editor with no terminal can only hang or fail obscurely.
///
/// No `CONIN$`/`CONOUT$` on Windows: under mintty those name a hidden console, and an editor
/// drawn there is invisible.
fn editor_stdio(
    stdin_tty: bool,
    stdout_tty: bool,
    open_tty: impl FnOnce() -> Option<std::fs::File>,
    source: EditorSource,
) -> Result<EditorStdio> {
    if stdin_tty && stdout_tty {
        return Ok(EditorStdio::Inherit);
    }
    if cfg!(unix)
        && let Some(tty) = open_tty()
    {
        return Ok(EditorStdio::Tty(tty));
    }
    if stdin_tty || source.is_chosen() {
        return Ok(EditorStdio::Inherit);
    }
    Err(usage(
        "an editor needs a terminal, and there is none; pass the text with -b/--body or \
         -F/--body-file instead, or set FJO_EDITOR to an editor that runs without one \
         (`code --wait`)",
    ))
}

fn controlling_tty() -> Option<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").ok()
}

impl EditorStdio {
    fn attach(&self, cmd: &mut std::process::Command) -> std::io::Result<()> {
        if let Self::Tty(tty) = self {
            cmd.stdin(tty.try_clone()?).stdout(tty.try_clone()?).stderr(tty.try_clone()?);
        }
        Ok(())
    }
}

/// The editor command for `file`, run the way git runs `core.editor`.
///
/// On Unix through the shell — `sh -c '<editor> "$@"' <editor> <file>` — so an editor value is
/// what it would be in git: arguments, quoting, `~`, even a small pipeline. On Windows there is
/// no `sh` to rely on, so the value is split by [`split_windows_command`], which honours double
/// quotes only: a backslash is a path separator there, never an escape.
fn editor_command(editor: &str, file: &std::path::Path) -> Result<std::process::Command> {
    if editor.trim().is_empty() {
        return Err(usage(format!(
            "no editor is configured; set FJO_EDITOR, or `{}`; `fjo help environment` lists the \
             order",
            super::Reach::set_config("editor", "CMD")
        )));
    }
    if cfg!(windows) {
        let mut argv = split_windows_command(editor);
        let program = argv.remove(0);
        let mut cmd = std::process::Command::new(program);
        cmd.args(argv).arg(file);
        Ok(cmd)
    } else {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(format!("{editor} \"$@\"")).arg(editor).arg(file);
        Ok(cmd)
    }
}

/// Split a Windows command line into words: whitespace separates them, and a double-quoted run
/// keeps its spaces. Nothing else is special, a backslash least of all, so
/// `"C:\Program Files\Microsoft VS Code\Code.exe" --wait` is the program and `--wait`.
#[cfg_attr(not(windows), allow(dead_code, reason = "called on Windows, tested everywhere"))]
fn split_windows_command(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// Open `editor` (a command, with its arguments) on a temporary file holding `seed`, and return
/// what came back. The one editor launcher, reached through [`Interact::edit`], so the rules
/// above, the private temporary file, and the streams the editor runs on cannot differ between
/// `-e/--editor`, the editor fallbacks, `git-hook edit` and the `times` notes.
///
/// An editor that exits non-zero usually means the user aborted (`:cq`), and
/// sending whatever was in the buffer would publish something they rejected, so that is a usage
/// error saying nothing was sent.
fn edit_text(editor: &Editor, seed: &str, ext: Ext) -> Result<String> {
    editor_allowed()?;
    #[cfg(test)]
    assert!(editor.source.is_chosen(), "a unit test opened the real editor {}", editor.command);
    let stdio = editor_stdio(
        std::io::stdin().is_terminal(),
        crate::output::tty::stdout_is_terminal(),
        controlling_tty,
        editor.source(),
    )?;
    edit_on(&stdio, editor.command(), seed, ext.extension())
}

fn edit_on(stdio: &EditorStdio, command: &str, seed: &str, ext: &str) -> Result<String> {
    let path = super::fs::write_private(
        super::fs::Target::Fresh { prefix: "fjo-edit", ext },
        seed.as_bytes(),
    )
    .map_err(|e| usage(format!("could not create a private file for the editor: {e}")))?;
    let status = editor_command(command, &path).and_then(|mut cmd| {
        stdio
            .attach(&mut cmd)
            .and_then(|()| cmd.status())
            .map_err(|e| usage(format!("could not run the editor {command:?}: {e}")))
    });
    let text = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let status = status?;
    if !status.success() {
        return Err(usage(format!(
            "the editor {command:?} exited with {status}; nothing was sent"
        )));
    }
    Ok(text?)
}

/// What an editor buffer holds. The temporary file's extension says so, which is how an editor
/// picks its highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext {
    /// The text of an issue, a pull request, a comment or a review: `.md`, sent without what the
    /// editor added to it ([`super::editor::prose`]).
    Markdown,
    /// A wiki page: `.md` as well, but a file in git, so it is sent byte for byte as saved.
    Page,
    /// A git hook's script: `.sh`, sent byte for byte as saved.
    Shell,
    /// A diff to write comments on: `.diff`, read exactly as saved.
    Diff,
    /// What was read out of an editor, kept for a flag that takes JSON.
    Json,
}

impl Ext {
    fn extension(self) -> &'static str {
        match self {
            Self::Markdown | Self::Page => "md",
            Self::Shell => "sh",
            Self::Diff => "diff",
            Self::Json => "json",
        }
    }
}

/// Where the editor command came from, one link of the chain on [`EditorCmd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSource {
    FjoEditor,
    /// `editor` in `config.toml`.
    Config,
    GitEditor,
    /// `git config core.editor`.
    CoreEditor,
    Visual,
    Editor,
    /// Nothing named one: `vi`, or `notepad` on Windows.
    PlatformDefault,
}

impl EditorSource {
    /// Whether someone chose this editor for fjo or for git, deliberately enough to run it with
    /// no terminal at all (it may be `code --wait`).
    ///
    /// `FJO_EDITOR`, `editor` in config.toml and `GIT_EDITOR` are each set for this purpose.
    /// `core.editor` counts too: it lives in a git config file someone wrote by hand or with
    /// `git config`, for exactly this job, and CI images do not ship one. `VISUAL` and `EDITOR`
    /// do not count: they are exported wholesale by shell profiles and CI images, usually naming
    /// a terminal editor, so finding them says nothing about whether a terminal-less run is
    /// wanted. The platform default never counts: `vi` with no terminal can only hang or fail
    /// obscurely.
    pub fn is_chosen(self) -> bool {
        match self {
            Self::FjoEditor | Self::Config | Self::GitEditor | Self::CoreEditor => true,
            Self::Visual | Self::Editor | Self::PlatformDefault => false,
        }
    }
}

/// An editor to open: the command, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    command: String,
    source: EditorSource,
}

impl Editor {
    /// The command, with its arguments, as the user wrote it.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Which link of the chain named it.
    pub fn source(&self) -> EditorSource {
        self.source
    }

    /// A chosen editor (`FJO_EDITOR`), for tests.
    #[cfg(test)]
    pub fn plain(command: &str) -> Self {
        Self { command: command.to_owned(), source: EditorSource::FjoEditor }
    }
}

/// The editor to run, by the one order every editor in fjo uses: fjo's own settings, then git's
/// documented order (`git help var`, `GIT_EDITOR`):
///
/// `FJO_EDITOR` → `fjo config get editor` → `GIT_EDITOR` → `git config core.editor` → `VISUAL`
/// → `EDITOR` → `vi` (`notepad` on Windows).
///
/// Split so the `git` half runs only when an editor is really opened: building one costs no
/// subprocess, which matters to a command (`issue list`) that carries one in case it needs it
/// and almost never does. `core.editor` is consulted here rather than in `forgejo_core::config`
/// because it is the one link in the chain that needs a `GitCtx`, and `Config` deliberately does
/// not depend on git.
#[derive(Debug, Clone)]
pub struct EditorCmd {
    /// `FJO_EDITOR`, the configured editor, `GIT_EDITOR`: what outranks `core.editor`.
    explicit: Option<(String, EditorSource)>,
    /// `VISUAL` → `EDITOR` → the platform default: what `core.editor` outranks.
    fallback: (String, EditorSource),
}

impl EditorCmd {
    /// The chain for the runtime's host and the process environment.
    pub fn of(rt: &Runtime) -> Self {
        Self::from_env(crate::env::programs(), rt.config().editor(Some(rt.host().as_str())))
    }

    /// The chain from an environment and the configured editor, minus the `core.editor` link
    /// [`EditorCmd::resolve`] adds.
    pub fn from_env(env: &dyn forgejo_core::config::Env, configured: Option<String>) -> Self {
        let set = |name: &str, source| {
            env.get(name).filter(|e| !e.trim().is_empty()).map(|e| (e, source))
        };
        let explicit = set("FJO_EDITOR", EditorSource::FjoEditor)
            .or(configured.filter(|e| !e.trim().is_empty()).map(|e| (e, EditorSource::Config)))
            .or_else(|| set("GIT_EDITOR", EditorSource::GitEditor));
        let fallback = set("VISUAL", EditorSource::Visual)
            .or_else(|| set("EDITOR", EditorSource::Editor))
            .unwrap_or_else(|| {
                let default = if cfg!(windows) { "notepad" } else { "vi" };
                (default.to_owned(), EditorSource::PlatformDefault)
            });
        Self { explicit, fallback }
    }

    /// A fixed, chosen editor, for tests.
    #[cfg(test)]
    fn fixed(command: &str) -> Self {
        Self {
            explicit: Some((command.to_owned(), EditorSource::FjoEditor)),
            fallback: (command.to_owned(), EditorSource::FjoEditor),
        }
    }

    /// The editor to run, reading `core.editor` from `git` only if nothing outranks it.
    pub fn resolve(&self, git: &dyn GitCtx) -> Result<Editor> {
        let (command, source) = match &self.explicit {
            Some(e) => e.clone(),
            None => match git.config_get("core.editor")? {
                Some(e) if !e.trim().is_empty() => (e, EditorSource::CoreEditor),
                _ => self.fallback.clone(),
            },
        };
        Ok(Editor { command, source })
    }
}

/// What a command needs to hand the user something to do: the editor (with the checkout whose
/// `core.editor` it may read) and the browser (with the terminal that decides whether to open
/// one). Built once per command from the runtime; questions and confirmations need nothing from
/// it, because the session already holds their gate.
pub struct Interact {
    editor: EditorCmd,
    /// For the `core.editor` read: `--cwd`'s checkout, or the current directory's.
    git: Box<dyn GitCtx>,
    /// `browser` in the configuration, then `$BROWSER`; `None` is the platform's default.
    browser: Option<String>,
    term: Term,
}

impl Interact {
    /// For a command with a runtime: its host's editor and browser settings, its terminal, and
    /// the checkout `--cwd` names (or the current directory's). Building one runs nothing.
    pub fn of(rt: &Runtime) -> Self {
        Self {
            editor: EditorCmd::of(rt),
            git: rt.git_here(),
            browser: rt.config().resolved_browser(Some(rt.host().as_str()), crate::env::programs()),
            term: *rt.term(),
        }
    }

    /// An `Interact` whose editor is `editor`, outside any checkout and any terminal, for unit
    /// tests: [`Interact::open`] prints the address rather than launching anything.
    #[cfg(test)]
    pub fn for_test(editor: &str) -> Self {
        Self {
            editor: EditorCmd::fixed(editor),
            git: Box::new(forgejo_core::context::git::FakeGit::not_a_repo()),
            browser: None,
            term: Term::piped(),
        }
    }

    /// Open a page of the instance in the browser, or write its address where `--output` says:
    /// a file asked for by name gets the answer whether or not somebody is watching. See
    /// [`open_url`].
    pub fn open(&self, url: &super::WebUrl) -> Result<()> {
        let term = crate::session::dest().drawn_for(&self.term);
        open_url(&term, self.browser.as_deref(), url.as_str())
    }

    /// Open the editor on `seed`, as an `ext` file, and return what came back: a post without what
    /// the editor added to it ([`super::editor::prose`]), a file kept in git exactly as saved.
    ///
    /// Until [`delivered`] says that it went out, the text is kept, and a command that fails
    /// saves it ([`rescue`]). `holds` is what it is, for the flags that would send it again.
    pub fn edit(&self, seed: &str, ext: Ext, holds: Holds) -> Result<String> {
        let saved = edit_text(&self.editor.resolve(self.git.as_ref())?, seed, ext)?;
        let changed = saved != seed;
        let text = match ext {
            Ext::Markdown => super::editor::prose(&saved),
            Ext::Page | Ext::Shell | Ext::Diff | Ext::Json => saved,
        };
        if changed && !text.trim().is_empty() {
            let kept = Written { whence: Whence::Editor, text: text.clone(), ext, holds };
            WRITTEN.with(|w| *w.borrow_mut() = Some(kept));
        }
        Ok(text)
    }
}

/// What the text of an editor session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holds {
    /// A body, whole: what `--body-file` reads.
    Body,
    /// The description of a milestone: what `--description-file` reads.
    Description,
    /// The notes of a release: what `--notes-file` reads.
    Notes,
    /// A title on the first line, for `--title`, then a body.
    TitleAndBody,
    /// The message of a merge: a subject on the first line, for `--subject`, then a body.
    SubjectAndBody,
    /// The name of a wiki page on the first line, an operand, then the page as it is.
    NameAndPage,
    /// A diff with comments written on it, which no flag reads.
    Diff,
    /// Those comments, for `--comments-file`, with the flags that make it the same review again.
    Comments { flags: String },
}

/// Where text came from that only this command has: nothing else could give it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whence {
    Editor,
    /// `-F -`.
    Stdin,
    Prompt,
}

impl Whence {
    fn said(self) -> &'static str {
        match self {
            Self::Editor => "what you wrote in the editor",
            Self::Stdin => "the text from standard input",
            Self::Prompt => "what you typed",
        }
    }

    /// The flag that the saved text takes the place of.
    fn in_place_of(self) -> &'static str {
        match self {
            Self::Editor => " in place of -e",
            Self::Stdin => " in place of `-F -`",
            Self::Prompt => "",
        }
    }
}

/// Text that has not gone out yet.
struct Written {
    whence: Whence,
    text: String,
    ext: Ext,
    holds: Holds,
}

thread_local! {
    static WRITTEN: std::cell::RefCell<Option<Written>> = const { std::cell::RefCell::new(None) };
}

/// Keep `text` in place of the last editor session's, which it was read out of: a form that a flag
/// takes. An empty session leaves nothing to keep.
pub fn instead(text: String, ext: Ext, holds: Holds) {
    WRITTEN.with(|w| {
        if let Some(kept) = w.borrow_mut().as_mut() {
            *kept = Written { whence: Whence::Editor, text, ext, holds };
        }
    });
}

/// Keep `body`, which came from `whence`, as an editor session's text is kept, unless one is kept
/// already.
pub fn hold(body: &str, whence: Whence) {
    if body.trim().is_empty() {
        return;
    }
    let (text, ext) = (body.to_owned(), Ext::Markdown);
    WRITTEN.with(|w| {
        w.borrow_mut().get_or_insert(Written { whence, text, ext, holds: Holds::Body });
    });
}

/// The text of the last editor session went out, or is saved elsewhere.
pub fn delivered() {
    WRITTEN.with(|w| w.borrow_mut().take());
}

/// `result`, having saved what was written in an editor, or [held](hold), when the command failed before the text
/// went out: a refusal, a lost connection or a mistake in another flag must not cost it. Every
/// command ends here.
pub fn rescue(result: Result<()>) -> Result<()> {
    let written = WRITTEN.with(|w| w.borrow_mut().take());
    result.map_err(|e| {
        // A dry run's withheld request is not a failure: it printed the text it would have sent.
        let Some(written) = written.filter(|_| !forgejo_core::dry_run::withheld(&e)) else {
            return e;
        };
        let what = written.whence.said();
        let Some(how) = written.save() else { return e };
        super::say_kept(e, |arrival| match arrival {
            None => format!(
                "{what} was not sent, and is saved; run the command again \
                 with {how}"
            ),
            Some(arrival) => format!(
                "{what} {arrival}. It is saved: run the command again with \
                 {how}"
            ),
        })
    })
}

impl Written {
    /// Save it in a new private file, and say what sends it. `None` when it cannot be saved, which
    /// is not to replace the command's own error.
    fn save(self) -> Option<String> {
        use forgejo_core::dry_run::shell_word;
        use forgejo_core::error::render::flag_and_value;
        let (mut flags, mut end) = (String::new(), String::new());
        let body = match self.holds {
            Holds::Diff => {
                let path = shell_word(&save_body(&self.text, self.ext)?);
                return Some(format!("--in-editor, and copy your comments from {path}"));
            }
            Holds::Comments { flags } => {
                let path = shell_word(&save_body(&self.text, self.ext)?);
                return Some(format!("`--comments-file {path}{flags}` in place of --in-editor"));
            }
            Holds::Body | Holds::Description | Holds::Notes => self.text,
            Holds::TitleAndBody | Holds::SubjectAndBody => {
                let titled =
                    if self.holds == Holds::SubjectAndBody { "--subject" } else { "--title" };
                let split = super::split_editor_text(&self.text);
                if let Some(title) = split.title {
                    flags = format!("{} ", flag_and_value(titled, &title));
                }
                split.body.unwrap_or_default()
            }
            Holds::NameAndPage => {
                let (name, page) = super::editor::split_page(&self.text);
                let word = shell_word(name);
                match name.starts_with('-') {
                    // An operand, which has to come after every flag of the command.
                    true => end = format!(" and `-- {word}` at its end"),
                    false if name.is_empty() => {}
                    false => flags = format!("{word} "),
                }
                page.to_owned()
            }
        };
        let file = match self.holds {
            Holds::Description => "--description-file",
            Holds::Notes => "--notes-file",
            _ => "--body-file",
        };
        let path = shell_word(&save_body(&body, self.ext)?);
        let instead = self.whence.in_place_of();
        Some(format!("`{flags}{file} {path}`{instead}{end}"))
    }
}

/// `body` in a new private file, for a command that sends it again: its path, or `None` when it
/// cannot be written.
pub fn save_body(body: &str, ext: Ext) -> Option<String> {
    let target = super::fs::Target::Fresh { prefix: "fjo-body", ext: ext.extension() };
    let path = super::fs::write_private(target, body.as_bytes()).ok()?;
    Some(path.display().to_string())
}

/// `cmd` with the flag that gives it `body` again: `file`, where it was read from one, `--body` for
/// one that was `typed` on the command line and has one line, and otherwise a new file.
pub fn body_again(cmd: Command, body: &str, file: Option<&str>, typed: bool) -> Command {
    match file.filter(|file| *file != "-") {
        Some(file) => cmd.flag_value("--body-file", file),
        None if typed && !body.contains('\n') => cmd.flag_value("--body", body),
        None => match save_body(body, Ext::Markdown) {
            Some(saved) => {
                delivered();
                cmd.flag_value("--body-file", &saved)
            }
            // Long, but whole.
            None => cmd.flag_value("--body", body),
        },
    }
}

/// Open a URL in the user's browser — `browser` is the configured one, `None` the platform's
/// default — or print it (on stdout, or into `--output`'s file) when nobody is watching. The one
/// way every `-w/--web` opens a page; [`Interact::open`] for a command with a runtime, this for one
/// without (`auth login`, which runs before a host is set up).
///
/// **Detached**, so `fjo pr view --web` returns immediately instead of blocking until the
/// browser exits — which for a `firefox` that was not already running is the difference between
/// a prompt coming back and a hung terminal.
pub fn open_url(term: &Term, browser: Option<&str>, url: &str) -> Result<()> {
    if !term.tty {
        // The URL is the answer when nobody is watching a browser: `fjo pr view --web | cat`
        // should still tell you where it would have gone, and `--output` where to write it.
        let mut out = crate::output::open_dest(&crate::session::dest())?;
        writeln!(out, "{url}")?;
        out.flush()?;
        return Ok(());
    }
    super::warn(&format!("Opening {url} in your browser."));
    let result = match browser {
        Some(b) => open::with_detached(url, b),
        None => open_default(url),
    };
    result.map_err(|e| {
        usage(format!(
            "could not open a browser for {url}: {e}\nset one with `{}`",
            super::Reach::set_config("browser", "CMD")
        ))
    })
}

/// The platform's own way to open a page.
#[cfg(not(test))]
fn open_default(url: &str) -> std::io::Result<()> {
    open::that_detached(url)
}

/// A unit test would open the browser of whoever runs the tests.
#[cfg(test)]
fn open_default(url: &str) -> std::io::Result<()> {
    panic!("a unit test opened {url} in the real browser")
}

/// Confirm by having the user type `expected` back, for the one action with no undo.
///
/// A `y/N` prompt is muscle memory and gets a reflexive `y`; typing `owner/name` cannot be done
/// by reflex. Same rules as [`confirm`]: `--yes` and a dry run skip it, and with nobody to ask
/// `refusal` is the usage error.
pub fn confirm_typed(yes: YesArg, expected: &str, refusal: String) -> Result<()> {
    if yes.given() || crate::session::previews_writes() {
        return Ok(());
    }
    if !prompting(None).allowed() {
        return Err(usage(refusal));
    }
    let typed = ask(CONFIRMATION, &format!("Type {expected} to confirm"), None)?;
    if typed.trim() == expected { Ok(()) } else { Err(cancelled()) }
}

/// A single-choice picker. Returns the **index** into `options`.
///
/// The index and not the label, because callers pick from a list of structured things whose
/// labels are for reading — matching the answer back by string comparison would break the moment
/// two of them rendered the same way.
pub fn select(needed: Needed<'_>, prompt: &str, options: &[String]) -> Result<usize> {
    select_from(needed, prompt, options, 0, None)
}

/// [`select`], starting on the option at `start`, with a help line under the question.
pub fn select_from(
    needed: Needed<'_>,
    prompt: &str,
    options: &[String],
    start: usize,
    help: Option<&str>,
) -> Result<usize> {
    ensure_allowed(needed)?;
    let start = start.min(options.len().saturating_sub(1));
    let options = options.iter().map(|o| visible(o).into_owned()).collect();
    let prompt = visible(prompt);
    let help = help.map(visible);
    let mut q = inquire::Select::new(&prompt, options).with_starting_cursor(start);
    if let Some(h) = &help {
        q = q.with_help_message(h);
    }
    prompted(needed, q.raw_prompt()).map(|chosen| chosen.index)
}

/// A picker of any number of `options`, those in `on` picked to start with. Returns the indices, in
/// the order of the options.
pub fn select_many(
    needed: Needed<'_>,
    prompt: &str,
    options: &[String],
    on: &[usize],
    help: Option<&str>,
) -> Result<Vec<usize>> {
    ensure_allowed(needed)?;
    let options = options.iter().map(|o| visible(o).into_owned()).collect();
    let prompt = visible(prompt);
    let help = help.map(visible);
    let mut q = inquire::MultiSelect::new(&prompt, options).with_default(on);
    if let Some(h) = &help {
        q = q.with_help_message(h);
    }
    let mut chosen: Vec<usize> =
        prompted(needed, q.raw_prompt())?.into_iter().map(|option| option.index).collect();
    chosen.sort_unstable();
    Ok(chosen)
}

/// One-of-many, as a picker on a terminal and a usage error naming `flag` otherwise.
pub fn choose(
    may_prompt: bool,
    question: &str,
    flag: &str,
    options: Vec<String>,
) -> Result<String> {
    match <[String; 1]>::try_from(options) {
        Err(options) if options.is_empty() => {
            Err(usage(format!("no choices available for {flag}")))
        }
        // Not ambiguous, so do not ask. Prompting for a single option trains people to hit
        // Enter without reading, which is how the *next* prompt gets answered wrongly.
        Ok([only]) => Ok(only),
        Err(mut options) => {
            if !may_prompt || !prompting(None).allowed() {
                return Err(usage(format!(
                    "{question} Select with {flag}. Choices: {}",
                    options.join(", ")
                )));
            }
            let chosen = select(Needed::Flag(flag), question, &options)?;
            Ok(options.swap_remove(chosen))
        }
    }
}

/// A secret that will be stored and can never be read back, entered twice and compared, so a typo
/// is caught here rather than discovered when the receiver rejects it. Empty is returned as-is
/// after one entry: what emptiness means is the caller's question to ask. `secret` is the hidden
/// prompt.
fn confirmed_by(prompt: &str, secret: &mut dyn FnMut(&str) -> Result<String>) -> Result<String> {
    loop {
        let first = secret(prompt)?;
        if first.is_empty() || secret("Enter it again to confirm:")? == first {
            return Ok(first);
        }
        super::warn("the two entries differ; enter it again");
    }
}

/// Read a secret from the terminal without echoing it, refusing an empty answer: Enter on an
/// empty prompt is never a secret anyone meant to send or store.
pub fn secret(needed: Needed<'_>, prompt: &str) -> Result<String> {
    secret_with_help(needed, prompt, None)
}

/// [`secret`], with a help line under the question.
pub fn secret_with_help(needed: Needed<'_>, prompt: &str, help: Option<&str>) -> Result<String> {
    secret_by(needed, || hidden(needed, prompt, help))
}

/// [`secret`], with the hidden prompt a parameter: the seam a test answers through.
fn secret_by(needed: Needed<'_>, ask: impl FnOnce() -> Result<String>) -> Result<String> {
    non_empty(needed, ask()?)
}

/// `value`, or the usage error that `needed` cannot be empty.
fn non_empty(needed: Needed<'_>, value: String) -> Result<String> {
    if value.is_empty() {
        return Err(usage(format!("{needed} cannot be empty")));
    }
    Ok(value)
}

/// The hidden prompt itself, which takes any answer, empty included.
fn hidden(needed: Needed<'_>, prompt: &str, help: Option<&str>) -> Result<String> {
    ensure_allowed(needed)?;
    let prompt = visible(prompt);
    let help = help.map(visible);
    let mut q = inquire::Password::new(&prompt)
        // The value is being sent to a server, not chosen: a confirmation prompt would ask
        // the user to type a secret they are copy-pasting twice.
        .without_confirmation()
        .with_display_mode(inquire::PasswordDisplayMode::Masked);
    if let Some(h) = &help {
        q = q.with_help_message(h);
    }
    prompted(needed, q.prompt())
}

/// How a secret is asked for on a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Once: a value that is being sent to be checked (a password to sign in with), so a typo
    /// is reported by the server at once.
    Once,
    /// Twice and compared, and never empty: a value that will be stored
    /// and can never be read back (a new account's password), so a typo would only be found
    /// when it is next needed.
    Confirmed,
}

/// What a dry run of a write does with a secret the command line did not carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InDryRun {
    /// Read nothing and answer [`forgejo_core::http::redact::MASK`]: the request the secret would
    /// travel in is withheld, so the preview must not cost the user a secret, consume stdin, or
    /// fail on a file it would never send. The default for every secret.
    Mask,
    /// Read it as usual: the secret authenticates a *read* the dry run really sends (`user
    /// token list`'s Basic auth), where a mask would be a real request with a wrong credential.
    Read,
}

/// A secret the command line carried, one way or another.
#[derive(Debug, Clone, Copy)]
pub enum SecretSource<'a> {
    /// The value itself, from a flag such as `-b/--body` or `--password` (the caller warns that
    /// it lands in shell history).
    Value(&'a str),
    /// A file flag, `-` meaning stdin, read through [`value_file::read_value`].
    File { flag: &'a str, file: &'a FileArg, shape: Shape },
}

/// How to get a secret the command line did not carry: everything [`read_secret`] needs after
/// the given value and the file.
#[derive(Debug, Clone, Copy)]
pub struct SecretAsk<'a> {
    /// The caller's own gate, usually [`can_prompt`]; the global gate is checked as well.
    pub may_prompt: bool,
    /// What a refused or failed prompt names.
    pub needed: Needed<'a>,
    /// The prompt's wording.
    pub prompt: &'a str,
    /// The usage error when nothing can be read: it names the file flag or the pipe to use.
    pub missing: &'a str,
    /// How much of a pipe is the secret: [`Shape::FirstLine`] for a password,
    /// [`Shape::TrimNewline`] for a token or a value that may span lines.
    pub piped: Shape,
    /// Once, or twice and compared.
    pub ask: Ask,
    /// What a dry run of a write does.
    pub in_dry_run: InDryRun,
}

/// A secret, from the first of these that has one:
///
/// 1. the value given on the command line ([`SecretSource::Value`]);
/// 2. a file flag, or `-` for stdin ([`SecretSource::File`], shaped by its own [`Shape`]);
/// 3. a hidden prompt, when one may be shown: once, or confirmed by a second entry ([`Ask`]),
///    and refused when empty either way;
/// 4. stdin, when something is piped into it, shaped by `how.piped`;
/// 5. otherwise a usage error saying `how.missing`.
///
/// Under a dry run of a write, steps 2 to 5 read nothing and answer the redaction mask, unless
/// `how.in_dry_run` is [`InDryRun::Read`]. Step 1's value is returned as given: it is already
/// on the command line, and the report masks it with the request.
///
/// The one place a command falls back to stdin for a missing secret. Reading stdin "to EOF" when
/// it is a terminal looks exactly like a hang — which is what `--no-input` and `--dry-run` used to
/// produce in every command that hand-rolled this fallback.
pub fn read_secret(given: Option<SecretSource<'_>>, how: &SecretAsk<'_>) -> Result<String> {
    if let Some(SecretSource::Value(value)) = given {
        return Ok(value.to_owned());
    }
    if how.in_dry_run == InDryRun::Mask && crate::session::previews_writes() {
        return Ok(forgejo_core::http::redact::MASK.to_owned());
    }
    if let Some(SecretSource::File { flag, file, shape }) = given {
        return value_file::read_value(flag, file, shape);
    }
    if how.may_prompt && prompting(None).allowed() {
        return asked(how, &mut |prompt| hidden(how.needed, prompt, None));
    }
    value_file::read_piped(how.missing, how.piped)
}

/// The secret `how` asks for at a hidden prompt, `secret` being that prompt: once or confirmed,
/// and refused when empty either way, since Enter on an empty prompt is never a secret anyone
/// meant to send or store.
fn asked(how: &SecretAsk<'_>, secret: &mut dyn FnMut(&str) -> Result<String>) -> Result<String> {
    let value = match how.ask {
        Ask::Once => secret(how.prompt)?,
        Ask::Confirmed => confirmed_by(how.prompt, secret)?,
    };
    non_empty(how.needed, value)
}

/// What is piped into this process, or `None` when stdin is a terminal and nothing is.
#[cfg(not(test))]
fn piped_input() -> Option<impl std::io::BufRead> {
    let stdin = std::io::stdin();
    (!stdin.is_terminal()).then(|| stdin.lock())
}

/// In a unit test, what the test pipes in ([`tests::PIPED`]), nothing by default: never the test
/// runner's own stdin, which may be an open pipe that never ends, or somebody's terminal.
#[cfg(test)]
fn piped_input() -> Option<impl std::io::BufRead> {
    tests::PIPED.with(|piped| piped.take()).map(std::io::Cursor::new)
}

/// Pipe `bytes` into what this test reads as stdin next.
#[cfg(test)]
pub(crate) fn pipe_in(bytes: &[u8]) {
    tests::PIPED.with(|piped| piped.replace(Some(bytes.to_vec())));
}

/// What `read` makes of what is piped into stdin; a usage error saying `missing` when that is a
/// terminal, as [`piped_bytes`].
pub fn piped<T>(
    missing: &str,
    read: impl FnOnce(&mut dyn std::io::Read) -> Result<T>,
) -> Result<T> {
    match piped_input() {
        Some(mut input) => read(&mut input),
        None => Err(usage(missing)),
    }
}

/// What is piped into stdin, as bytes: only the first line (with its line ending) for
/// [`Shape::FirstLine`], leaving the rest for whatever reads stdin next, otherwise everything.
/// A usage error saying `missing` when stdin is a terminal, so nobody is left waiting on a read
/// that only Ctrl-D would end.
pub fn piped_bytes(missing: &str, shape: Shape) -> Result<Vec<u8>> {
    match piped_input() {
        Some(mut input) => piped_from(false, &mut input, missing, shape),
        None => piped_from(true, &mut std::io::empty(), missing, shape),
    }
}

/// [`piped_bytes`], with the terminal test and the stream as parameters, for tests.
pub(crate) fn piped_from(
    terminal: bool,
    input: &mut dyn std::io::BufRead,
    missing: &str,
    shape: Shape,
) -> Result<Vec<u8>> {
    if terminal {
        return Err(usage(missing));
    }
    let mut buf = Vec::new();
    let read = match shape {
        Shape::FirstLine => input.read_until(b'\n', &mut buf),
        Shape::Verbatim | Shape::TrimNewline => input.read_to_end(&mut buf),
    };
    read.map_err(|e| usage(format!("could not read stdin: {e}")))?;
    Ok(buf)
}

/// Everything piped into stdin, as text, or a usage error saying `missing` when stdin is a
/// terminal. For a value that is not secret and has no file flag (a piped body).
pub fn piped_stdin(missing: &str) -> Result<String> {
    String::from_utf8(piped_bytes(missing, Shape::Verbatim)?)
        .map_err(|_| usage("stdin is not UTF-8 text"))
}

/// Remove exactly one trailing newline (and its `\r`), never more.
pub fn strip_one_newline(s: &str) -> String {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// What [`piped_input`] reads in this test; `None` is a terminal.
        pub(super) static PIPED: std::cell::RefCell<Option<Vec<u8>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Bug this prevents: a configured browser that does not exist being passed over in silence.
    /// On a terminal it is what gets started, and the address survives the failure, so the user
    /// can still open the page by hand.
    #[test]
    fn a_configured_browser_that_cannot_start_is_an_error_naming_the_address() {
        let url = "https://git.example.org/o/r";
        let e = open_url(&Term::tty(80), Some("fjo-test-no-such-browser"), url).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains(&format!("could not open a browser for {url}")), "{said}");
        assert!(said.contains("`fjo config set browser CMD`"), "{said}");
        // Bug this prevents: a browser set for every host, when the one that does not start is
        // the one set for this host.
        crate::session::ran_against(&forgejo_core::config::HostKey::parse("h.test").unwrap());
        let e = open_url(&Term::tty(80), Some("fjo-test-no-such-browser"), url).unwrap_err();
        assert!(e.to_string().contains("`fjo config set browser CMD --host h.test`"), "{e}");
        crate::session::begin(&crate::global::GlobalOpts::default());
    }

    /// No unit test reaches the browser of whoever runs it.
    #[test]
    #[should_panic(expected = "in the real browser")]
    fn a_page_with_no_configured_browser_fails_the_test() {
        let _ = open_url(&Term::tty(80), None, "https://git.example.org/o/r");
    }

    /// Bug this prevents: hanging on a confirmation prompt in CI. With nobody to ask, the
    /// refusal has to name `--yes` rather than wait for a keystroke nobody will type.
    #[test]
    fn a_destructive_action_with_nobody_to_ask_names_the_flag_instead_of_prompting() {
        let no = YesArg::default();
        let e = confirm(no, Action::Fragment("delete webhook 4")).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(e.to_string().contains("delete webhook 4"), "{e}");

        let e = confirm(no, Action::Question("Log ada out of git.example.org?")).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(e.to_string(), "Log ada out of git.example.org? Pass --yes to confirm.");

        // `--yes` never prompts, whatever the gate says.
        assert!(confirm(YesArg { yes: true }, Action::Fragment("delete webhook 4")).is_ok());
    }

    /// Several targets are confirmed by one answer that lists each of them, and the refusal
    /// names every one, so a script's log says what `--yes` would have done.
    #[test]
    fn several_actions_are_listed_in_one_question_and_one_refusal() {
        let each = ["delete webhook 4".to_owned(), "delete webhook 5".to_owned()];
        assert_eq!(
            Action::Several(&each).question(),
            "2 changes:\n  delete webhook 4\n  delete webhook 5\nGo ahead with all 2?"
        );
        let e = confirm(YesArg::default(), Action::Several(&each)).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(
            e.to_string(),
            "these 2 changes are destructive (delete webhook 4; delete webhook 5); pass --yes to \
             confirm"
        );
    }

    /// Bug this prevents: an issue titled `a\n  delete issue #9 (b)` adding a line to the list of
    /// what one answer confirms.
    #[test]
    fn a_line_break_in_a_title_adds_no_line_to_what_is_confirmed() {
        let each =
            ["delete issue #1 (a\n  delete issue #9 (b))".to_owned(), "delete it".to_owned()];
        assert_eq!(
            Action::Several(&each).question(),
            "2 changes:\n  delete issue #1 (a\\n  delete issue #9 (b))\n  delete it\n\
             Go ahead with all 2?"
        );
        assert_eq!(Action::Fragment(&each[0]).question().lines().count(), 1);
        assert_eq!(Action::Several(&each).refusal().lines().count(), 1);
        assert_eq!(Action::Fragment(&each[0]).refusal().lines().count(), 1);
    }

    /// Bug this prevents: `prompt = "disabled"` for a host being honoured by the commands that
    /// held a configuration and ignored by the ones that confirmed with only a terminal to hand
    /// (`webhook delete`, `deploy-key delete`, `admin user delete`, …), so on a terminal they
    /// asked anyway. Once the runtime has adopted the host's setting, every gate reports it.
    #[test]
    fn the_hosts_prompt_setting_reaches_every_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::empty_at(dir.path());
        config.set(None, "prompt", "disabled").unwrap();
        crate::session::begin(&crate::global::GlobalOpts::default());
        crate::session::adopt_host_prompt(config.prompt(Some("git.example.org")));
        let gate = prompting(None);
        let e = confirm(YesArg::default(), Action::Fragment("delete webhook 4")).unwrap_err();
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert_eq!(gate, Prompting::Disabled(Why::Config));
        assert!(e.to_string().contains("--yes"), "{e}");
        assert_ne!(prompting(None), Prompting::Disabled(Why::Config), "a new command starts over");
    }

    /// Bug this prevents: every command that might edit spawning `git config core.editor` up
    /// front. The git half of the resolution runs only when an editor is opened, and not at all
    /// when `FJO_EDITOR` or the configuration already decided.
    #[test]
    fn the_editor_asks_git_only_when_it_must() {
        use forgejo_core::context::git::FakeGit;
        let git = FakeGit::repo().with_config("core.editor", "hx");
        let explicit = EditorCmd {
            explicit: Some(("nano".into(), EditorSource::FjoEditor)),
            fallback: ("vi".into(), EditorSource::PlatformDefault),
        };
        assert_eq!(explicit.resolve(&git).unwrap().command(), "nano");
        let open =
            EditorCmd { explicit: None, fallback: ("vi".into(), EditorSource::PlatformDefault) };
        assert_eq!(open.resolve(&git).unwrap().command(), "hx");
        assert_eq!(open.resolve(&git).unwrap().source(), EditorSource::CoreEditor);
        let default = open.resolve(&FakeGit::repo()).unwrap();
        assert_eq!((default.command(), default.source()), ("vi", EditorSource::PlatformDefault));
        assert!(!default.source().is_chosen(), "the default is nobody's choice");
    }

    /// The one order, link by link, for every command that opens an editor (`issue`, `pr`,
    /// `wiki`, `git-hook`, …): each source wins over everything after it.
    #[test]
    fn the_editor_order_is_fjo_then_git_then_the_environment() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let git = FakeGit::repo().with_config("core.editor", "core");
        let all = MapEnv::new()
            .with("FJO_EDITOR", "fjo-env")
            .with("GIT_EDITOR", "git-env")
            .with("VISUAL", "visual")
            .with("EDITOR", "editor");
        let pick = |env: &MapEnv, configured: Option<&str>, git: &FakeGit| {
            EditorCmd::from_env(env, configured.map(str::to_owned))
                .resolve(git)
                .unwrap()
                .command()
                .to_owned()
        };
        let no_fjo = all.clone().with("FJO_EDITOR", "");
        let no_git_env = no_fjo.clone().with("GIT_EDITOR", "");
        let no_visual = no_git_env.clone().with("VISUAL", "");
        let platform = if cfg!(windows) { "notepad" } else { "vi" };
        let table: &[(&str, &MapEnv, Option<&str>, &FakeGit, &str)] = &[
            ("FJO_EDITOR first", &all, Some("config"), &git, "fjo-env"),
            ("then the configured editor", &no_fjo, Some("config"), &git, "config"),
            ("then GIT_EDITOR", &no_fjo, None, &git, "git-env"),
            ("then core.editor", &no_git_env, None, &git, "core"),
            ("then VISUAL", &no_git_env, None, &FakeGit::repo(), "visual"),
            ("then EDITOR", &no_visual, None, &FakeGit::repo(), "editor"),
            ("then the platform's", &MapEnv::new(), None, &FakeGit::repo(), platform),
        ];
        for (case, env, configured, git, want) in table {
            assert_eq!(pick(env, *configured, git), *want, "{case}");
        }
    }

    /// Ctrl-C is a cancellation (exit 130), not a failure of the command.
    #[test]
    fn an_interrupted_prompt_is_cancelled_and_anything_else_is_a_usage_error() {
        let cancelled =
            prompt_error(Needed::Value("a name"), inquire::InquireError::OperationInterrupted);
        assert_eq!(cancelled.exit_code(), 130);
        let broken = prompt_error(Needed::Flag("--name"), inquire::InquireError::NotTTY);
        assert_eq!(broken.exit_code(), 2);
        assert!(broken.to_string().contains("could not prompt for --name: "), "{broken}");
    }

    /// Bug this prevents: errors built from the prompt's own text — "could not prompt for Forgejo
    /// instance::" — that no longer named the flag that answers the question.
    #[test]
    fn a_refused_question_names_the_flag_or_the_value_not_the_prompt() {
        let flag = Needed::Flag("--host").refused(Why::NoInput).to_string();
        assert!(flag.starts_with("pass --host: "), "{flag}");
        assert!(flag.contains("--no-input"), "{flag}");
        let value = Needed::Value("the redirect URL").refused(Why::DryRun).to_string();
        assert!(value.starts_with("the redirect URL is needed"), "{value}");
        let failed = prompt_error(Needed::Flag("--host"), inquire::InquireError::NotTTY);
        assert!(!failed.to_string().contains("::"), "{failed}");
    }

    /// Bug this prevents: `choose` prompting when there is exactly one candidate (which trains
    /// people to hit Enter without reading), and hanging instead of erroring when there is no
    /// terminal to prompt on.
    #[test]
    fn choose_only_asks_when_it_is_genuinely_ambiguous() {
        assert_eq!(choose(false, "Which?", "--host", vec!["a".into()]).unwrap(), "a");
        let e = choose(false, "Which?", "--host", vec!["a".into(), "b".into()]).unwrap_err();
        assert!(e.to_string().contains("--host"), "{e}");
        assert!(e.to_string().contains("a, b"), "{e}");
    }

    /// Bug this prevents: `prompt = "disabled"` in config being ignored, so a user who asked for
    /// every command to fail fast instead gets a blocking question.
    #[test]
    fn disabled_prompting_is_honoured_regardless_of_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::empty_at(dir.path());
        config.set(None, "prompt", "disabled").unwrap();
        assert!(!may_prompt_for(&config, None));
    }

    /// The editor's streams, by the rule on [`editor_stdio`]: inherited when fjo's own are a
    /// terminal; the controlling terminal when they are not and one opens (on Unix); inherited
    /// for a chosen editor when there is no terminal at all; refused for the platform default.
    #[test]
    fn the_editor_s_streams_follow_the_one_rule() {
        use super::EditorSource::{
            Config, CoreEditor, Editor, FjoEditor, GitEditor, PlatformDefault, Visual,
        };
        let file = || tempfile::tempfile().ok();
        assert!(matches!(
            editor_stdio(true, true, file, PlatformDefault),
            Ok(EditorStdio::Inherit)
        ));
        let redirected = editor_stdio(true, false, file, PlatformDefault).unwrap();
        if cfg!(unix) {
            assert!(matches!(redirected, EditorStdio::Tty(_)), "stdout piped: the terminal");
        } else {
            assert!(matches!(redirected, EditorStdio::Inherit), "never CONIN$/CONOUT$");
        }
        // No terminal at all: an editor chosen for fjo or git runs (it may be a GUI one) ...
        for chosen in [FjoEditor, Config, GitEditor, CoreEditor] {
            assert!(matches!(
                editor_stdio(false, false, || None, chosen),
                Ok(EditorStdio::Inherit)
            ));
        }
        // ... and `VISUAL`, `EDITOR` (exported by CI images) and the default are refused, naming
        // the flags that work instead.
        for unchosen in [Visual, Editor, PlatformDefault] {
            let e = editor_stdio(false, false, || None, unchosen).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(
                e.to_string().contains("-b/--body") && e.to_string().contains("-F/--body-file"),
                "{e}"
            );
        }
        // Stdin a terminal with stdout redirected (Windows): the default still runs there.
        assert!(matches!(
            editor_stdio(true, false, || None, PlatformDefault),
            Ok(EditorStdio::Inherit)
        ));
    }

    /// Bug this prevents: `-e --json | jq` drawing the editor into the pipe. With the terminal
    /// chosen, all three of the editor's streams are it; a file stands in for the terminal.
    #[cfg(unix)]
    #[test]
    fn an_editor_on_the_terminal_reads_and_draws_there() {
        let dir = tempfile::tempdir().unwrap();
        let tty_path = dir.path().join("tty");
        std::fs::write(&tty_path, "typed\n").unwrap();
        let tty = std::fs::OpenOptions::new().read(true).append(true).open(&tty_path).unwrap();
        let editor = r#"sh -c 'read line; printf %s "$line" >> "$0"; echo drawn; echo noise >&2'"#;
        let text = edit_on(&EditorStdio::Tty(tty), editor, "seed ", "md").unwrap();
        assert_eq!(text, "seed typed", "stdin came from the terminal");
        assert_eq!(std::fs::read_to_string(&tty_path).unwrap(), "typed\ndrawn\nnoise\n");
    }

    /// An editor value is run as git runs it, through the shell: a program in a directory with
    /// spaces, quoted, with arguments of its own.
    #[cfg(unix)]
    #[test]
    fn a_unix_editor_value_with_arguments_and_spaces_runs_as_git_would() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("my editors");
        std::fs::create_dir(&bin).unwrap();
        let script = bin.join("ed it");
        std::fs::write(&script, "#!/bin/sh\nprintf '%s|' \"$@\" >> \"$3\"\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let editor = format!("'{}' --wait 'two words'", script.display());
        let text = edit_on(&EditorStdio::Inherit, &editor, "", "md").unwrap();
        let (args, file) = text.split_at(text.find("/").unwrap_or(0));
        assert_eq!(args, "--wait|two words|", "{text}");
        assert!(file.ends_with(".md|"), "the file last: {text}");
    }

    #[test]
    fn a_windows_editor_value_keeps_its_backslashes_and_quoted_spaces() {
        assert_eq!(
            split_windows_command(r#""C:\Program Files\Microsoft VS Code\Code.exe" --wait"#),
            [r"C:\Program Files\Microsoft VS Code\Code.exe", "--wait"]
        );
        assert_eq!(split_windows_command(r"notepad.exe"), ["notepad.exe"]);
        assert_eq!(
            split_windows_command(r#"C:\tools\ed.exe "a b" """#),
            [r"C:\tools\ed.exe", "a b", ""]
        );
    }

    /// Bug this prevents: `FJO_PROMPT_DISABLED` or a host's `prompt = "disabled"` stopping a
    /// prompt but not an editor, which the docs promise they both do. One function decides
    /// both; only the want of a terminal is a question's concern alone.
    #[test]
    fn prompts_and_editors_are_refused_by_one_rule() {
        crate::session::begin(&crate::global::GlobalOpts::default());
        if prompting_disabled() {
            return; // The environment running the tests already says no to everything.
        }
        assert_eq!(refusal(Asking::Editor, true), Some(Why::Config));
        assert_eq!(refusal(Asking::Question, true), Some(Why::Config));
        crate::session::adopt_host_prompt(Prompt::Disabled);
        let e = editor_allowed().unwrap_err();
        assert!(e.to_string().contains("prompt = \"disabled\""), "{e}");
        crate::session::begin(&crate::global::GlobalOpts::default());
        if !streams_are_terminals() {
            assert_eq!(refusal(Asking::Question, false), Some(Why::NotATerminal));
            assert_eq!(refusal(Asking::Editor, false), None, "an editor needs no terminal");
        }
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        assert_eq!(refusal(Asking::Editor, false), Some(Why::NoInput));
        // A refusal quotes the real reason, not an assumed missing terminal.
        assert_eq!(why_not_asked(None), "--no-input was given");
        crate::session::begin(&crate::global::GlobalOpts::default());
    }

    /// Bug this prevents: a question helper that forgot the gate and so waited at a prompt under
    /// `--no-input`. Every helper is run, and each must refuse.
    #[test]
    fn every_question_helper_refuses_under_no_input() {
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        let n = Needed::Flag("--x");
        let two = vec!["a".to_owned(), "b".to_owned()];
        let refusals: Vec<(&str, Result<()>)> = vec![
            ("ask", ask(n, "q", None).map(drop)),
            ("ask_with_help", ask_with_help(n, "q", None, Some("h")).map(drop)),
            ("secret", secret(n, "q").map(drop)),
            ("secret_with_help", secret_with_help(n, "q", Some("h")).map(drop)),
            ("select", select(n, "q", &two).map(drop)),
            ("choose", choose(true, "q", "--x", two.clone()).map(drop)),
            ("confirm", confirm(YesArg::default(), Action::Question("q"))),
            ("confirm_typed", confirm_typed(YesArg::default(), "o/r", "pass --yes".into())),
            ("edit_text", edit_text(&Editor::plain("true"), "", Ext::Markdown).map(drop)),
        ];
        crate::session::begin(&crate::global::GlobalOpts::default());
        // The confirmations and `choose` answer with their own refusal (naming `--yes`, or the
        // flag and the choices); every other helper says why it cannot ask, which a prompt that
        // failed for want of a terminal would not.
        const OWN_REFUSAL: &[(&str, &str)] =
            &[("confirm", "--yes"), ("confirm_typed", "--yes"), ("choose", "Select with --x")];
        for (name, result) in refusals {
            let e = result.expect_err(name);
            assert_eq!(e.exit_code(), 2, "{name}: {e}");
            let expected =
                OWN_REFUSAL.iter().find(|(n, _)| *n == name).map_or("--no-input", |(_, e)| *e);
            assert!(e.to_string().contains(expected), "{name}: {e}");
        }
    }

    /// The other half of the test above, for a helper not yet written: every function here that
    /// builds an `inquire` prompt passes the gate (`ensure_allowed`, or `prompting` with its own
    /// refusal) first.
    #[test]
    fn every_prompt_built_here_is_behind_the_gate() {
        let src = include_str!("interact.rs");
        let code = src.split("#[cfg(test)]").next().unwrap_or(src);
        let mut ungated = Vec::new();
        for f in code.split("\npub fn ").skip(1) {
            let body = f.split("\nfn ").next().unwrap_or(f);
            let builds = ["Text::new(", "Password::new(", "Select::new(", "Confirm::new("]
                .iter()
                .any(|p| body.contains(p));
            if builds && !(body.contains("ensure_allowed(") || body.contains("prompting(None)")) {
                ungated.push(f.split('(').next().unwrap_or(f).to_owned());
            }
        }
        assert!(ungated.is_empty(), "prompts without the gate: {ungated:?}");
    }

    /// Bug this prevents: a command asking a question through `inquire` itself, opening a browser
    /// through `open` itself (and so blocking on it, or launching one into a pipe), or deciding on
    /// its own that a terminal is attached, and so prompting under `--no-input` or a dry run.
    /// `fjo project delete` and `fjo repo delete` both did. Every question goes through this
    /// module; the only other places that look at a terminal decide how output is drawn.
    #[test]
    fn nothing_outside_this_module_asks_a_question_or_tests_for_a_terminal() {
        const MAY_LOOK_AT_A_TERMINAL: &[&str] = &["output/tty.rs"];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                if rel == "cmd/support/interact.rs" || !rel.ends_with(".rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    let terminal = (code.contains(".is_terminal(")
                        || code.contains("::is_terminal("))
                        && !MAY_LOOK_AT_A_TERMINAL.contains(&rel.as_str());
                    if code.contains("inquire::") || opens_a_browser(code) || terminal {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "ask through support::interact:\n{}", offenders.join("\n"));
    }

    /// Bug this prevents: a command reading a value from stdin itself, and so reading a
    /// terminal to end of file (a hang) or a value with no flag named in its errors. `user.rs`
    /// and `variable.rs` both did. A value goes through `value_file` or `read_secret`; the files
    /// here pass stdin as a reader to a parser of their own (a body, a request, a credential
    /// helper's protocol), and a new one is added on purpose.
    #[test]
    fn nothing_outside_its_owners_reads_stdin() {
        const MAY_READ_STDIN: &[&str] = &[
            "api/mod.rs",
            "cmd/alias.rs",
            "cmd/auth/git_credential.rs",
            "cmd/auth/login.rs",
            "cmd/deploy_key.rs",
            "cmd/git_hook.rs",
            "cmd/issue/comment.rs",
            "cmd/issue/ops.rs",
            "cmd/release.rs",
            "cmd/support/editor.rs",
            "cmd/support/interact.rs",
            "cmd/workflow.rs",
            "output/tty.rs",
            "raw.rs",
            "web.rs",
        ];
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                if !rel.ends_with(".rs") || MAY_READ_STDIN.contains(&rel.as_str()) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("io::stdin()") {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "read values through support::value_file:\n{}",
            offenders.join("\n")
        );
    }

    /// `open::` as a path of its own, not the tail of another name (`reopen::`).
    fn opens_a_browser(code: &str) -> bool {
        code.match_indices("open::")
            .any(|(i, _)| !code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
    }

    /// Bug this prevents: `--no-input` or `--dry-run` making a command that needs a secret read
    /// a terminal's stdin to EOF, which looks like a hang. The prompt is never shown; a terminal
    /// and an empty pipe are both a usage error naming the way to supply the value.
    #[test]
    fn a_missing_secret_with_no_prompt_is_read_from_a_pipe_or_refused() {
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        let read = |stdin: Option<&str>, piped: Shape| {
            PIPED.with(|p| p.replace(stdin.map(|s| s.as_bytes().to_vec())));
            read_secret(None, &SecretAsk { piped, ..ask_for_password() })
        };
        for stdin in [None, Some("")] {
            for piped in [Shape::FirstLine, Shape::TrimNewline] {
                let e = read(stdin, piped).unwrap_err();
                assert!(e.to_string().contains("pass --password-file or pipe it"), "{e}");
            }
        }
        assert_eq!(read(Some("hunter2\nmore\n"), Shape::FirstLine).unwrap(), "hunter2");
        assert_eq!(read(Some("a\nkey\n"), Shape::TrimNewline).unwrap(), "a\nkey");
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert_eq!(strip_one_newline("hunter2\r\n"), "hunter2");
        // A password is one line: what follows it, and any line ending, is not the password,
        // and is left unread for whatever reads stdin next.
        let mut piped = std::io::Cursor::new("hunter2\r\n\nnext input\n");
        let line = piped_from(false, &mut piped, "m", Shape::FirstLine).unwrap();
        assert_eq!(Shape::FirstLine.apply(std::str::from_utf8(&line).unwrap()), "hunter2");
        assert_eq!(std::io::read_to_string(piped).unwrap(), "\nnext input\n");
        assert_eq!(strip_one_newline("a\n\n"), "a\n");
    }

    /// git may not ask in any dry run, a read's included, nor once prompting is switched off.
    #[test]
    fn git_asks_only_where_fjo_could() {
        use crate::global::GlobalOpts;
        let after = |globals: GlobalOpts, config_disabled: bool| {
            crate::session::begin(&globals);
            let may = git_may_prompt(config_disabled);
            crate::session::begin(&GlobalOpts::default());
            may
        };
        assert_eq!(after(GlobalOpts::default(), false), !prompting_disabled());
        assert!(!after(GlobalOpts::default(), true));
        assert!(!after(GlobalOpts { no_input: true, ..GlobalOpts::default() }, false));
        let effect = crate::global::Effect::ReadOnly;
        assert!(!after(GlobalOpts { dry_run: true, effect, ..GlobalOpts::default() }, false));
    }

    fn ask_for_password() -> SecretAsk<'static> {
        SecretAsk {
            may_prompt: true,
            needed: Needed::Flag("--password"),
            prompt: "Password",
            missing: "pass --password-file or pipe it",
            piped: Shape::FirstLine,
            ask: Ask::Confirmed,
            in_dry_run: InDryRun::Mask,
        }
    }

    /// Bug this prevents: Enter at a hidden prompt for a password or a secret's value sending
    /// an empty one, which `Ask::Once` accepted although an empty answer is refused for every
    /// secret asked for at a prompt. Both ways of asking refuse it; a typed value is kept.
    #[test]
    fn an_empty_answer_at_a_secret_prompt_is_refused() {
        for ask in [Ask::Once, Ask::Confirmed] {
            let how = SecretAsk { ask, ..ask_for_password() };
            let e = asked(&how, &mut |_| Ok(String::new())).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{ask:?}");
            assert_eq!(e.to_string(), "--password cannot be empty", "{ask:?}");
            assert_eq!(asked(&how, &mut |_| Ok("hunter2".into())).unwrap(), "hunter2");
        }
    }

    /// Bug this prevents: Enter at `admin user create`'s password prompt, or at a mirror's
    /// password prompt, sending an empty secret, because they ask through [`secret`] rather
    /// than [`read_secret`]. Every hidden prompt that asks once refuses an empty answer itself.
    #[test]
    fn a_secret_asked_once_is_never_empty() {
        let n = Needed::Flag("--password");
        let e = secret_by(n, || Ok(String::new())).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(e.to_string(), "--password cannot be empty");
        assert_eq!(secret_by(n, || Ok("hunter2".into())).unwrap(), "hunter2");
    }

    /// The order is the command line's value, then its file, and only then a prompt or a pipe;
    /// a file is shaped by its own flag's rule, not the pipe's.
    #[test]
    fn a_given_secret_or_file_wins_over_asking() {
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        let how = ask_for_password();
        assert_eq!(read_secret(Some(SecretSource::Value("pw")), &how).unwrap(), "pw");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "hunter2\nignored\n").unwrap();
        let file = FileArg::Path(path);
        let from = |shape| SecretSource::File { flag: "--password-file", file: &file, shape };
        assert_eq!(read_secret(Some(from(Shape::FirstLine)), &how).unwrap(), "hunter2");
        assert_eq!(read_secret(Some(from(Shape::TrimNewline)), &how).unwrap(), "hunter2\nignored");
        crate::session::begin(&crate::global::GlobalOpts::default());
    }

    /// Bug this prevents: a dry run of a write reading a secret it will never send, which costs
    /// the user a prompt, consumes stdin, or fails on a file. The value is the mask instead; a
    /// given value is returned as typed, and a secret that authenticates a real read is read.
    #[test]
    fn a_dry_run_of_a_write_reads_no_secret() {
        use crate::global::GlobalOpts;
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        let how = ask_for_password();
        let mask = forgejo_core::http::redact::MASK;
        assert_eq!(read_secret(None, &how).unwrap(), mask);
        let gone = FileArg::Path("/no/such/password".into());
        let file =
            SecretSource::File { flag: "--password-file", file: &gone, shape: Shape::FirstLine };
        assert_eq!(read_secret(Some(file), &how).unwrap(), mask);
        assert_eq!(read_secret(Some(SecretSource::Value("pw")), &how).unwrap(), "pw");
        let read = SecretAsk { in_dry_run: InDryRun::Read, ..how };
        let e = read_secret(Some(file), &read).unwrap_err();
        assert!(e.to_string().starts_with("--password-file /no/such/password"), "{e}");
        crate::session::begin(&GlobalOpts::default());
    }

    /// `--no-input` and `--dry-run` turn prompting off with a reason a refusal can quote, and a
    /// dry run accepts a confirmation it would otherwise have to refuse.
    #[test]
    fn no_input_and_dry_run_switch_prompting_off_and_say_why() {
        use crate::global::GlobalOpts;
        crate::session::begin(&GlobalOpts { no_input: true, ..GlobalOpts::default() });
        assert_eq!(prompting(None), Prompting::Disabled(Why::NoInput));
        let e = confirm(YesArg::default(), Action::Fragment("delete webhook 4")).unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(confirm_typed(YesArg::default(), "o/r", "pass --yes".into()).is_err());
        let refused = ask(Needed::Flag("--title"), "Title", None).unwrap_err().to_string();
        assert!(refused.contains("--no-input") && refused.contains("--title"), "{refused}");
        assert!(
            edit_text(&Editor::plain("true"), "", Ext::Markdown)
                .unwrap_err()
                .to_string()
                .contains("--no-input")
        );

        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        assert_eq!(prompting(None), Prompting::Disabled(Why::DryRun));

        // A dry run of a read is just the read: it may ask, as it would without the flag
        // (here it cannot only because the test has no terminal).
        crate::session::begin(&GlobalOpts {
            dry_run: true,
            effect: crate::global::Effect::ReadOnly,
            ..GlobalOpts::default()
        });
        assert_ne!(prompting(None), Prompting::Disabled(Why::DryRun));
        crate::session::begin(&GlobalOpts { dry_run: true, ..GlobalOpts::default() });
        assert!(confirm(YesArg::default(), Action::Fragment("delete webhook 4")).is_ok());
        assert!(confirm_typed(YesArg::default(), "o/r", "pass --yes".into()).is_ok());

        crate::session::begin(&GlobalOpts::default());
    }
}
