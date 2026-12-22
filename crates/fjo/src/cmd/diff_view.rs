//! Showing a diff: exact for a pipe or a file, and for eyes with escape sequences defanged, then
//! coloured.
//!
//! Shared by `fjo pr diff` and `fjo commit diff`, and its [`Look`] by every view that prints a
//! file's name or lines.
//!
//! # Why the sanitising is on by default
//!
//! A diff is *attacker-controlled text*. Anyone who can open a pull request or push a commit
//! chooses its contents, and a terminal interprets what is written to it: an ESC sequence in a hunk
//! can change the window title, switch the character set, hide subsequent output, redefine what the
//! cursor is doing, or in some terminals stuff characters into the input queue. `gh` neutralises
//! them for this reason and it is a security convention rather than a formatting preference, so
//! `fjo` matches it: control characters are rendered as caret notation (`^[`), and only
//! `--allow-escape-sequences` turns that off.
//!
//! That is for a diff somebody looks at: on a terminal, or coloured (`--color always | less -R`
//! is a terminal all the same). A diff in a pipe or a file is for `git apply`, which needs the
//! bytes git wrote, a lone carriage return and text that is not UTF-8 included; there it is
//! copied, not even decoded.
//!
//! Tabs and line ends, Windows ones included, are left alone — a diff of a file containing tabs
//! must still be a diff of a file containing tabs, and none of them can reprogram a terminal.
//!
//! Colour follows the **global** `--color` flag; no command declares its own.
//!
//! # Parts of a diff
//!
//! [`DiffFilterArgs`] (`--path`, `--exclude`, `--name-only`, `--name-status`, `--stat`) is the same
//! on every command that shows a diff. The diff is split into [`files`], still in the bytes it came
//! in, so what is kept still applies. A summary is made from the diff too, so it never disagrees
//! with it.

use std::borrow::Cow;
use std::io::Write;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::http::transport::ByteStream;
use forgejo_core::http::{Accept, Request};
use futures::StreamExt;

use crate::args::PathGlob;
use crate::cmd::support::Emit;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::output::escape;
use crate::runtime::Runtime;

/// The `{diffType}` the `.diff`/`.patch` routes take: a diff for reading, or with `--patch` a `git
/// format-patch` mail for `git am`.
pub fn kind(patch: bool) -> &'static str {
    if patch { "patch" } else { "diff" }
}

/// Print the diff or patch `request` is answered with, or the parts of it `how` asks for.
pub async fn show(
    rt: &Runtime,
    emit: &mut Emit,
    request: Request,
    how: &DiffFilterArgs,
    look: Look,
) -> Result<()> {
    // Not a generated method, which answers with a `String`: a diff is bytes.
    let request = request.scope("read:repository").accept(Accept::Text);
    let (_, mut body) = rt.client().bytes(request).await?;
    let mut out = emit.whole()?;
    if how.is_whole() {
        copy(&mut body, &mut out, look).await?;
    } else {
        let mut diff = Vec::new();
        while let Some(chunk) = body.next().await {
            diff.extend_from_slice(&chunk?);
        }
        out.write_all(&reduced(&diff, how, look))?;
    }
    Ok(out.finish()?)
}

/// Write `body` to `out` as it arrives: byte for byte, or [`render`]ed line by line, for which only
/// the line still arriving is held.
async fn copy(body: &mut ByteStream, out: &mut impl Write, look: Look) -> Result<()> {
    let mut held = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if look.is_exact() {
            out.write_all(&chunk)?;
            continue;
        }
        let Some(end) = chunk.iter().rposition(|b| *b == b'\n') else {
            held.extend_from_slice(&chunk);
            continue;
        };
        let (lines, rest) = chunk.split_at(end + 1);
        held.extend_from_slice(lines);
        out.write_all(render(&String::from_utf8_lossy(&held), look).as_bytes())?;
        held.clear();
        held.extend_from_slice(rest);
    }
    out.write_all(render(&String::from_utf8_lossy(&held), look).as_bytes())?;
    Ok(())
}

/// How text from a change is written: for eyes, or as it is.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    /// Control characters are made visible.
    visible: bool,
    term: Term,
}

impl Look {
    /// For a terminal or in colour, control characters are made visible unless the user allowed
    /// them. `term` is what the output is drawn for ([`Emit::term`]), so a file counts as coloured
    /// only when colour was asked for.
    pub fn new(term: &Term, allow_escapes: bool) -> Self {
        let visible = !allow_escapes && (term.color || escape::guarded(term));
        Self { visible, term: *term }
    }

