//! Control characters in server data, made visible before they reach a terminal.
//!
//! A title, a branch name, a username and a diff are text other people chose, and a terminal
//! *acts* on an escape sequence written to it: it retitles the window, hides or overwrites what
//! was printed, or in some terminals feeds the input queue. Every renderer that writes such text
//! to a terminal passes it through here, so the rule is one rule.
//!
//! Only for a terminal ([`guarded`]): a pipe and `--output`'s file get the bytes the server sent.
//! `fjo pr diff` and `fjo pr files` are stricter and always do it, with a flag to turn it off.

use std::borrow::Cow;
use std::fmt::Write as _;

use serde_json::Value;

use super::tty::Term;

/// Whether output now being rendered for `term` goes to a terminal rather than a pipe or a file.
///
/// `term` describes stdout, so a command run at a terminal with `--output` still says `tty`; once
/// it has opened that file, what it renders is the file's.
pub fn guarded(term: &Term) -> bool {
    term.tty && !crate::session::output_written()
}

/// `text` with control characters in caret notation: ESC is `^[`, BEL is `^G`, DEL is `^?`, and
/// the C1 range, which has no caret spelling, is `\u{9b}`.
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
/// the short SGR codes fjo uses pass, and only when colour is on; the worst a hostile title can
/// then do is colour its own cell, since a reset follows it.
pub fn visible_cell<'a>(cell: &'a str, term: &Term) -> Cow<'a, str> {
    if !term.color || !cell.contains("\x1b[") {
        return visible(cell);
    }
    let mut out = String::with_capacity(cell.len());
    let (mut rest, mut open) = (cell, false);
    while let Some(at) = rest.find("\x1b[") {
        let (before, tail) = rest.split_at(at);
        out.push_str(&visible(before));
        match own_style(tail) {
            Some(code) => {
                out.push_str(code);
                open = code != RESET;
                rest = &tail[code.len()..];
            }
            None => {
                out.push_str("^[");
                rest = &tail[1..];
            }
        }
    }
    out.push_str(&visible(rest));
    if open {
        out.push_str(RESET);
    }
    Cow::Owned(out)
}

const RESET: &str = "\x1b[0m";

/// The SGR sequence `s` starts with, if it is one fjo's own styles are made of: a reset, bold,
/// dim, italic, underline, or one of the sixteen foreground colours.
fn own_style(s: &str) -> Option<&str> {
    let end = s.find('m')?;
    let code: u8 = s.get(2..end)?.parse().ok()?;
    matches!(code, 0..=4 | 30..=37 | 90..=97).then(|| &s[..=end])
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

fn replace(text: &str, spell: impl Fn(char, &mut String)) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let harmless = match c {
            '\t' | '\n' => true,
            '\r' => chars.peek() == Some(&'\n'),
            c => !c.is_control(),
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
