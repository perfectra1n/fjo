//! Control characters in server data, made visible before they reach a terminal.
//!
//! A title, a branch name, a username and a diff are text other people chose, and a terminal
//! *acts* on an escape sequence written to it: it retitles the window, hides or overwrites what
//! was printed, or in some terminals feeds the input queue.
//!
//! Two layers, so that no command has to remember this:
//!
//! 1. [`Guard`] wraps every stream fjo opens on a terminal: standard output, standard error and
//!    the pager ([`super::stdout`], [`super::stderr`], [`super::pager`]). Nothing but a colour
//!    code, and a link once fjo has written one itself, gets through it as an escape. This is
//!    what makes the rule hold for a view nobody thought about.
//! 2. The renderers that lay text out, or put colour in it, make the server's text visible first:
//!    tables, `--csv`, `--jq`, `--template`, JSON, and the detail views ([`shown`]). The caret
//!    form is then what gets measured, and a colour code in the output is one fjo wrote.
//!
//! Only for a terminal: a pipe and `--output`'s file get the bytes the server sent, except that a
//! pull request's text in forced colour is treated as if for a terminal, since a pager is where
//! that goes. The layers
//! are off when the user says so, with `--allow-escape-sequences` where a command has it.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::tty::Term;

/// Whether output now being rendered for `term` goes to a terminal rather than a pipe or a file.
///
/// `term` describes stdout, so a command run at a terminal with `--output` still says `tty`; what
/// it renders is the file's.
pub fn guarded(term: &Term) -> bool {
    term.tty && crate::session::dest() == super::Dest::Stdout && !crate::session::escapes_allowed()
}

/// `value` as a view should show it: every string in it [`visible`] when the view goes to a
/// terminal, and as it came otherwise.
///
/// For a view that writes the server's text next to its own colours. Done to the whole model
/// rather than field by field, so a field added to the view later is covered too.
pub fn shown<T: Serialize + DeserializeOwned>(term: &Term, value: T) -> forgejo_core::Result<T> {
    if !guarded(term) {
        return Ok(value);
    }
    let unreadable = |e: serde_json::Error| {
        forgejo_core::Error::new(forgejo_core::ErrorKind::Decode {
            pointer: "/".to_owned(),
            expected: format!("a model that reads back what it writes: {e}"),
            body_excerpt: String::new(),
        })
    };
    let json = serde_json::to_value(&value).map_err(unreadable)?;
    serde_json::from_value(visible_value(&json)).map_err(unreadable)
}

/// `text` for a view that goes to `term`: [`visible`] on a terminal, as it came otherwise.
pub fn shown_text<'a>(term: &Term, text: &'a str) -> Cow<'a, str> {
    if guarded(term) { visible(text) } else { Cow::Borrowed(text) }
}

/// `text` with control characters in caret notation: ESC is `^[`, BEL is `^G`, DEL is `^?`, and
/// what has no caret spelling, the C1 range and the marks that reorder text, is `\u{9b}`.
///
/// `\t`, `\n` and `\r\n` survive: text containing them has to remain itself, and none can
/// reprogram a terminal. A carriage return on its own is `^M`, because it moves the cursor back
/// over what the line already said.
pub fn visible(text: &str) -> Cow<'_, str> {
    replace(text, |c, out| match u32::from(c) {
        n @ 0..=0x1f => {
            out.push('^');
            out.push(char::from(b'@' + u8::try_from(n).unwrap_or(0)));
        }
        0x7f => out.push_str("^?"),
        // Writing to a `String` cannot fail.
        n => _ = write!(out, "\\u{{{n:x}}}"),
    })
}

/// [`visible`] for a serialized JSON document, which stays one: JSON already escapes C0, and
/// leaves DEL and the C1 range as they are. `\u009b` says the same string.
pub fn visible_json(json: &str) -> Cow<'_, str> {
    replace(json, |c, out| _ = write!(out, "\\u{:04x}", u32::from(c)))
}