    /// Whether what is written is what was received, byte for byte.
    fn is_exact(self) -> bool {
        !self.visible && !self.term.color
    }

    pub fn text(self, text: &str) -> Cow<'_, str> {
        if self.visible { escape::visible(text) } else { Cow::Borrowed(text) }
    }
}

/// Sanitise, then colourise if colour is on.
///
/// In that order, deliberately: colourising first and sanitising afterwards would mangle the SGR
/// codes we had just added.
fn render(diff: &str, look: Look) -> String {
    let (safe, term) = (look.text(diff), &look.term);
    if !term.color {
        return safe.into_owned();
    }
    let add = style_by_name("green").unwrap_or_default();
    let remove = style_by_name("red").unwrap_or_default();
    let meta = style_by_name("cyan").unwrap_or_default();
    let mut out = String::with_capacity(safe.len() + safe.len() / 8);
    for line in safe.split_inclusive('\n') {
        // `+++`/`---` before `+`/`-`: a file header starts with the same character as an added
        // or removed line, and testing it second would colour every header as a hunk line.
        let meta_line = line.starts_with("+++")
            || line.starts_with("---")
            || line.starts_with("@@")
            || line.starts_with("diff ")
            || line.starts_with("index ");
        let style = if meta_line {
            Some(meta)
        } else if line.starts_with('+') {
            Some(add)
        } else if line.starts_with('-') {
            Some(remove)
        } else {
            None
        };
        match style {
            // Painting the line *without* its newline, so the reset lands before the break rather
            // than after it — a coloured newline leaves the background set for the next line in
            // some terminals.
            Some(s) => {
                let (text, tail) = line.split_at(line.trim_end_matches('\n').len());
                out.push_str(&paint(term, s, text));
                out.push_str(tail);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// `--path`, `--exclude` and the summary switches, shared by `fjo pr diff` and `fjo commit diff`.
///
/// None of them applies to `--patch`: a patch's per-commit headers cannot be split by file.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct DiffFilterArgs {
    /// Only files matching: a file, a directory/, or a glob such as '*.rs' or 'src/**/mod.rs'.
    /// Repeatable
    #[arg(long = "path", value_name = "PATTERN", conflicts_with = "patch")]
    pub paths: Vec<PathGlob>,

    /// Leave out files matching PATTERN (written like --path). Repeatable
    #[arg(long, value_name = "PATTERN", conflicts_with = "patch")]
    pub exclude: Vec<PathGlob>,

    /// List the changed file names instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub name_only: bool,

    /// List the changed files with A, M, D, R or C instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub name_status: bool,

    /// Lines added and removed per file, and the total, instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub stat: bool,
}

impl DiffFilterArgs {
    /// Which shape of output the switches ask for.
    pub fn summary(&self) -> Summary {
        if self.name_only {
            Summary::NameOnly
        } else if self.name_status {
            Summary::NameStatus
        } else if self.stat {
            Summary::Stat
        } else {
            Summary::Diff
        }
    }

    /// Whether they ask for the diff as it is.
    pub fn is_whole(&self) -> bool {
        self.summary() == Summary::Diff && self.filter().is_empty()
    }

    /// The path filter the flags describe.
    pub fn filter(&self) -> PathFilter {
        PathFilter::new(&self.paths, &self.exclude)
    }
}

/// The parts of `diff` that `how` asks for, or a summary of them: what [`show`] prints when the
/// diff is not wanted whole.
fn reduced(diff: &[u8], how: &DiffFilterArgs, look: Look) -> Vec<u8> {
    let filter = how.filter();
    let kept: Vec<FileDiff<'_>> = files(diff).into_iter().filter(|f| filter.keeps(f)).collect();
    match how.summary() {
        Summary::Diff => {
            let text: Vec<u8> = kept.iter().flat_map(|f| f.text).copied().collect();
            match look.is_exact() {
                true => text,
                false => render(&String::from_utf8_lossy(&text), look).into_bytes(),
            }
        }
        Summary::NameOnly => {
            kept.iter().map(|f| format!("{}\n", quoted(&f.new_path))).collect::<String>().into()
        }
        Summary::NameStatus => kept.iter().map(name_status).collect::<String>().into(),
        Summary::Stat => stat(&kept, &look.term).into(),
    }
}

/// How a file changed, as `git diff --name-status` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

impl Change {
    /// The `--name-status` letter.
    pub fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Renamed => 'R',
            Self::Copied => 'C',
        }
    }
}

/// One file's section of a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff<'a> {
    /// The path before the change (the same as `new_path` unless renamed or copied), unquoted.
    pub old_path: String,
    /// The path after the change (the old one, for a deleted file), unquoted.
    pub new_path: String,
    pub change: Change,
    /// A binary file: no line counts.
    pub binary: bool,
    /// The section, from its `diff --git` line up to the next one, in the bytes it came in.
    pub text: &'a [u8],
    pub added: usize,
    pub removed: usize,
}

