//! Where a title and a body come from: `-b`, `-F`, `-e`.
//!
//! # The first line is the title
//!
//! `docs/porcelain-conventions.md` fixes it and `gh` does the same. Getting it wrong is
//! **silent**: the whole message becomes the title, the issue or pull request is created, and
//! nobody notices until someone reads a list of 400-character titles. Hence its own function,
//! its own type, and its own tests.
//!
//! Two implementations of this existed. They disagreed in two places, and each one had a
//! property the other lacked:
//!
//! | | tuple version (`issue`) | struct version (`repo`) |
//! | --- | --- | --- |
//! | a UTF-8 BOM | kept, so it became part of the title | stripped |
//! | CRLF inside the body | normalised to LF | kept, so every body line ended `\r` |
//!
//! Both are things real editors produce on Windows — Notepad writes a BOM, and almost
//! everything there writes CRLF — so the version kept here does both, and returns the struct,
//! because `None` and `Some("")` are worth being able to tell apart.

use std::io::Read;
use std::path::Path;

use forgejo_core::error::Result;

use crate::runtime::Runtime;

use super::interact::{Ext, Holds, Interact};
use super::usage;

/// A title and a body, however they were supplied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleBody {
    pub title: Option<String>,
    pub body: Option<String>,
}

impl TitleBody {
    /// The pair as plain strings, with an absent half becoming `""`.
    ///
    /// For the call sites that go straight into a request body where the API treats an empty
    /// string and an absent field alike.
    pub fn parts(self) -> (String, String) {
        (self.title.unwrap_or_default(), self.body.unwrap_or_default())
    }

    /// The pair an editor session left for an edit whose buffer holds the title and the body:
    /// the title, and the body with a deleted one as `""` so that deleting it clears it.
    ///
    /// The buffer is the only thing that could have supplied the title, so an empty first line,
    /// an emptied buffer included, is refused as a usage error before anything is sent.
    pub fn edited(self) -> Result<(String, String)> {
        match self.title {
            Some(title) => Ok((title, self.body.unwrap_or_default())),
            None => {
                Err(usage("the first line of the editor buffer is the title, and it was empty"))
            }
        }
    }
}

/// The text of an editor session, without what an editor adds that nobody typed: the byte order
/// mark and the carriage returns of Windows editors, and the newline (or blank lines) at the end.
/// For posts only: a file kept in git (a wiki page, a hook) is sent as it was saved.
///
/// Nothing else goes: a line starting with `#` is a Markdown heading, not a comment.
pub fn prose(saved: &str) -> String {
    let text = saved.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    text.trim_end().to_owned()
}

/// Split what an editor session produced: **first line is the title, the rest is the body.**
///
/// The blank line conventionally following a title is swallowed, so `Title\n\nBody` does not
/// produce a body that starts with a newline. An abandoned session — saved empty, or all
/// whitespace — yields [`TitleBody::default`] rather than an object titled `""`.
pub fn split_editor_text(text: &str) -> TitleBody {
    let text = prose(text);
    let (title, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let title = title.trim();
    let body = rest.trim_start_matches('\n');
    TitleBody {
        title: (!title.is_empty()).then(|| title.to_owned()),
        body: (!body.is_empty()).then(|| body.to_owned()),
    }
}

/// The name of a wiki page, on the first line of an editor's buffer, and the page: everything after
/// that line, byte for byte, since it is a file in git.
pub fn split_page(buffer: &str) -> (&str, &str) {
    let (first, page) = buffer.split_once('\n').unwrap_or((buffer, ""));
    (first.trim_start_matches('\u{feff}').trim(), page)
}

/// The template an editor session starts from.
pub fn editor_seed(title: &str, body: &str) -> String {
    format!("{title}\n\n{body}")
}

/// Read a value that may be in a file or on stdin. `-` means stdin.
///
/// The reader is a parameter so a test does not need a real stdin.
pub fn read_source(path: &Path, stdin: &mut dyn Read) -> Result<String> {
    if path == Path::new("-") {
        return super::read_stdin("", stdin);
    }
    std::fs::read_to_string(path)
        .map_err(|e| usage(format!("could not read {}: {e}", path.display())))
}

/// [`read_source`], with the flag that named the path in the message.
///
/// `-` support is not a nicety: `pr create -F - <<'EOF'` and `… | fjo issue comment -F -` are
/// how bodies are supplied from a script, and a `-` read as a filename fails with
/// "No such file or directory: -".
pub fn read_flagged(flag: &str, path: &str, stdin: &mut dyn Read) -> Result<String> {
    if path == "-" {
        return super::read_stdin(&format!("{flag} -"), stdin);
    }
    std::fs::read_to_string(path).map_err(|e| usage(format!("{flag} {path}: {e}")))
}

/// `-e`'s help on a command with no title, whose editor buffer is the body whole (a comment, a
/// review, a reply): [`BodyOpts`]' own help says the first line becomes a title.
pub const WHOLE_BUFFER_HELP: &str = "Open the editor; the whole buffer is the body";

/// `-b/--body`, `-F/--body-file`, `-e/--editor` — the three ways to supply prose.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct BodyOpts {
    /// Body text
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; `-` reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "body")]
    pub body_file: Option<String>,

    /// Open the editor (see `fjo help environment`); the first line becomes the title and the
    /// rest the body
    #[arg(short = 'e', long, conflicts_with_all = ["body", "body_file"])]
    pub editor: bool,
}