/// `text` as [`visible`] leaves it, except that the colours fjo itself writes are kept.
///
/// A table cell mixes the two: `paint` styled it, and the words inside came from the server. Only
/// colour codes pass, and only when colour is on; the worst a hostile title can then do is colour
/// its own cell, since a reset follows it.
pub fn visible_cell<'a>(cell: &'a str, term: &Term) -> Cow<'a, str> {
    if !term.color || !cell.contains("\x1b[") {
        return visible(cell);
    }
    let mut scan = Scan { styles: true, links: false, open: false };
    let (mut out, _) = scan.run(cell.as_bytes(), true);
    if scan.open {
        out.push_str(RESET);
    }
    Cow::Owned(out)
}

const RESET: &str = "\x1b[0m";

/// A terminal stream that shows control characters instead of sending them.
///
/// It takes any bytes in any pieces: a sequence split between two writes is recognised whole, and
/// what is not UTF-8 becomes U+FFFD, since a terminal in a legacy mode may read those bytes as
/// controls. A style still open at the end of a line is closed there, so that one line cannot
/// colour the next.
///
/// Whether colour codes and links pass is asked of the session at each write, because both are
/// settled only once the configuration has been read. See [`crate::session::Escapes`].
pub struct Guard<W: io::Write> {
    inner: W,
    /// The start of a sequence, a character or a line end whose rest has not been written yet.
    held: Vec<u8>,
    open: bool,
    keep: Keep,
}

/// Which of fjo's own escapes a [`Guard`] lets through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// Colour when standard output is coloured, and links once fjo has written one.
    Session,
    /// Colour: diagnostics decide on theirs apart from standard output.
    Colours,
    /// None: there is nothing of fjo's in it.
    Nothing,
}

impl<W: io::Write> Guard<W> {
    /// A guard for what a command prints.
    pub fn new(inner: W) -> Self {
        Self::keeping(Keep::Session, inner)
    }

    /// A guard for standard error.
    pub fn diagnostics(inner: W) -> Self {
        Self::keeping(Keep::Colours, inner)
    }

    /// A guard for a body the server sent, which has no escapes of fjo's in it.
    pub fn text_only(inner: W) -> Self {
        Self::keeping(Keep::Nothing, inner)
    }

    fn keeping(keep: Keep, inner: W) -> Self {
        Self { inner, held: Vec::new(), open: false, keep }
    }

    fn pass(&mut self, last: bool) -> io::Result<()> {
        let (styles, links) = match self.keep {
            Keep::Session => {
                let ours = crate::session::escapes();
                (ours.color, ours.links)
            }
            Keep::Colours => (true, false),
            Keep::Nothing => (false, false),
        };
        let mut scan = Scan { styles, links, open: self.open };
        let (out, used) = scan.run(&self.held, last);
        self.open = scan.open;
        self.held.drain(..used);
        self.inner.write_all(out.as_bytes())
    }
}

impl<W: io::Write> io::Write for Guard<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if crate::session::escapes_allowed() {
            self.pass(true)?;
            self.inner.write_all(buf)?;
        } else {
            self.held.extend_from_slice(buf);
            self.pass(false)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pass(true)?;
        self.inner.flush()
    }
}

impl<W: io::Write> Drop for Guard<W> {
    fn drop(&mut self) {
        // The stream may be gone already, and a drop has nobody to tell.
        let _ = self.pass(true);
        if self.open {
            let _ = self.inner.write_all(RESET.as_bytes());
        }
    }
}

/// One pass over some output: what may stay an escape, and whether a style is open.
struct Scan {
    styles: bool,
    links: bool,
    open: bool,
}

/// What the bytes at some point are the start of.
enum Lead<'a> {
    /// A sequence that may pass, and whether it leaves a style open (`None`: it is no style).
    Ours(&'a str, Option<bool>),
    /// Perhaps one, but the bytes end too soon to tell.
    Unfinished,
    /// Nothing that may pass.
    Foreign,
}