/// Split a unified `git diff` at each `diff --git a/X b/Y`, reading each section's paths, change
/// and line counts. Text before the first header (there is none in a plain diff) is dropped.
pub fn files(diff: &[u8]) -> Vec<FileDiff<'_>> {
    let mut starts: Vec<usize> = Vec::new();
    let mut at = 0;
    for line in diff.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(at);
        }
        at += line.len();
    }
    let ends = starts.iter().skip(1).copied().chain([diff.len()]);
    starts.iter().zip(ends).map(|(&start, end)| section(&diff[start..end])).collect()
}

/// One section's paths, change and counts.
fn section(text: &[u8]) -> FileDiff<'_> {
    let mut lines = text.split(|b| *b == b'\n');
    let header = String::from_utf8_lossy(lines.next().unwrap_or_default());
    let (old_path, new_path) = header_paths(header.trim_start_matches("diff --git "));
    let mut file = FileDiff {
        old_path,
        new_path,
        change: Change::Modified,
        binary: false,
        text,
        added: 0,
        removed: 0,
    };
    let mut in_hunk = false;
    for line in lines {
        if in_hunk {
            match line.first() {
                Some(b'+') => file.added += 1,
                Some(b'-') => file.removed += 1,
                _ => {}
            }
            continue;
        }
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        if line.starts_with("@@") {
            in_hunk = true;
        } else if line.starts_with("new file mode") {
            file.change = Change::Added;
        } else if line.starts_with("deleted file mode") {
            file.change = Change::Deleted;
        } else if let Some(p) = line.strip_prefix("rename from ") {
            file.change = Change::Renamed;
            file.old_path = unquote_path(p);
        } else if let Some(p) = line.strip_prefix("copy from ") {
            file.change = Change::Copied;
            file.old_path = unquote_path(p);
        } else if let Some(p) =
            line.strip_prefix("rename to ").or_else(|| line.strip_prefix("copy to "))
        {
            file.new_path = unquote_path(p);
        } else if let Some(p) = line.strip_prefix("--- ").filter(|p| *p != "/dev/null") {
            file.old_path = strip_side(&marker_path(p), "a/");
        } else if let Some(p) = line.strip_prefix("+++ ").filter(|p| *p != "/dev/null") {
            file.new_path = strip_side(&marker_path(p), "b/");
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.binary = true;
        }
    }
    match file.change {
        Change::Added => file.old_path = file.new_path.clone(),
        Change::Deleted => file.new_path = file.old_path.clone(),
        Change::Modified | Change::Renamed | Change::Copied => {}
    }
    file
}

/// `a/X b/Y` from a `diff --git` header. When both sides name the same path (every change but a
/// rename or copy, whose own lines override this) the split is unambiguous even with spaces in
/// the path; otherwise it is at the first ` b/`.
fn header_paths(rest: &str) -> (String, String) {
    let rest = rest.trim();
    let sides = |old: &str, new: &str| {
        (strip_side(&unquote_path(old), "a/"), strip_side(&unquote_path(new.trim()), "b/"))
    };
    // A quoted first path (`"a/caf\303\251" "b/caf\303\251"`, or one quoted and one not).
    if rest.starts_with('"')
        && let Some((first, second)) = quoted_token(rest)
    {
        return sides(first, second);
    }
    // `a/plain "b/quoted"`: the second is quoted.
    if let Some(at) = rest.find(" \"b/") {
        return sides(&rest[..at], &rest[at..]);
    }
    // `a/P b/P`: the two halves around the space.
    let half = rest.len() / 2;
    if let (Some(old), Some(new)) = (rest.get(..half), rest.get(half..))
        && new.starts_with(" b/")
        && old.strip_prefix("a/") == new.strip_prefix(" b/")
    {
        return sides(old, new);
    }
    match rest.find(" b/") {
        Some(at) => sides(&rest[..at], &rest[at..]),
        None => (unquote_path(rest), unquote_path(rest)),
    }
}

