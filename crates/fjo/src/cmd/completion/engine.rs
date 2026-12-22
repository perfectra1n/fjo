//! The other end of the scripts `fjo completion` prints: `FJO_COMPLETE=<shell> fjo -- <words>`
//! answers with the candidates for the word under the cursor, in the shell's format.
//!
//! # What it costs a command that is not a completion
//!
//! One `var_os`, first thing in `main`, before alias expansion: [`answer`] returns `false` at once
//! when the variable is absent, empty or `0`.
//!
//! # The tree it completes against
//!
//! [`super::root`], which stops at `fjo raw`'s group names, unless the words before the cursor
//! already name a group (`fjo raw repo …`): then the real layer-2 root for that one group, built
//! as the two-phase parse builds it (`fjo::raw::root`), so `fjo raw repo create-p<TAB>` lists the
//! group's operations and `fjo raw repo create-pull-request --<TAB>` that operation's flags,
//! without building the other 505.
//!
//! # Nothing but candidates reaches the shell
//!
//! Anything printed on stderr would land on the prompt: no error is reported (a failure is no
//! candidates), a panic ends the process quietly, and standard error is closed to fjo itself
//! ([`crate::output::mute`]).
//!
//! The words and the cursor arrive as clap's scripts pass them (`_CLAP_COMPLETE_INDEX`,
//! `_CLAP_IFS`); the candidates are written as clap's writers write them, so the scripts it
//! generates read them back. fjo writes them itself because it expands a user alias first, which
//! moves the cursor, and because a value is text a server chose: each is quoted for the shell that
//! will insert it ([`for_shell`]), so that what runs is the value and never a command in it.

use std::ffi::OsString;
use std::io::Write;
use std::sync::Arc;

use clap::Command;
use clap_complete::engine::{CompletionCandidate, SubcommandCandidates};

use super::context::{self, Context};
use super::{Shell, VAR, sources};

/// The shell a completion request names, when [`VAR`] makes one: `None` (one `var_os`, at
/// once) when it is unset, empty or `0`, which is every run that is not a TAB.
pub fn requested() -> Option<std::ffi::OsString> {
    let name = std::env::var_os(VAR)?;
    (!name.is_empty() && name != "0").then_some(name)
}

/// Answer the completion request for the shell named `name` (what [`requested`] returned), on
/// stdout. A failure to complete is no candidates, and exit 0; a shell fjo writes no scripts for
/// is a usage error, as clap's engine makes it: an answer in the wrong format would be worse, and
/// a variable set by mistake must not make every command silently do nothing.
pub fn answer(name: &std::ffi::OsStr, argv: &[OsString]) -> forgejo_core::Result<()> {
    let Some(shell) = name.to_str().and_then(Shell::from_name) else {
        let names: Vec<&str> =
            <Shell as clap::ValueEnum>::value_variants().iter().map(|s| s.as_str()).collect();
        return Err(forgejo_core::error::usage(format!(
            "{VAR}={:?} names no shell fjo completes for; expected one of {}, or unset it",
            name.to_string_lossy(),
            names.join(", ")
        )));
    };
    crate::output::mute();
    let protocol = Protocol::from_env();
    let cwd = std::env::current_dir().ok();
    let mut out = crate::output::stdout();
    let _ = respond(shell, argv, &protocol, cwd.as_deref(), &mut out).and_then(|()| out.flush());
    Ok(())
}

/// What clap's scripts pass besides the words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Protocol {
    /// `_CLAP_COMPLETE_INDEX`: the word being completed (bash, zsh, elvish).
    pub index: Option<usize>,
    /// `_CLAP_IFS`: what separates candidates (bash, zsh, elvish).
    pub ifs: Option<String>,
    /// bash's line, as fjo's bash script passes it.
    pub bash: Option<BashLine>,
}