impl Scan {
    /// `bytes` made safe, and how many of them that covers: all of them if `last`, and otherwise
    /// not a tail whose meaning depends on what comes next.
    fn run(&mut self, bytes: &[u8], last: bool) -> (String, usize) {
        let mut out = String::with_capacity(bytes.len() + bytes.len() / 8);
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            let plain = rest.iter().take_while(|b| matches!(b, 0x20..=0x7e | b'\t')).count();
            if plain > 0 {
                out.extend(rest[..plain].iter().map(|b| char::from(*b)));
                at += plain;
                continue;
            }
            at += match rest {
                [b'\n', ..] => {
                    if std::mem::take(&mut self.open) {
                        out.push_str(RESET);
                    }
                    out.push('\n');
                    1
                }
                [b'\r'] if !last => break,
                [b'\r', b'\n', ..] => {
                    out.push('\r');
                    1
                }
                [0x1b, ..] => match self.lead(rest) {
                    Lead::Ours(code, open) => {
                        out.push_str(code);
                        self.open = open.unwrap_or(self.open);
                        code.len()
                    }
                    Lead::Unfinished if !last => break,
                    Lead::Unfinished | Lead::Foreign => {
                        out.push_str("^[");
                        1
                    }
                },
                _ => match character(rest) {
                    Ok(c) => {
                        out.push_str(&visible(c));
                        c.len()
                    }
                    Err(None) if !last => break,
                    Err(bad) => {
                        out.push(char::REPLACEMENT_CHARACTER);
                        bad.unwrap_or(rest.len())
                    }
                },
            };
        }
        (out, at)
    }

    /// What the ESC that `bytes` begins with is the start of.
    fn lead<'a>(&self, bytes: &'a [u8]) -> Lead<'a> {
        const LINK: &[u8] = b"\x1b]8;;";
        /// Longer than any style, and than any link worth waiting for.
        const LONGEST_STYLE: usize = 32;
        const LONGEST_LINK: usize = 8192;

        if self.styles && (bytes.len() < 2 || bytes[1] == b'[') {
            let params = bytes.iter().skip(2).take_while(|b| matches!(b, b'0'..=b'9' | b';'));
            let end = 2 + params.count();
            return match bytes.get(end) {
                None if end <= LONGEST_STYLE => Lead::Unfinished,
                Some(b'm') => match std::str::from_utf8(&bytes[..=end]) {
                    Ok(code) => style_leaves_open(&code[2..end])
                        .map_or(Lead::Foreign, |open| Lead::Ours(code, Some(open))),
                    Err(_) => Lead::Foreign,
                },
                _ => Lead::Foreign,
            };
        }
        if self.links {
            if bytes.len() < LINK.len() {
                return if LINK.starts_with(bytes) { Lead::Unfinished } else { Lead::Foreign };
            }
            if bytes.starts_with(LINK) {
                let url = bytes[LINK.len()..].iter().take_while(|b| !b.is_ascii_control()).count();
                let end = LINK.len() + url;
                return match &bytes[end..] {
                    [] | [0x1b] if url <= LONGEST_LINK => Lead::Unfinished,
                    [0x1b, b'\\', ..] => std::str::from_utf8(&bytes[..end + 2])
                        .map_or(Lead::Foreign, |link| Lead::Ours(link, None)),
                    _ => Lead::Foreign,
                };
            }
        }
        Lead::Foreign
    }
}

/// The character `bytes` starts with. Otherwise how many bytes are not one, or `None` when they
/// may yet become one.
fn character(bytes: &[u8]) -> Result<&str, Option<usize>> {
    // No character is longer than four bytes.
    let window = &bytes[..bytes.len().min(4)];
    let (valid, bad) = match std::str::from_utf8(window) {
        Ok(text) => (text, None),
        Err(e) => {
            (std::str::from_utf8(&window[..e.valid_up_to()]).unwrap_or_default(), e.error_len())
        }
    };
    match valid.chars().next() {
        Some(c) => Ok(&valid[..c.len_utf8()]),
        None => Err(bad),
    }
}

