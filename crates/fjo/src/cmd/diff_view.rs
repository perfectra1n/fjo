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

use std::borrow::Cow;
use std::io::Write;

use forgejo_core::Result;
use forgejo_core::http::transport::ByteStream;
use forgejo_core::http::{Accept, Request};
use futures::StreamExt;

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

/// Print the diff or patch `request` is answered with.
pub async fn show(rt: &Runtime, emit: &mut Emit, request: Request, look: Look) -> Result<()> {
    // Not a generated method, which answers with a `String`: a diff is bytes.
    let request = request.scope("read:repository").accept(Accept::Text);
    let (_, mut body) = rt.client().bytes(request).await?;
    let mut out = emit.whole()?;
    copy(&mut body, &mut out, look).await?;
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
}