/// What bash knows about the line that its words lose: `COMP_LINE`, `COMP_POINT` (a count of
/// characters) and `COMP_WORDBREAKS`. `COMP_WORDS` splits `localhost:3000` and `--flag=value` into
/// three words each, and readline replaces only the part of the word after its last break
/// character, so fjo reads the words from the line itself ([`BashLine::words`]) and hands back
/// each candidate without the part already typed before that break ([`BashLine::read`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashLine {
    pub line: String,
    pub point: usize,
    pub wordbreaks: String,
}

impl BashLine {
    fn from_env() -> Option<Self> {
        let line = std::env::var("_FJO_COMP_LINE").ok()?;
        let point = std::env::var("_FJO_COMP_POINT").ok()?.parse().ok()?;
        let wordbreaks = std::env::var("_FJO_COMP_WORDBREAKS").ok()?;
        Some(Self { line, point, wordbreaks })
    }

    /// The words up to the cursor, as the shell will read them when the line runs: split at
    /// unquoted whitespace, quotes removed, a backslash taking the next character (inside double
    /// quotes only before `$`, `` ` ``, `"`, `\\` or a newline, as bash reads it); an unclosed
    /// quote runs to the cursor. The last word is the one being completed, empty after a space.
    pub fn words(&self) -> Vec<String> {
        self.read().words
    }

    /// The line up to the cursor. `COMP_POINT` counts characters, not bytes, in a multibyte
    /// locale (bash 4.3 and later), so it is counted in characters here; past the end, it is the
    /// whole line.
    fn typed(&self) -> &str {
        match self.line.char_indices().nth(self.point) {
            Some((at, _)) => &self.line[..at],
            None => &self.line,
        }
    }

    /// [`BashLine::words`], and how much of the last word readline keeps when it inserts a
    /// completion: up to and including the last break character it would break the raw line at
    /// (an unquoted, unescaped `:`, `=` or `@`), or, inside a quote still open, what came before
    /// that quote. Found while reading the raw line, so `kind\:b` and `"kind:"b` keep nothing.
    fn read(&self) -> Read {
        let breaks =
            |c: char| !c.is_whitespace() && c != '"' && c != '\'' && self.wordbreaks.contains(c);
        let mut words = Vec::new();
        let mut word = String::new();
        // Where in `word` readline's own word starts: after the last break.
        let mut kept = 0;
        let mut quote: Option<(char, usize)> = None;
        let mut chars = self.typed().chars().peekable();
        while let Some(c) = chars.next() {
            match (quote.map(|(q, _)| q), c) {
                (Some(q), c) if c == q => quote = None,
                (Some('"'), '\\') => match chars.peek() {
                    Some(&next) if matches!(next, '$' | '`' | '"' | '\\' | '\n') => {
                        word.push(next);
                        chars.next();
                    }
                    _ => word.push('\\'),
                },
                (None, '\\') => word.extend(chars.next()),
                (Some(_), c) => word.push(c),
                (None, '\'' | '"') => quote = Some((c, word.len())),
                (None, c) if c.is_whitespace() => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    kept = 0;
                }
                (None, c) => {
                    word.push(c);
                    if breaks(c) {
                        kept = word.len();
                    }
                }
            }
        }
        let kept = quote.map_or(kept, |(_, at)| at);
        let within = match quote {
            None => Within::Bare,
            Some(('"', _)) => Within::Double,
            Some(_) => Within::Single,
        };
        words.push(word);
        Read { words, kept, within }
    }
}

impl Protocol {
    fn from_env() -> Self {
        Self {
            index: std::env::var("_CLAP_COMPLETE_INDEX").ok().and_then(|i| i.parse().ok()),
            ifs: std::env::var("_CLAP_IFS").ok(),
            bash: BashLine::from_env(),
        }
    }
}

/// bash's line, read: the words, and how many bytes of the last one readline keeps.
struct Read {
    words: Vec<String>,
    kept: usize,
    within: Within,
}

/// Where in a line of bash the cursor is, and so how what is inserted there is quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Within {
    Bare,
    /// Double quotes still open.
    Double,
    /// Single quotes still open.
    Single,
}