impl BodyOpts {
    /// Whether any of the three was given.
    pub fn given(&self) -> bool {
        self.body.is_some() || self.body_file.is_some() || self.editor
    }

    /// Resolve to a title/body pair. `template` seeds an editor session.
    ///
    /// Only `--editor` can produce a title, and it always may: that is the documented contract of
    /// the flag, and it is why this returns a pair rather than just a body.
    pub fn resolve(&self, rt: &Runtime, template: &str) -> Result<TitleBody> {
        self.resolve_as(rt, template, Holds::TitleAndBody)
    }

    /// [`BodyOpts::resolve`], where the first line is not called a title.
    pub fn resolve_as(&self, rt: &Runtime, template: &str, holds: Holds) -> Result<TitleBody> {
        Ok(match self.text(rt, template, Ext::Markdown, holds)? {
            Some(Text::Given(body)) => TitleBody { title: None, body: Some(body) },
            Some(Text::Edited(text)) => split_editor_text(&text),
            None => TitleBody::default(),
        })
    }

    /// The body alone, or `None` when no source was named: for a command whose title is not in
    /// the editor buffer (`wiki edit`, a comment, a review, a reply), which gets the buffer whole.
    /// [`BodyOpts::resolve`] would split its first line off as a title and lose it. `seed` starts
    /// the editor session, which is what makes `wiki edit -e` an edit rather than a retype; `ext`
    /// is the buffer's kind, which decides whether it is tidied ([`prose`]) or kept as saved.
    pub fn read(&self, rt: &Runtime, seed: &str, ext: Ext) -> Result<Option<String>> {
        Ok(self.text(rt, seed, ext, Holds::Body)?.map(Text::whole))
    }

    fn text(&self, rt: &Runtime, seed: &str, ext: Ext, holds: Holds) -> Result<Option<Text>> {
        let given = BodySource {
            text: self.body.as_deref(),
            file: self.body_file.as_deref(),
            names: BodyNames { text: "--body", file: "--body-file", what: "body" },
        };
        if let Some(text) = given.read(&mut std::io::stdin())? {
            return Ok(Some(Text::Given(text)));
        }
        if self.editor {
            return Ok(Some(Text::Edited(Interact::of(rt).edit(seed, ext, holds)?)));
        }
        Ok(None)
    }
}

/// Where a body came from: the command line, or an editor session.
enum Text {
    Given(String),
    Edited(String),
}

impl Text {
    /// The whole text, first line and all.
    fn whole(self) -> String {
        match self {
            Self::Given(text) | Self::Edited(text) => text,
        }
    }
}

/// How a pair of text flags is named in an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyNames {
    /// The inline flag, as the reader typed it: `-b/--body`.
    pub text: &'static str,
    /// The file flag: `-F/--body-file`.
    pub file: &'static str,
    /// What the two supply, for a sentence: `body`, `notes`.
    pub what: &'static str,
}

/// `-b/--body` and `-F/--body-file`, for an issue or a comment.
pub const BODY: BodyNames = BodyNames { text: "-b/--body", file: "-F/--body-file", what: "body" };

/// Text given inline or in a file (`-` reads stdin), for the commands whose flags are not
/// [`BodyOpts`]' (`issue`'s own `-b`/`-F`, `release`'s `--notes`/`--notes-file`). The editor is
/// the caller's, because what it is seeded with differs per command.
#[derive(Debug, Clone, Copy)]
pub struct BodySource<'a> {
    pub text: Option<&'a str>,
    pub file: Option<&'a str>,
    pub names: BodyNames,
}

