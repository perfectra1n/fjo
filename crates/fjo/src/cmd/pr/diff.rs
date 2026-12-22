//! `fjo pr diff` — the diff, with escape sequences defanged.
//!
//! # Why the sanitising is on by default
//!
//! A diff is *attacker-controlled text*. Anyone who can open a pull request chooses its contents,
//! and a terminal interprets what is written to it: an ESC sequence in a hunk can change the
//! window title, switch the character set, hide subsequent output, redefine what the cursor is
//! doing, or in some terminals stuff characters into the input queue. `gh` neutralises them for
//! this reason and it is a security convention rather than a formatting preference, so `fjo`
//! matches it: control characters are rendered as caret notation (`^[`), and only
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
//! Note that `--color` is the **global** flag: it already means "when to colourise", it is
//! propagated into every command, and declaring a second `--color` here would be a duplicate long
//! name, which clap answers with a panic. So `fjo pr diff --color never` works, and there is no
//! per-command flag to keep in step with it.

use std::borrow::Cow;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::http::{Accept, Request, encode};
use futures::StreamExt;

use super::common;
use crate::args::PrSelector;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::output::escape;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request diff.

On a terminal, and in colour, escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A pipe or an --output file gets the exact bytes of the diff.
Color is controlled by the global --color option.

  fjo pr diff
  fjo pr diff 42 --name-only
  fjo pr diff --patch > change.patch
  fjo pr diff --color always | less -R")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// List the changed file names instead of the diff
    #[arg(long, conflicts_with = "patch")]
    pub name_only: bool,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    /// Include binary file changes, so the diff applies with `git apply`
    #[arg(long)]
    pub binary: bool,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    if args.allow_escape_sequences {
        crate::session::allow_escapes();
    }
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let look = Look::new(emit.term(), args.allow_escape_sequences);
    // Stdout is written as the answer arrives; `--output`'s file once all of it has, so an answer
    // cut short leaves the file as it was.
    let streams = globals.output.is_none();

    if args.name_only {
        let query = forgejo_client::query::RepoGetPullRequestFilesQuery::default();
        let mut stream = api.repo().get_pull_request_files(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            &query,
        );
        let mut names = String::new();
        while let Some(item) = stream.next().await {
            // Sanitised as well: a *filename* can carry an escape sequence just as a hunk can,
            // and this is the path that would otherwise print it raw.
            let file = item?;
            let name = look.text(&file.filename);
            if streams {
                emit.line(&name)?;
            } else {
                names.push_str(&name);
                names.push('\n');
            }
        }
        // For a file this is where a pull request that changes nothing writes its empty list.
        return if streams { Ok(()) } else { emit.text(&names) };
    }

    let mut query = forgejo_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    if args.binary {
        query = query.with_binary(true);
    }
    let kind = if args.patch { "patch" } else { "diff" };
    // Not the generated method, which answers with a `String`: a diff is bytes.
    let path = format!(
        "/repos/{}/{}/pulls/{}.{kind}",
        encode::seg(&found.slug.owner)?,
        encode::seg(&found.slug.name)?,
        found.index(),
    );
    let request = Request::get(path).scope("read:repository").accept(Accept::Text);
    let (_, mut body) = rt.client().bytes(query.apply(request)).await?;

    if look.is_exact() && streams {
        let out = emit.writer()?;
        while let Some(chunk) = body.next().await {
            out.write_all(&chunk?)?;
        }
        return Ok(out.flush()?);
    }
    let mut diff = Vec::new();
    while let Some(chunk) = body.next().await {
        diff.extend_from_slice(&chunk?);
    }
    if look.is_exact() {
        return emit.render_text(|out| out.write_all(&diff));
    }
    emit.text(&render(&String::from_utf8_lossy(&diff), look))
}

/// How text from a pull request is written: for eyes, or as it is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Look {
    /// Control characters are made visible.
    visible: bool,
    term: Term,
}

impl Look {
    /// For a terminal or in colour, control characters are made visible unless the user allowed
    /// them. `term` is what the output is drawn for ([`Emit::term`]), so a file counts as coloured
    /// only when colour was asked for.
    pub(crate) fn new(term: &Term, allow_escapes: bool) -> Self {
        let visible = !allow_escapes && (term.color || escape::guarded(term));
        Self { visible, term: *term }
    }

    /// Whether what is written is what was received, byte for byte.
    fn is_exact(self) -> bool {
        !self.visible && !self.term.color
    }

    pub(crate) fn text(self, text: &str) -> Cow<'_, str> {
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

    /// `--name-only` and `--patch` are two different outputs; accepting both would silently pick one.
    #[test]
    fn name_only_and_patch_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--name-only", "--patch"]).is_err()
        );
    }
}
