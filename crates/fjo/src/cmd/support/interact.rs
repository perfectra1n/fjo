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

use std::io::IsTerminal;

use forgejo_core::config::{Config, Prompt};
use forgejo_core::error::{Error, ErrorKind, Result};

use super::usage;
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
        })
    }
}

/// Decide, from the session, the environment, the terminal and (when there is one) the
/// configuration for `host`.
pub fn prompting(config: Option<(&Config, Option<&str>)>) -> Prompting {
    let disabled = config.is_some_and(|(c, host)| c.prompt(host) == Prompt::Disabled);
    refusal(Asking::Question, disabled).map_or(Prompting::Allowed, Prompting::Disabled)
}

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
/// streams to be terminals. `config_disabled` is that host setting, read by the caller that has
/// the configuration.
pub fn refusal(asking: Asking, config_disabled: bool) -> Option<Why> {
    if crate::session::previews_writes() {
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
/// `prompt = "disabled"`), and not in a dry run. A redirected stdin or stdout does not stop it, as
/// it does not stop git itself.
pub fn git_may_prompt(config_disabled: bool) -> bool {
    crate::session::dry_run().is_none() && switched_off(config_disabled).is_none()
}

/// Why prompting has been switched off, if it has: `--no-input`, `FJO_PROMPT_DISABLED`, or the
/// host's `prompt = "disabled"`. Not whether a question could be asked; see [`refusal`].
pub fn switched_off(config_disabled: bool) -> Option<Why> {
    if crate::session::no_input() {
        Some(Why::NoInput)
    } else if prompting_disabled() {
        Some(Why::Env)
    } else if config_disabled {
        Some(Why::Config)
    } else {
        None
    }
}

/// Whether prompting has been switched off by the environment: `FJO_PROMPT_DISABLED` read as a
/// switch (see [`crate::env::switch`]), so even an empty value disables prompting.
pub fn prompting_disabled() -> bool {
    crate::env::switch("FJO_PROMPT_DISABLED")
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

/// Classify an `inquire` failure.
pub fn prompt_error(needed: Needed<'_>, e: inquire::InquireError) -> Error {
    use inquire::InquireError as E;
    match e {
        E::OperationCanceled | E::OperationInterrupted => Error::new(ErrorKind::Cancelled),
        other => usage(format!("could not prompt for {needed}: {other}")),
    }
}

/// The core confirmation.
///
/// `yes` skips it. When there is nobody to ask, `refusal` is returned as a usage error — it must
/// **name `--yes`**, because "this is destructive" with no way forward sends the reader to the
/// manual. Answering "no" is [`ErrorKind::Cancelled`], not an error about the action.
///
/// `may_prompt` is passed in rather than computed: the callers hold four different things that
/// can answer the question (a `Term`, a `Config`, a `Runtime`, a command context), and threading
/// any one of them through here would make the rest reach for it artificially.
///
/// A dry run is answered yes without asking: nothing it confirms will be sent, and the point of
/// the preview is to show the request the confirmation guards.
pub fn confirm(may_prompt: bool, yes: bool, question: &str, refusal: String) -> Result<()> {
    if yes || crate::session::previews_writes() {
        return Ok(());
    }
    // The caller's gate and the process-wide one: a caller that computed `may_prompt` from a
    // terminal description alone cannot make this ask under `--no-input`.
    if !may_prompt || !prompting(None).allowed() {
        return Err(usage(refusal));
    }
    let answered = prompted(
        CONFIRMATION,
        inquire::Confirm::new(&visible(question)).with_default(false).prompt(),
    )?;
    if answered { Ok(()) } else { Err(Error::new(ErrorKind::Cancelled)) }
}

/// Confirm something named as a **fragment**: `"delete webhook 4"`, `"purge ada"`.
///
/// The question mark and the refusal sentence are supplied here, which is the whole reason this
/// exists separately from [`confirm_question`]. Five waves each wrote their own wording for this
/// — "is destructive", "cannot be undone", "pass --yes to confirm it non-interactively" — and a
/// tool that phrases the same refusal five ways reads like five tools.
pub fn confirm_action(may_prompt: bool, yes: bool, action: &str) -> Result<()> {
    confirm(
        may_prompt,
        yes,
        &format!("{action}?"),
        format!("{action} is destructive; pass --yes to confirm"),
    )
}

/// Confirm something already phrased as a **whole question**: `"Log ada out of git.example.org?"`.
pub fn confirm_question(may_prompt: bool, yes: bool, question: &str) -> Result<()> {
    confirm(may_prompt, yes, question, format!("{question} Pass --yes to confirm."))
}

/// [`confirm_action`] for a command that has only a terminal description to hand.
///
/// The gate is [`may_prompt`] **and** a real output terminal: the wave this came from checked
/// only `term.tty`, which meant `fjo webhook delete 4 < /dev/null` on a TTY-allocating CI runner
/// would sit on a prompt nobody could answer — the exact failure the conventions' two-stream rule
/// exists to prevent.
pub fn confirm_term(term: &crate::output::Term, yes: bool, action: &str) -> Result<()> {
    confirm_action(term.tty && may_prompt(), yes, action)
}

/// [`confirm_action`] for a command that has a [`Runtime`].
pub fn confirm_runtime(rt: &Runtime, yes: bool, action: &str) -> Result<()> {
    confirm_action(can_prompt(rt), yes, action)
}

/// Refuse to ask when prompting is off, naming why — the backstop behind every asking helper
/// here, so a caller that forgot to check the gate fails with a usage error instead of reading
/// a terminal that `--no-input` or a dry run promised would not be read.
///
/// Only the process-wide reasons are checked (`--no-input`, a dry run, the environment, the
/// terminal); a caller holding a configuration still checks [`may_prompt_for`] first.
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
    let mut q = inquire::Text::new(&prompt);
    if let Some(d) = &shown {
        q = q.with_default(d);
    }
    if let Some(h) = help {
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
/// (`config_disabled`) — except the lack of a terminal: a GUI editor (`code --wait`) needs none.
/// Where the editor's streams go is [`editor_stdio`]'s question.
pub fn editor_allowed(config_disabled: bool) -> Result<()> {
    match refusal(Asking::Editor, config_disabled) {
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
///    [`super::editor::EditorSource::is_chosen`]): the editor inherits fjo's streams and runs. A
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
    source: super::editor::EditorSource,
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
        return Err(usage(
            "no editor is configured; set FJO_EDITOR, or `fjo config set editor <cmd>`; `fjo help environment` lists the order",
        ));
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
#[cfg_attr(not(windows), allow(dead_code))]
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

/// Run `command` on a private temporary file holding `seed`, and return what the user saved.
///
/// The single editor launcher: `-e/--editor`, the editor fallbacks, `git-hook edit` and the
/// `times` notes all come through here, so the rules above, the private temporary file, and the
/// streams the editor runs on cannot differ between them. `ext` gives the file a suffix so the
/// editor picks the right syntax.
pub fn edit_text(editor: &super::editor::Editor, seed: &str, ext: &str) -> Result<String> {
    editor_allowed(editor.prompt_disabled())?;
    let stdio = editor_stdio(
        std::io::stdin().is_terminal(),
        crate::output::tty::stdout_is_terminal(),
        controlling_tty,
        editor.source(),
    )?;
    edit_on(&stdio, editor.command(), seed, ext)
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

/// Confirm by having the user type `expected` back, for the one action with no undo.
///
/// A `y/N` prompt is muscle memory and gets a reflexive `y`; typing `owner/name` cannot be done
/// by reflex. Same rules as [`confirm`]: `--yes` and a dry run skip it, and with nobody to ask
/// `refusal` is the usage error.
pub fn confirm_typed(may_prompt: bool, yes: bool, expected: &str, refusal: String) -> Result<()> {
    if yes || crate::session::previews_writes() {
        return Ok(());
    }
    if !may_prompt || !prompting(None).allowed() {
        return Err(usage(refusal));
    }
    let typed = ask(CONFIRMATION, &format!("Type {expected} to confirm"), None)?;
    if typed.trim() == expected { Ok(()) } else { Err(Error::new(ErrorKind::Cancelled)) }
}

/// A single-choice picker. Returns the **index** into `options`.
///
/// The index and not the label, because callers pick from a list of structured things whose
/// labels are for reading — matching the answer back by string comparison would break the moment
/// two of them rendered the same way.
pub fn select(needed: Needed<'_>, prompt: &str, options: &[String]) -> Result<usize> {
    ensure_allowed(needed)?;
    let options = options.iter().map(|o| visible(o).into_owned()).collect();
    prompted(needed, inquire::Select::new(&visible(prompt), options).raw_prompt())
        .map(|chosen| chosen.index)
}

/// One-of-many, as a picker on a terminal and a usage error naming `flag` otherwise.
pub fn choose(
    may_prompt: bool,
    question: &str,
    flag: &str,
    mut options: Vec<String>,
) -> Result<String> {
    match options.len() {
        0 => Err(usage(format!("no choices available for {flag}"))),
        // Not ambiguous, so do not ask. Prompting for a single option trains people to hit
        // Enter without reading, which is how the *next* prompt gets answered wrongly.
        1 => Ok(options.into_iter().next().expect("length checked")),
        _ => {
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

/// Read a secret from the terminal without echoing it.
pub fn secret(needed: Needed<'_>, prompt: &str) -> Result<String> {
    secret_with_help(needed, prompt, None)
}

/// [`secret`], with a help line under the question.
pub fn secret_with_help(needed: Needed<'_>, prompt: &str, help: Option<&str>) -> Result<String> {
    ensure_allowed(needed)?;
    let prompt = visible(prompt);
    let mut q = inquire::Password::new(&prompt)
        // The value is being sent to a server, not chosen: a confirmation prompt would ask
        // the user to type a secret they are copy-pasting twice.
        .without_confirmation()
        .with_display_mode(inquire::PasswordDisplayMode::Masked);
    if let Some(h) = help {
        q = q.with_help_message(h);
    }
    prompted(needed, q.prompt())
}

/// A secret the command line did not carry: a hidden prompt when one may be shown, else stdin
/// when something is piped into it, else a usage error saying how to supply it.
///
/// The one place a command falls back to stdin for a missing value. Reading stdin "to EOF" when
/// it is a terminal looks exactly like a hang — which is what `--no-input` and `--dry-run` used to
/// produce in every command that hand-rolled this fallback. One trailing newline is removed, as
/// `printf '%s\n' "$TOKEN" |` adds one; `missing` must name the flag or the pipe to use.
pub fn secret_or_stdin(
    may_prompt: bool,
    needed: Needed<'_>,
    prompt: &str,
    missing: &str,
    piped: Piped,
) -> Result<String> {
    if may_prompt && prompting(None).allowed() {
        return secret(needed, prompt);
    }
    let value = match piped {
        Piped::Whole => strip_one_newline(&piped_stdin(missing)?),
        Piped::Line => piped_line(missing)?,
    };
    if value.is_empty() { Err(usage(missing)) } else { Ok(value) }
}

/// How much of a pipe a secret is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piped {
    /// The first line, without its line ending: a password, which cannot contain one, and which
    /// may be followed by more input meant for something else.
    Line,
    /// Everything up to end of file, less one trailing newline: a secret's value, which may span
    /// lines (a key, a certificate) and must otherwise arrive byte for byte.
    Whole,
}

/// The first line piped into stdin, without its line ending; a usage error saying `missing`
/// when stdin is a terminal.
fn piped_line(missing: &str) -> Result<String> {
    first_line(&mut piped_input().ok_or_else(|| usage(missing))?)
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

/// The first line of `input`, every trailing `\r` and `\n` removed.
fn first_line(input: &mut impl std::io::BufRead) -> Result<String> {
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| usage(format!("could not read stdin: {e}")))?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

/// Everything piped into stdin, or a usage error saying `missing` when stdin is a terminal (so
/// nobody is left waiting on a read that only Ctrl-D would end).
pub fn piped_stdin(missing: &str) -> Result<String> {
    let mut input = piped_input().ok_or_else(|| usage(missing))?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut input, &mut buf)
        .map_err(|e| usage(format!("could not read stdin: {e}")))?;
    String::from_utf8(buf).map_err(|_| usage("stdin is not UTF-8 text"))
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
        pub(super) static PIPED: std::cell::RefCell<Option<String>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Bug this prevents: hanging on a confirmation prompt in CI. With nobody to ask, the
    /// refusal has to name `--yes` rather than wait for a keystroke nobody will type.
    #[test]
    fn a_destructive_action_with_nobody_to_ask_names_the_flag_instead_of_prompting() {
        let e = confirm_action(false, false, "delete webhook 4").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(e.to_string().contains("delete webhook 4"), "{e}");

        let e = confirm_question(false, false, "Log ada out of git.example.org?").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--yes"), "{e}");

        // `--yes` never prompts, whatever the gate says.
        assert!(confirm_action(false, true, "delete webhook 4").is_ok());
        assert!(confirm_action(true, true, "delete webhook 4").is_ok());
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
        use super::super::editor::EditorSource::{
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
        let e = editor_allowed(true).unwrap_err();
        assert!(e.to_string().contains("prompt = \"disabled\""), "{e}");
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
            ("confirm", confirm(true, false, "q", "pass --yes".into())),
            ("confirm_typed", confirm_typed(true, false, "o/r", "pass --yes".into())),
            (
                "edit_text",
                edit_text(&super::super::editor::Editor::plain("true"), "", "md").map(drop),
            ),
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

    /// Bug this prevents: a command asking a question through `inquire` itself, or deciding on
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
                    if code.contains("inquire::") || terminal {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "ask through support::interact:\n{}", offenders.join("\n"));
    }

    /// Bug this prevents: `--no-input` or `--dry-run` making a command that needs a secret read
    /// a terminal's stdin to EOF, which looks like a hang. The prompt is never shown; a terminal
    /// and an empty pipe are both a usage error naming the way to supply the value.
    #[test]
    fn a_missing_secret_with_no_prompt_is_read_from_a_pipe_or_refused() {
        crate::session::begin(&crate::global::GlobalOpts { no_input: true, ..Default::default() });
        let read = |stdin: Option<&str>, piped: Piped| {
            PIPED.with(|p| p.replace(stdin.map(str::to_owned)));
            let missing = "pass --password or pipe it";
            secret_or_stdin(true, Needed::Flag("--password"), "Password", missing, piped)
        };
        for stdin in [None, Some("")] {
            for piped in [Piped::Line, Piped::Whole] {
                let e = read(stdin, piped).unwrap_err();
                assert!(e.to_string().contains("pass --password or pipe it"), "{e}");
            }
        }
        assert_eq!(read(Some("hunter2\nmore\n"), Piped::Line).unwrap(), "hunter2");
        assert_eq!(read(Some("a\nkey\n"), Piped::Whole).unwrap(), "a\nkey");
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert_eq!(strip_one_newline("hunter2\r\n"), "hunter2");
        // A password is one line: what follows it, and any line ending, is not the password.
        let mut piped = std::io::Cursor::new("hunter2\r\n\nnext input\n");
        assert_eq!(first_line(&mut piped).unwrap(), "hunter2");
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

    /// `--no-input` and `--dry-run` turn prompting off with a reason a refusal can quote, and a
    /// dry run accepts a confirmation it would otherwise have to refuse.
    #[test]
    fn no_input_and_dry_run_switch_prompting_off_and_say_why() {
        use crate::global::GlobalOpts;
        crate::session::begin(&GlobalOpts { no_input: true, ..GlobalOpts::default() });
        assert_eq!(prompting(None), Prompting::Disabled(Why::NoInput));
        assert!(confirm_action(false, false, "delete webhook 4").is_err());

        // A caller that believed it could prompt is still refused, with the `--yes` advice.
        let e = confirm_action(true, false, "delete webhook 4").unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(confirm_typed(true, false, "o/r", "pass --yes".into()).is_err());
        let refused = ask(Needed::Flag("--title"), "Title", None).unwrap_err().to_string();
        assert!(refused.contains("--no-input") && refused.contains("--title"), "{refused}");
        assert!(
            edit_text(&super::super::editor::Editor::plain("true"), "", "md")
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
        assert!(confirm_action(false, false, "delete webhook 4").is_ok());
        assert!(confirm_typed(false, false, "o/r", "pass --yes".into()).is_ok());

        crate::session::begin(&GlobalOpts::default());
    }
}