/// Answer for `argv` (`fjo -- <words>`, as the script runs it) into `out`. With no words, the
/// registration script itself, so `source <(FJO_COMPLETE=bash fjo)` works too.
pub fn respond(
    shell: Shell,
    argv: &[OsString],
    protocol: &Protocol,
    cwd: Option<&std::path::Path>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let mut words: Vec<OsString> = match argv.iter().position(|a| a == "--") {
        Some(at) => argv[at + 1..].to_vec(),
        None => Vec::new(),
    };
    if words.is_empty() {
        return super::write_dynamic(shell, out);
    }
    if let (Shell::Bash, Some(line)) = (shell, &protocol.bash) {
        let Read { words, kept, within } = line.read();
        let index = words.len() - 1;
        let current = words.last().map_or("", String::as_str);
        let typed = current.get(..kept).unwrap_or("").to_owned();
        let words = words.into_iter().map(OsString::from).collect();
        let found = complete(shell, words, index, cwd)
            .into_iter()
            .filter_map(|c| {
                let value = c.get_value().to_str()?.strip_prefix(typed.as_str())?.to_owned();
                Some(CompletionCandidate::new(value).help(c.get_help().cloned()))
            })
            .collect::<Vec<_>>();
        return write(shell, &found, within, protocol, out);
    }
    let index = match shell {
        Shell::Bash | Shell::Zsh | Shell::Elvish => protocol.index.unwrap_or_default(),
        Shell::Fish | Shell::PowerShell => words.len() - 1,
    };
    // zsh hands over the words as they are typed, and so does fish the one being typed.
    match shell {
        Shell::Zsh => words.iter_mut().for_each(unquote),
        Shell::Fish => words.last_mut().into_iter().for_each(unquote),
        Shell::Bash | Shell::PowerShell | Shell::Elvish => {}
    }
    // zsh leaves the empty word under the cursor out of the line.
    while words.len() <= index {
        words.push(OsString::new());
    }
    let found = complete(shell, words, index, cwd);
    write(shell, &found, Within::Bare, protocol, out)
}

/// `word` as the shell reads it, its quotes and backslashes taken out: what values are matched
/// against. A quote still open runs to the end.
fn unquote(word: &mut OsString) {
    let Some(typed) = word.to_str() else { return };
    let line = BashLine { line: typed.to_owned(), point: usize::MAX, wordbreaks: String::new() };
    // One word, with no unquoted space in it; anything else is left as it came.
    if let [only] = line.words().as_slice() {
        *word = only.into();
    }
}

/// The candidates for `words[index]`, shell-agnostic, before any shell drops what it cannot
/// quote.
pub fn complete(
    shell: Shell,
    words: Vec<OsString>,
    index: usize,
    cwd: Option<&std::path::Path>,
) -> Vec<CompletionCandidate> {
    let (words, index) =
        context::expand_alias(words, index, |w| crate::cmd::alias::expand_with(w, drop));
    let tree = tree_for(words.get(..index).unwrap_or(&words));
    let ctx = Arc::new(Context::read(shell, words.clone(), index, &tree));
    // `--cwd` on the line, and from here on nothing may write or ask.
    crate::session::begin(&ctx.globals);
    crate::session::begin_inspect();
    let mut tree = sources::annotate(tree, &ctx).add(SubcommandCandidates::new(aliases));
    // Files a command reads or writes stay relative to the shell's directory, `--cwd` or not
    // (`docs/porcelain-conventions.md`); only a path naming a checkout follows `--cwd`, which
    // `sources` completes itself.
    clap_complete::engine::complete(&mut tree, words, index, cwd).unwrap_or_default()
}

/// The tree to complete `before` (the words before the cursor) against: the completion root, or
/// when they name a `fjo raw` group, the real layer-2 root of that one group.
fn tree_for(before: &[OsString]) -> Command {
    match fjo_raw::peek(before) {
        Some(fjo_raw::Peeked { group: Some(group), leaf })
            if forgejo_client::meta_types::lookup::group(forgejo_client::meta::GROUPS, group)
                .is_some() =>
        {
            crate::raw::root(Some(group), leaf)
        }
        Some(_) | None => super::root(),
    }
}