impl BodySource<'_> {
    /// The text, or `None` when neither flag was given. Both at once is a usage error: one of
    /// them would silently lose. The reader is a parameter so a test needs no real stdin.
    pub fn read(&self, stdin: &mut dyn Read) -> Result<Option<String>> {
        let BodyNames { text, file, what } = self.names;
        match (self.text, self.file) {
            (Some(_), Some(_)) => {
                Err(usage(format!("{text} and {file} both set the {what}; use one of them")))
            }
            (Some(t), None) => Ok(Some(t.to_owned())),
            (None, Some(path)) => read_flagged(file, path, stdin).map(Some),
            (None, None) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `-e` losing the first line of a comment or a reply, which an editor
    /// session splits off as a title that a comment has nowhere to put.
    #[test]
    fn a_body_with_no_title_keeps_the_editors_first_line() {
        let buffer = "Good catch.\n\nFixed in 4f2e1c9.\n";
        assert_eq!(Text::Edited(buffer.to_owned()).whole(), buffer);
    }

    /// Bug this prevents: a comment sent with a byte order mark in front, a carriage return on
    /// every line, or the newline every editor saves at the end; and a heading taken for one of
    /// git's comment lines.
    #[test]
    fn an_edited_text_is_what_was_typed() {
        assert_eq!(prose("\u{feff}# Why\r\n\r\n  indented\r\n\r\n"), "# Why\n\n  indented");
        assert_eq!(prose("one\ntwo\n"), "one\ntwo");
        assert_eq!(prose(" \n\n"), "");
    }

    /// Bug this prevents: treating the whole editor buffer as the title, or as the body. The
    /// convention is fixed — first line is the title — and it is silent when broken.
    #[test]
    fn the_editors_first_line_is_the_title() {
        let tb = split_editor_text("Add the thing\n\nBecause the thing\nwas missing.\n");
        assert_eq!(tb.title.as_deref(), Some("Add the thing"));
        assert_eq!(tb.body.as_deref(), Some("Because the thing\nwas missing."));

        let tb = split_editor_text("Fix the thing\n\nIt is broken.\n\nBadly.\n");
        assert_eq!(tb.clone().parts().0, "Fix the thing");
        assert_eq!(tb.parts().1, "It is broken.\n\nBadly.");
    }

    #[test]
    fn a_one_line_editor_buffer_is_a_title_with_no_body() {
        let tb = split_editor_text("Just a title");
        assert_eq!(tb.title.as_deref(), Some("Just a title"));
        assert_eq!(tb.body, None);
        assert_eq!(split_editor_text("Just a title\n").parts(), ("Just a title".into(), "".into()));
    }

    /// An abandoned editor session (saved empty) must not produce an issue titled "".
    #[test]
    fn an_empty_editor_buffer_yields_nothing() {
        assert_eq!(split_editor_text("   \n\n  \n"), TitleBody::default());
        assert_eq!(split_editor_text(""), TitleBody::default());
    }

    /// A UTF-8 BOM is what several Windows editors write. Left in place it becomes part of the
    /// title, invisibly. One of the two implementations this replaced did exactly that.
    #[test]
    fn a_byte_order_mark_is_not_part_of_the_title() {
        let tb = split_editor_text("\u{feff}Title\n\nbody");
        assert_eq!(tb.title.as_deref(), Some("Title"));
    }

    /// The other half of the same story: a CRLF file must not leave a carriage return on the
    /// end of every body line, which is what the struct-returning implementation did.
    #[test]
    fn a_crlf_buffer_does_not_carry_carriage_returns_into_the_body() {
        let tb = split_editor_text("Title\r\n\r\nfirst\r\nsecond\r\n");
        assert_eq!(tb.title.as_deref(), Some("Title"));
        assert_eq!(tb.body.as_deref(), Some("first\nsecond"));
    }

    #[test]
    fn a_body_file_of_dash_reads_stdin_and_two_sources_are_refused() {
        let piped = BodySource { text: None, file: Some("-"), names: BODY };
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(piped.read(&mut stdin).unwrap().as_deref(), Some("from a pipe"));

        let both = BodySource { text: Some("x"), file: Some("y"), names: BODY };
        let e = both.read(&mut std::io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(
            e.to_string(),
            "-b/--body and -F/--body-file both set the body; use one of them"
        );

        let none = BodySource { text: None, file: None, names: BODY };
        assert_eq!(none.read(&mut std::io::empty()).unwrap(), None);
    }

    #[test]
    fn a_dash_reads_stdin_and_a_flag_names_itself_in_the_error() {
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(read_flagged("-F/--body-file", "-", &mut stdin).unwrap(), "from a pipe");
        let e = read_flagged("-F/--body-file", "/nope/nothing", &mut std::io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("-F/--body-file"), "{e}");

        let mut stdin: &[u8] = b"key material";
        assert_eq!(read_source(Path::new("-"), &mut stdin).unwrap(), "key material");
    }
}