/// The leading `"..."` token of `text` (escapes honoured) and what follows it.
fn quoted_token(text: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some((&text[..=i], &text[i + 1..])),
            _ => escaped = false,
        }
    }
    None
}

/// `path` without the `a/` or `b/` git puts before it.
fn strip_side(path: &str, side: &str) -> String {
    path.strip_prefix(side).unwrap_or(path).to_owned()
}

/// `--path` and `--exclude`: a file is kept when either of its paths matches a `--path` (or
/// there is none) and neither matches an `--exclude`. An exclusion wins.
#[derive(Debug, Clone, Default)]
pub struct PathFilter {
    include: Vec<PathGlob>,
    exclude: Vec<PathGlob>,
}

impl PathFilter {
    pub fn new(include: &[PathGlob], exclude: &[PathGlob]) -> Self {
        Self { include: include.to_vec(), exclude: exclude.to_vec() }
    }

    /// Whether the filter keeps everything.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    pub fn keeps(&self, f: &FileDiff<'_>) -> bool {
        let hits = |globs: &[PathGlob]| {
            globs.iter().any(|g| g.matches(&f.old_path) || g.matches(&f.new_path))
        };
        (self.include.is_empty() || hits(&self.include)) && !hits(&self.exclude)
    }
}

/// What to print instead of the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Summary {
    /// The diff itself.
    Diff,
    /// One path per line.
    NameOnly,
    /// `M<TAB>path`, and `R<TAB>old<TAB>new` for a rename or copy.
    NameStatus,
    /// `git diff --stat`: ` path | 12 +++---`, then the totals.
    Stat,
}

/// The widest a `--stat` bar grows; longer changes are scaled down to it.
const STAT_BAR: usize = 40;