/// Whether an SGR sequence with these parameters leaves a style open, if it only chooses a
/// colour, bold, dim, italic or underline, or takes one of those back.
///
/// Conceal and blink are not in the list.
fn style_leaves_open(params: &str) -> Option<bool> {
    let mut open = false;
    let mut codes = params.split(';').map(|n| if n.is_empty() { Some(0) } else { n.parse().ok() });
    while let Some(code) = codes.next() {
        let code: u8 = code?;
        open = match code {
            0 => false,
            1..=4 | 22..=24 | 30..=37 | 39..=47 | 49 | 90..=97 | 100..=107 => true,
            38 | 48 => {
                let components = match codes.next()?? {
                    5 => 1,
                    2 => 3,
                    _ => return None,
                };
                for _ in 0..components {
                    codes.next()??;
                }
                true
            }
            _ => return None,
        };
    }
    Some(open)
}

/// Every string in `value` made [`visible`]: what a template is given, so that the only escapes
/// in its result are the ones its own functions wrote.
pub fn visible_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(visible(s).into_owned()),
        Value::Array(items) => items.iter().map(visible_value).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), visible_value(v)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
}

/// Whether `c` steers a terminal rather than being text: a control character, or a mark that
/// changes the direction text is shown in, so that a line reads as something it does not say. The
/// joiners (U+200C, U+200D) are part of how some scripts and emoji are written.
pub fn steers(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn replace(text: &str, spell: impl Fn(char, &mut String)) -> Cow<'_, str> {
    if !text.chars().any(steers) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let harmless = match c {
            '\t' | '\n' => true,
            '\r' => chars.peek() == Some(&'\n'),
            c => !steers(c),
        };
        if harmless {
            out.push(c);
        } else {
            spell(c, &mut out);
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "a\x1b]0;owned\x07b\x1b[2J\u{9b}2Jc\x7f\rd";

    #[test]
    fn control_characters_become_visible_text() {
        assert_eq!(visible(HOSTILE), "a^[]0;owned^Gb^[[2J\\u{9b}2Jc^?^Md");
    }

    /// Bug this prevents: a name that reads as another, since a mark in it shows the rest from
    /// right to left.
    #[test]
    fn marks_that_reorder_text_become_visible_and_joiners_stay() {
        assert_eq!(
            visible("a\u{202e}b\u{2066}c\u{200f}\u{61c}"),
            "a\\u{202e}b\\u{2066}c\\u{200f}\\u{61c}"
        );
        let joined = "\u{1f469}\u{200d}\u{1f4bb} \u{646}\u{200c}\u{647}";
        assert!(matches!(visible(joined), Cow::Borrowed(_)));
        let mut out = Vec::new();
        io::Write::write_all(&mut Guard::text_only(&mut out), "x\u{202e}y".as_bytes()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "x\\u{202e}y");
    }

    /// Bug this prevents: `^I` and `^M` all over a file with tabs or Windows line endings, in
    /// order to defend against the rare hostile one.
    #[test]
    fn tabs_and_line_ends_survive() {
        let ordinary = "+\tindented\r\n-\tremoved\n";
        assert!(matches!(visible(ordinary), Cow::Owned(s) if s == ordinary));
        assert!(matches!(visible("plain ü 日本"), Cow::Borrowed(_)));
    }

    #[test]
    fn json_stays_json_and_says_the_same_string() {
        let doc = serde_json::json!({ "t": HOSTILE });
        let shown = visible_json(&doc.to_string()).into_owned();
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), doc);
    }

    #[test]
    fn a_cell_keeps_the_colours_fjo_wrote_and_nothing_else() {
        let mut term = Term::tty(80);
        term.color = true;
        let green = "\x1b[32mopen\x1b[0m";
        assert_eq!(visible_cell(green, &term), green);
        // Concealed text, a cursor move, a link: none is a style fjo writes.
        assert_eq!(visible_cell("\x1b[8mx", &term), "^[[8mx");
        assert_eq!(visible_cell("\x1b[2Jx\x1b[31m", &term), "^[[2Jx\x1b[31m\x1b[0m");
        assert_eq!(visible_cell("\x1b]8;;http://e\x1b\\x", &term), "^[]8;;http://e^[\\x");
        // Without colour no escape is fjo's.
        term.color = false;
        assert_eq!(visible_cell("\x1b[32mx", &term), "^[[32mx");
    }

    /// A label is painted in its own colour, which is a true-colour code.
    #[test]
    fn a_cell_keeps_a_labels_own_colour() {
        let mut term = Term::tty(80);
        term.color = true;
        let label = "\x1b[38;2;225;29;33mbug\x1b[0m";
        assert_eq!(visible_cell(label, &term), label);
        assert_eq!(visible_cell("\x1b[38;2;1mx", &term), "^[[38;2;1mx");
    }

    /// What `bytes` come to through a guard, written `size` at a time.
    fn through(keep: Keep, bytes: &[u8], size: usize) -> String {
        use io::Write;
        let mut out = Vec::new();
        let mut guard = Guard::keeping(keep, &mut out);
        for piece in bytes.chunks(size) {
            guard.write_all(piece).unwrap();
        }
        drop(guard);
        String::from_utf8(out).expect("a guard writes UTF-8")
    }

    /// Bug this prevents: a sequence recognised only when it arrives in one write, so a body
    /// streamed in pieces, or a `write!` of several arguments, gets half of one through.
    #[test]
    fn a_guard_says_the_same_however_the_bytes_are_cut() {
        let bytes = [
            HOSTILE.as_bytes(),
            b"\x1b[36;1mblue\x1b[8mhid\x1b[0m\r\n\x1b[31mopen\nnext \xff\xe6\x97 \r",
            "日本 \x1b]8;;http://e\x1b\\link\x1b[".as_bytes(),
        ]
        .concat();
        let colours = "a^[]0;owned^Gb^[[2J\\u{9b}2Jc^?^Md\x1b[36;1mblue^[[8mhid\x1b[0m\r\n\
                       \x1b[31mopen\x1b[0m\nnext \u{fffd}\u{fffd} ^M日本 ^[]8;;http://e^[\\link^[[";
        let nothing = colours.replace('\x1b', "^[").replace("open^[[0m", "open");
        for size in 1..=bytes.len() {
            assert_eq!(through(Keep::Colours, &bytes, size), colours, "by {size}");
            assert_eq!(through(Keep::Nothing, &bytes, size), nothing, "by {size}");
        }
    }

    /// A style left open at the end is closed: the shell's prompt is not the server's to colour.
    #[test]
    fn a_guard_closes_the_style_it_was_left_with() {
        assert_eq!(through(Keep::Colours, b"\x1b[31mred", 1), "\x1b[31mred\x1b[0m");
    }

    /// Links pass once fjo has written one, colours when colour is on, and everything when the
    /// user asked for it.
    #[test]
    fn a_guard_follows_the_session() {
        use crate::global::GlobalOpts;
        let link = "\x1b]8;;http://e/a;b\x1b\\text\x1b]8;;\x1b\\";
        let all = format!("{link}\x1b[31mx\x1b[0m\x1b[2J");
        crate::session::begin(&GlobalOpts::default());
        crate::session::set_color(Some(false));
        let bytes = all.as_bytes();
        assert_eq!(through(Keep::Session, bytes, 3), visible(&all));
        crate::session::set_color(Some(true));
        crate::session::note_link();
        assert_eq!(through(Keep::Session, bytes, 3), format!("{link}\x1b[31mx\x1b[0m^[[2J"));
        crate::session::allow_escapes();
        assert_eq!(through(Keep::Session, bytes, 3), all);
        crate::session::begin(&GlobalOpts::default());
    }

    #[test]
    fn every_style_the_template_language_has_is_one_a_cell_keeps() {
        let mut term = Term::tty(80);
        term.color = true;
        for name in super::super::color::STYLE_NAMES {
            let style = super::super::color::style_by_name(name).unwrap();
            let painted = super::super::color::paint(&term, style, "x");
            assert_eq!(visible_cell(&painted, &term), painted, "{name}");
        }
        let header = super::super::color::paint(&term, super::super::color::header_style(), "x");
        assert_eq!(visible_cell(&header, &term), header);
    }
}