/// User aliases, offered beside the commands; never the hidden built-in `tea` ones.
fn aliases() -> Vec<CompletionCandidate> {
    sources::alias_items()
        .into_iter()
        .map(|i| CompletionCandidate::new(i.value).help(Some(i.help.into())))
        .collect()
}

/// `value` as `shell`'s script must be handed it, so that the line it is inserted in reads it back
/// as itself. A value with a control character never gets here (`sources` leaves it out).
///
/// bash and PowerShell insert a candidate as it is, so for them it is quoted here: with backslashes
/// or in the quotes `within` says are open in bash, in single quotes in PowerShell. zsh, fish and
/// elvish quote what they insert themselves.
fn for_shell(shell: Shell, value: &str, within: Within) -> std::borrow::Cow<'_, str> {
    match shell {
        Shell::Zsh | Shell::Fish | Shell::Elvish => value.into(),
        Shell::Bash => bash_word(value, within),
        Shell::PowerShell => powershell_word(value),
    }
}

/// `value` for a line of bash, at a place that is `within` quotes or not. Outside them everything
/// bash splits at, expands (`!` is its history) or ends a command with gets a backslash, and so do
/// a `~` and a `#` that start the word. Inside double quotes a backslash does for all but `!`, which
/// is put in single quotes between two pairs of them; inside single quotes only a `'` needs help.
fn bash_word(value: &str, within: Within) -> std::borrow::Cow<'_, str> {
    const SPECIAL: &str = "'\"\\`$!*?[]{};|&<>()^";
    let mut out = String::with_capacity(value.len());
    for (at, c) in value.char_indices() {
        match (within, c) {
            (Within::Single, '\'') => out.push_str(r"'\''"),
            (Within::Double, '!') => out.push_str(r#""'!'""#),
            (Within::Double, '"' | '\\' | '`' | '$') => out.extend(['\\', c]),
            (Within::Single | Within::Double, c) => out.push(c),
            (Within::Bare, c)
                if c.is_whitespace() || SPECIAL.contains(c) || (at == 0 && "~#".contains(c)) =>
            {
                out.extend(['\\', c]);
            }
            (Within::Bare, c) => out.push(c),
        }
    }
    if out == value { value.into() } else { out.into() }
}

/// `value` as one PowerShell word: bare when PowerShell reads it as itself, else single-quoted.
fn powershell_word(value: &str) -> std::borrow::Cow<'_, str> {
    let plain = !value.is_empty()
        && !value.starts_with(['@', '#', '<', '>'])
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=+%@".contains(c));
    match plain {
        true => std::borrow::Cow::Borrowed(value),
        false => forgejo_core::dry_run::powershell_quoted(value).into(),
    }
}

/// The candidates as `shell`'s script reads them: what clap's writer for that shell writes.
fn write(
    shell: Shell,
    found: &[CompletionCandidate],
    within: Within,
    protocol: &Protocol,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let ifs = protocol.ifs.as_deref().unwrap_or("\n");
    let kept = found.iter().filter_map(|c| {
        let value = for_shell(shell, c.get_value().to_str()?, within);
        let help =
            c.get_help().map(|h| h.to_string().lines().next().unwrap_or_default().to_owned());
        Some((value, help))
    });
    for (i, (value, help)) in kept.enumerate() {
        match shell {
            Shell::Bash | Shell::Elvish => {
                if i != 0 {
                    write!(out, "{ifs}")?;
                }
                write!(out, "{value}")?;
            }
            Shell::Zsh => {
                if i != 0 {
                    write!(out, "{ifs}")?;
                }
                write!(out, "{}", value.replace('\\', "\\\\").replace(':', "\\:"))?;
                if let Some(help) = help {
                    write!(out, ":{}", help.replace('\\', "\\\\"))?;
                }
            }
            Shell::Fish | Shell::PowerShell => {
                write!(out, "{value}")?;
                if let Some(help) = help {
                    write!(out, "\t{help}")?;
                }
                writeln!(out)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