/// A path as `git diff --name-only` prints it: one with a control character, a quote or a
/// backslash in it is in double quotes, those escaped, so no path forges a row, a column or an
/// escape sequence.
pub fn quoted(path: &str) -> String {
    if !path.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
        return path.to_owned();
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let mut bytes = [0; 4];
                for b in c.encode_utf8(&mut bytes).bytes() {
                    out.push_str(&format!("\\{b:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn name_status(f: &FileDiff<'_>) -> String {
    let (letter, new) = (f.change.letter(), quoted(&f.new_path));
    match f.change {
        Change::Renamed | Change::Copied => format!("{letter}\t{}\t{new}\n", quoted(&f.old_path)),
        Change::Added | Change::Deleted | Change::Modified => format!("{letter}\t{new}\n"),
    }
}

/// `git diff --stat`'s shape: one row per file, names padded to one column, counts right-aligned,
/// a bar of `+` and `-` scaled to at most [`STAT_BAR`], then ` N files changed, …`.
fn stat(files: &[FileDiff<'_>], term: &Term) -> String {
    // Nothing changed (or nothing left after the filters): git prints no totals line either.
    if files.is_empty() {
        return String::new();
    }
    let names: Vec<String> = files
        .iter()
        .map(|f| {
            let new = quoted(&f.new_path);
            match f.change {
                Change::Renamed | Change::Copied => format!("{} => {new}", quoted(&f.old_path)),
                Change::Added | Change::Deleted | Change::Modified => new,
            }
        })
        .collect();
    let name_width = names.iter().map(|n| unicode_width::UnicodeWidthStr::width(n.as_str())).max();
    let name_width = name_width.unwrap_or(0);
    let most = files.iter().map(|f| f.added + f.removed).max().unwrap_or(0);
    // Wide enough for the largest count, and for `Bin` when a binary file is listed.
    let bin = if files.iter().any(|f| f.binary) { "Bin".len() } else { 0 };
    let count_width = most.to_string().len().max(bin);
    let add = style_by_name("green").unwrap_or_default();
    let remove = style_by_name("red").unwrap_or_default();
    let mut out = String::new();
    for (f, name) in files.iter().zip(&names) {
        let pad = name_width - unicode_width::UnicodeWidthStr::width(name.as_str());
        out.push_str(&format!(" {name}{} | ", " ".repeat(pad)));
        if f.binary {
            out.push_str(&format!("{:>count_width$}\n", "Bin"));
            continue;
        }
        let total = f.added + f.removed;
        let (plus, minus) = scaled(f.added, f.removed, most);
        out.push_str(&format!("{total:>count_width$}"));
        if total > 0 {
            out.push(' ');
            out.push_str(&paint(term, add, &"+".repeat(plus)));
            out.push_str(&paint(term, remove, &"-".repeat(minus)));
        }
        out.push('\n');
    }
    out.push_str(&totals(files));
    out
}

/// A file's bar, scaled so the largest change in the set is [`STAT_BAR`] wide; a non-zero side
/// never rounds away to nothing.
fn scaled(added: usize, removed: usize, most: usize) -> (usize, usize) {
    if most <= STAT_BAR {
        return (added, removed);
    }
    let scale = |n: usize| if n == 0 { 0 } else { (n * STAT_BAR / most).max(1) };
    (scale(added), scale(removed))
}

/// ` 3 files changed, 10 insertions(+), 2 deletions(-)`, leaving out a zero side as git does,
/// and, as git does, naming both at zero when nothing was added or removed (a pure rename).
fn totals(files: &[FileDiff<'_>]) -> String {
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let added: usize = files.iter().map(|f| f.added).sum();
    let removed: usize = files.iter().map(|f| f.removed).sum();
    let mut line = format!(" {}", plural(files.len(), "file changed", "files changed"));
    if added > 0 || removed == 0 {
        line.push_str(&format!(", {}", plural(added, "insertion(+)", "insertions(+)")));
    }
    if removed > 0 || added == 0 {
        line.push_str(&format!(", {}", plural(removed, "deletion(-)", "deletions(-)")));
    }
    line.push('\n');
    line
}

/// The path of a `---`/`+++` line, as git writes it after the marker: exactly one trailing tab
/// taken off (git ends the line with one when the path has a space), then [`unquote_path`].
pub fn marker_path(raw: &str) -> String {
    unquote_path(raw.strip_suffix('\t').unwrap_or(raw))
}

/// A path as git writes it in a diff header, unquoted.
///
/// git wraps a path with unusual bytes in double quotes and C-escapes it (`core.quotePath`):
/// `"caf\303\251.txt"` is `café.txt`, and `\t`, `\n`, `\"`, `\\` are what they say. An unquoted
/// path is returned as it is. Bytes that do not form UTF-8 are replaced, never dropped.
pub fn unquote_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => bytes.push(b'\n'),
            Some('t') => bytes.push(b'\t'),
            Some('r') => bytes.push(b'\r'),
            Some('a') => bytes.push(0x07),
            Some('b') => bytes.push(0x08),
            Some('f') => bytes.push(0x0c),
            Some('v') => bytes.push(0x0b),
            Some(d @ '0'..='7') => {
                let mut value = d.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|n| n.to_digit(8)) {
                        Some(next) => {
                            value = value * 8 + next;
                            chars.next();
                        }
                        None => break,
                    }
                }
                bytes.push(u8::try_from(value).unwrap_or(u8::MAX));
            }
            Some(other) => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A diff as a colourless terminal shows it.
    fn sanitize(text: &str, allow: bool) -> String {
        render(text, Look::new(&Term::tty(80), allow))
    }

    /// **The security test.** A pull request's diff is text an untrusted contributor chose, and a
    /// terminal executes escape sequences written to it — window title, character set, hidden
    /// output. `gh` neutralises them; so must we, by default and without being asked.
    #[test]
    fn escape_sequences_are_neutralised_by_default() {
        let hostile = "+\x1b]0;you have been owned\x07\n+\x1b[2Jcleared\n";
        let safe = sanitize(hostile, false);
        assert!(!safe.contains('\x1b'), "{safe:?}");
        assert!(!safe.contains('\x07'), "{safe:?}");
        assert!(safe.contains("^["), "the sequence is still legible: {safe:?}");
        // The text itself is untouched, so the reader can still see what was attempted.
        assert!(safe.contains("you have been owned"), "{safe:?}");
    }

    /// The opt-out has to actually opt out, or somebody piping to a tool that wants the raw bytes
    /// has no way through.
    #[test]
    fn allow_escape_sequences_passes_them_through() {
        let hostile = "+\x1b[31mred\x1b[0m\n";
        assert_eq!(sanitize(hostile, true), hostile);
    }

    /// Bug this prevents: sanitising tabs, which turns every indented line of a diff into `^I` and
    /// makes the output useless for the ordinary case in order to defend against the rare one.
    #[test]
    fn tabs_and_line_ends_survive() {
        let ordinary = "+\tindented\r\n-\tremoved\n";
        assert_eq!(sanitize(ordinary, false), ordinary);
    }

    /// Bug this prevents: a diff for a terminal held in memory whole, and nothing on screen until
    /// the last of it arrived. However it is cut into pieces, it looks as it does in one, and what
    /// is complete is written before the next piece is asked for.
    #[test]
    fn a_diff_for_eyes_is_written_line_by_line_as_it_arrives() {
        const DIFF: &[u8] = b"--- a/x\n-caf\xc3\xa9\r\n+\x1b[31m\xff\n@@ end";
        let color = Look::new(&Term { color: true, ..Term::tty(80) }, false);
        let whole = render(&String::from_utf8_lossy(DIFF), color);
        for size in 1..=DIFF.len() {
            let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = std::sync::Arc::clone(&out);
            let mut sent = 0;
            let pieces = DIFF.chunks(size).map(move |piece| {
                let lines = |bytes: &[u8]| bytes.iter().filter(|b| **b == b'\n').count();
                assert_eq!(
                    lines(&seen.lock().unwrap()),
                    lines(&DIFF[..sent]),
                    "in pieces of {size}"
                );
                sent += piece.len();
                Ok(bytes::Bytes::from_static(piece))
            });
            let mut body: ByteStream = Box::pin(futures::stream::iter(pieces));
            futures::executor::block_on(copy(&mut body, &mut Shared(out.clone()), color)).unwrap();
            assert_eq!(String::from_utf8_lossy(&out.lock().unwrap()), whole, "in pieces of {size}");
        }
    }

    struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn del_and_c1_have_a_spelling_too() {
        assert_eq!(sanitize("a\x7fb", false), "a^?b");
        assert_eq!(sanitize("a\u{9b}b", false), "a\\u{9b}b");
    }

    /// Bug this prevents: colourising before sanitising, which would strip the SGR codes we just
    /// added and produce a diff spelled `^[[32m+ added`.
    #[test]
    fn colour_is_applied_after_sanitising_not_before() {
        let term = Term { tty: true, width: 80, color: true, hyperlinks: false };
        let out = render("+added\n-removed\n", Look::new(&term, false));
        assert!(out.contains("\x1b["), "colour was requested: {out:?}");
        assert!(!out.contains("^["), "our own escapes must not be caret-escaped: {out:?}");

        // ...and with colour off there are no escapes at all.
        let plain = render("+added\n", Look::new(&Term::tty(80), false));
        assert_eq!(plain, "+added\n");
    }

    /// git's C-quoting, octal UTF-8 bytes included, comes back as the path it names.
    #[test]
    fn quoted_paths_are_unquoted() {
        assert_eq!(unquote_path(r#""caf\303\251.txt""#), "café.txt");
        assert_eq!(unquote_path(r#""a\tb\"c\\d""#), "a\tb\"c\\d");
        assert_eq!(unquote_path("plain name.txt"), "plain name.txt");
        assert_eq!(unquote_path(r#""\377""#), "\u{fffd}", "not UTF-8: replaced, not dropped");
    }

    /// git ends a `---`/`+++` path that has a space with one tab; only that one is removed.
    #[test]
    fn marker_paths_lose_one_trailing_tab() {
        assert_eq!(marker_path("b/with space.txt\t"), "b/with space.txt");
        assert_eq!(marker_path("b/tab\t\t"), "b/tab\t", "only one");
        assert_eq!(marker_path("\"b/caf\\303\\251 x.txt\"\t"), "b/café x.txt");
        assert_eq!(marker_path("b/plain"), "b/plain");
    }

    /// A diff touching five files, one of each kind `files` must tell apart.
    const MIXED: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,2 +1,3 @@
 keep
-old
+new
+more
diff --git a/docs/new.md b/docs/new.md
new file mode 100644
index 0..1
--- /dev/null
+++ b/docs/new.md
@@ -0,0 +1 @@
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 1..0
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old name.txt b/new name.txt
similarity index 90%
rename from old name.txt
rename to new name.txt
diff --git a/logo.png b/logo.png
index 1..2 100644
Binary files a/logo.png and b/logo.png differ
diff --git a/with space.txt b/with space.txt
--- a/with space.txt\t
+++ b/with space.txt\t
@@ -1 +1 @@
--- a line that looks like a header
+++ and one more
";

    fn summary<'a>(f: &'a FileDiff<'_>) -> (&'a str, &'a str, Change, bool, usize, usize) {
        (f.old_path.as_str(), f.new_path.as_str(), f.change, f.binary, f.added, f.removed)
    }

    #[test]
    fn files_reads_paths_changes_and_counts_of_every_kind() {
        let all = files(MIXED.as_bytes());
        let got: Vec<_> = all.iter().map(summary).collect();
        assert_eq!(
            got,
            [
                ("src/a.rs", "src/a.rs", Change::Modified, false, 2, 1),
                ("docs/new.md", "docs/new.md", Change::Added, false, 1, 0),
                ("gone.txt", "gone.txt", Change::Deleted, false, 0, 1),
                ("old name.txt", "new name.txt", Change::Renamed, false, 0, 0),
                ("logo.png", "logo.png", Change::Modified, true, 0, 0),
                // `---`/`+++` inside a hunk are lines, not headers.
                ("with space.txt", "with space.txt", Change::Modified, false, 1, 1),
            ]
        );
        assert_eq!(
            all.iter().map(|f| f.text).collect::<Vec<_>>().concat(),
            MIXED.as_bytes(),
            "tiled"
        );
        assert!(all[1].text.starts_with(b"diff --git a/docs/new.md"));
    }

    fn filter(paths: &[&str], exclude: &[&str]) -> PathFilter {
        let parse = |v: &[&str]| v.iter().map(|p| p.parse().unwrap()).collect::<Vec<PathGlob>>();
        PathFilter::new(&parse(paths), &parse(exclude))
    }

    fn kept(f: &PathFilter) -> Vec<String> {
        files(MIXED.as_bytes()).into_iter().filter(|d| f.keeps(d)).map(|d| d.new_path).collect()
    }

    /// Brace alternatives written as directories, in `--path` and in `--exclude`.
    #[test]
    fn brace_directory_alternatives_filter_both_ways() {
        assert_eq!(kept(&filter(&["{docs/,src/}"], &[])), ["src/a.rs", "docs/new.md"]);
        let all = kept(&filter(&[], &[]));
        let rest = kept(&filter(&[], &["{docs/,src/}"]));
        assert_eq!(rest.len(), all.len() - 2, "{rest:?}");
        assert!(!rest.iter().any(|p| p.starts_with("docs/") || p.starts_with("src/")), "{rest:?}");
        assert_eq!(kept(&filter(&[], &["{target/,vendor/}"])), all, "nothing under either");
    }

    #[test]
    fn path_filter_matches_file_dir_and_glob() {
        assert_eq!(kept(&filter(&["src/a.rs"], &[])), ["src/a.rs"]);
        assert_eq!(kept(&filter(&["docs/"], &[])), ["docs/new.md"]);
        assert_eq!(kept(&filter(&["*.txt"], &[])), ["gone.txt", "new name.txt", "with space.txt"]);
        // A rename is kept for a match on either side.
        assert_eq!(kept(&filter(&["old name.txt"], &[])), ["new name.txt"]);
        assert_eq!(kept(&filter(&[], &[])).len(), 6);
    }

    #[test]
    fn exclude_wins_over_path() {
        assert_eq!(kept(&filter(&["*.txt"], &["gone.txt"])), ["new name.txt", "with space.txt"]);
        assert_eq!(kept(&filter(&[], &["*.txt", "docs/", "*.png"])), ["src/a.rs"]);
    }

    /// `args` of `fjo pr diff`, over `diff`, as a pipe gets it.
    fn piped(diff: &[u8], args: &[&str]) -> Vec<u8> {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            how: DiffFilterArgs,
            #[arg(long)]
            patch: bool,
        }
        let argv = ["fjo"].iter().chain(args);
        let how = <Harness as clap::Parser>::parse_from(argv).how;
        assert!(!how.is_whole(), "copied as it is");
        reduced(diff, &how, Look::new(&Term::piped(), false))
    }

    fn piped_text(diff: &str, args: &[&str]) -> String {
        String::from_utf8(piped(diff.as_bytes(), args)).unwrap()
    }

    #[test]
    fn name_only_and_name_status_list_what_is_kept() {
        assert_eq!(
            piped_text(MIXED, &["--name-only", "--exclude", "logo.png"]),
            "src/a.rs\ndocs/new.md\ngone.txt\nnew name.txt\nwith space.txt\n"
        );
        assert_eq!(
            piped_text(MIXED, &["--name-status", "--exclude", "with*"]),
            "M\tsrc/a.rs\nA\tdocs/new.md\nD\tgone.txt\nR\told name.txt\tnew name.txt\n\
             M\tlogo.png\n"
        );
    }

    /// `git diff --stat`'s layout: names padded to one column, counts right-aligned, a bar, and
    /// a totals line that leaves out a zero side. Of no files at all it is empty, as git's is.
    #[test]
    fn stat_totals_match_git_stat_shape() {
        insta::assert_snapshot!(piped_text(MIXED, &["--stat"]));
        let only_added = piped_text(MIXED, &["--stat", "--path", "docs/"]);
        assert!(only_added.ends_with(" 1 file changed, 1 insertion(+)\n"), "{only_added}");
        // Nothing added or removed (a pure rename): git names both sides, at zero.
        let renamed = piped_text(MIXED, &["--stat", "--path", "new name.txt"]);
        assert!(
            renamed.ends_with(" 1 file changed, 0 insertions(+), 0 deletions(-)\n"),
            "{renamed}"
        );
        assert_eq!(piped_text(MIXED, &["--stat", "--path", "nothing"]), "");
    }

    #[test]
    fn a_large_change_scales_its_bar() {
        assert_eq!(scaled(30, 10, 40), (30, 10));
        assert_eq!(scaled(400, 0, 400), (STAT_BAR, 0));
        assert_eq!(scaled(1, 399, 400), (1, 39), "a non-zero side never rounds away");
    }

    /// Bug this prevents: a file name that forges a row, or reprograms the terminal.
    #[test]
    fn a_name_in_a_summary_is_quoted_as_git_quotes_it() {
        assert_eq!(quoted("plain café \u{1f980}.txt"), "plain café \u{1f980}.txt");
        for name in ["a\nb", "a\tb", "x\x1b[2J", "c1\u{9b}2J", "say \"hi\"", "back\\slash"] {
            let printed = quoted(name);
            assert!(!printed.chars().any(char::is_control), "{printed:?}");
            assert_eq!(unquote_path(&printed), name);
        }
        let hostile = "diff --git a/x\x1b[2J b/x\x1b[2J\n--- a/x\x1b[2J\n+++ b/x\x1b[2J\n";
        for how in ["--name-only", "--name-status", "--stat"] {
            assert!(piped_text(hostile, &[how]).contains(r#""x\033[2J""#), "{how}");
        }
    }

    /// Bug this prevents: a file picked out of a diff that no longer applies, because it was
    /// decoded on the way: its bytes are the ones that came.
    #[test]
    fn a_file_kept_is_byte_for_byte_what_came() {
        let latin1: &[u8] =
            b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-\xe9\r\n+\xe8\x1b\r\n";
        let mut both = latin1.to_vec();
        both.extend_from_slice(MIXED.as_bytes());
        assert_eq!(piped(&both, &["--path", "a"]), latin1);
        let seen = reduced(
            &both,
            &DiffFilterArgs { paths: vec!["a".parse().unwrap()], ..DiffFilterArgs::default() },
            Look::new(&Term::tty(80), false),
        );
        assert!(!seen.contains(&0x1b), "and defanged for eyes");
    }

    /// Each quoted token of a `diff --git` header is read on its own and unquoted, octal UTF-8
    /// included, whether one side or both are quoted.
    #[test]
    fn quoted_header_paths_are_read_token_by_token() {
        let both = "\"a/caf\\303\\251 x.txt\" \"b/caf\\303\\251 x.txt\"";
        let (old, new) = header_paths(both);
        assert_eq!((old.as_str(), new.as_str()), ("café x.txt", "café x.txt"));
        let (old, new) = header_paths("\"a/old\\tname\" b/new name");
        assert_eq!((old.as_str(), new.as_str()), ("old\tname", "new name"));
        let (old, new) = header_paths("a/plain \"b/caf\\303\\251\"");
        assert_eq!((old.as_str(), new.as_str()), ("plain", "café"));
        let (old, new) = header_paths("a/src/x.rs b/src/x.rs");
        assert_eq!((old.as_str(), new.as_str()), ("src/x.rs", "src/x.rs"));
    }

    /// A quoted path with a space, as git writes it: quoted, then the tab.
    #[test]
    fn a_quoted_marker_path_with_a_space_is_read_whole() {
        let diff = "diff --git \"a/caf\\303\\251 x.txt\" \"b/caf\\303\\251 x.txt\"\n\
                    --- \"a/caf\\303\\251 x.txt\"\t\n\
                    +++ \"b/caf\\303\\251 x.txt\"\t\n\
                    @@ -1 +1 @@\n-a\n+b\n";
        let f = &files(diff.as_bytes())[0];
        assert_eq!((f.old_path.as_str(), f.new_path.as_str()), ("café x.txt", "café x.txt"));
    }
}
