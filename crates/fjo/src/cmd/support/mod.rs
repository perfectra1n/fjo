//! The plumbing every layer-3 group shares: field tables, the `--json`/`--jq`/`--template`
//! triad, pagination caps, prompting, and the stderr note.
//!
//! # Why this module exists
//!
//! It did not, for a while, and the reason is worth recording because it shaped six other
//! files. `cmd/mod.rs` was frozen while several groups were built out in parallel: a module can
//! only be declared from a file that already exists, so no wave could add a neutral
//! `cmd/support.rs` without colliding with the others. Each wave grew a private copy instead —
//! `cmd/admin/support.rs`, `cmd/run/emit.rs`, `cmd/repo/shared.rs`, `cmd/auth/common.rs`,
//! `cmd/issue/shared.rs` and `cmd/times/porcelain.rs` — and one of them was then reached
//! *across* into, so eleven command groups imported `crate::cmd::admin::support` for
//! general-purpose output plumbing: a dependency graph claiming repository topics depend on
//! instance administration.
//!
//! The copies had already begun to disagree. Six adapters from the generated field tables
//! described the same `Vec<String>` field three different ways; two `split_editor_text`s each
//! mishandled a different half of what a Windows editor writes; two `label_ids` disagreed about
//! whether an organization's labels count.
//!
//! Everything genuinely common now lives here. What stayed behind stayed deliberately: a
//! helper that needs a `PullRequest`, an `Issue` or a `Label` is domain code, and moving it here
//! would relocate the coupling rather than remove it.
//!
//! # The rules it encodes
//!
//! 1. **`--json` field discovery answers before any HTTP request.** Bare `--json` prints the
//!    field list to stdout and exits 0 (`docs/output.md`, divergence 2), and it must work with
//!    no token, no network, and no configured host. Every entry point that resolves `--json`
//!    ([`emit::Json::resolve`], [`listing::discover`], [`machine::Triad`]'s callers) is called
//!    *before* the runtime is built.
//! 2. **A command never decides its own presentation.** The machine-versus-human fork lives in
//!    one of the facades here, so a group cannot accidentally print a table into a pipe or a
//!    banner into `head -1`.
//! 3. **Progress and advice go to stderr, and only for a terminal.** [`note`].
//! 4. **Prompting needs stdin *and* stdout to be real terminals**, per
//!    `docs/porcelain-conventions.md`. [`interact`].
//!
//! # Two facades, not one
//!
//! [`emit::Emit`] borrows a writer; [`listing::list`] opens `--output`'s destination itself.
//! They are not merged because the difference is real — `Emit` is what makes a command testable
//! without a `Runtime`, and `listing` is what lets a command render into a file. Both sit on the
//! same [`machine::Triad`] and the same [`fields`] adapter, which is where the duplication that
//! mattered actually was.

use std::io::Write;

use forgejo_core::error::{Error, ErrorKind, Resource};
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;

use crate::output::Term;

pub mod drafts;
pub mod editor;
pub mod emit;
pub mod fields;
pub mod fs;
pub mod interact;
pub mod listing;
pub mod machine;
pub mod page;
pub mod resolve;
pub mod set_edit;
#[cfg(test)]
pub mod testing;

pub use editor::{
    BodyOpts, TitleBody, edit, editor_seed, read_flagged, read_source, split_editor_text,
};
pub use emit::{Emit, Json};
pub use interact::{
    can_prompt, confirm_action, confirm_question, confirm_runtime, confirm_term, may_prompt,
};
pub use listing::{Fields, Listing};
pub use page::{
    DEFAULT_LIMIT, Window, banner, limit, plural_s, total_if_truncated, truncation_banner,
};
pub use set_edit::{Compare, SetEdit};

/// A usage error: exit 2, and the message is the whole content.
pub use forgejo_core::error::usage;

/// All of `stdin`, as text, for a flag whose value was `-`.
///
/// `flag` is what asked for it, as typed (`--body-file -`), so a failure names the flag; empty
/// when nothing on the command line did. The reader is a parameter so a test needs no real
/// stdin.
pub fn read_stdin(
    flag: &str,
    stdin: &mut dyn std::io::Read,
) -> forgejo_core::error::Result<String> {
    let mut buf = String::new();
    stdin.read_to_string(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

/// [`read_stdin`], as bytes, for a value that need not be text.
pub fn read_stdin_bytes(
    flag: &str,
    stdin: &mut dyn std::io::Read,
) -> forgejo_core::error::Result<Vec<u8>> {
    let mut buf = Vec::new();
    stdin.read_to_end(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

fn stdin_failed(flag: &str, e: &std::io::Error) -> Error {
    if flag.is_empty() {
        usage(format!("could not read stdin: {e}"))
    } else {
        usage(format!("{flag}: could not read stdin: {e}"))
    }
}

/// A local "there is no such thing here" that reads like the server's own 404.
pub fn not_found(kind: Resource, id: impl std::fmt::Display, slug: &RepoSlug) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind,
        id: redact::name(&id.to_string()).into_owned(),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: there was no server reply to quote.
        server_message: None,
    })
}

/// Open the destination `--output` selected, defaulting to stdout.
pub fn writer(globals: &crate::global::GlobalOpts) -> forgejo_core::error::Result<Box<dyn Write>> {
    Ok(crate::output::open_dest(&crate::output::dest_for(globals.output.as_deref()))?)
}

/// [`writer`], opened by the first write or flush instead of at once.
///
/// For a command that picks its writer before it asks the server anything: a request that fails
/// then leaves the file `--output` names as it was.
pub struct Sink {
    dest: crate::output::Dest,
    open: Option<Box<dyn Write>>,
}

impl Sink {
    pub fn new(globals: &crate::global::GlobalOpts) -> Self {
        Self { dest: crate::output::dest_for(globals.output.as_deref()), open: None }
    }

    /// The same destination, for code that is not handed the options.
    pub fn of_session() -> Self {
        Self { dest: crate::session::dest(), open: None }
    }

    fn open(&mut self) -> std::io::Result<&mut Box<dyn Write>> {
        let opened = match self.open.take() {
            Some(out) => out,
            None => crate::output::open_dest(&self.dest)?,
        };
        Ok(self.open.insert(opened))
    }
}

/// Write `text` as the command's output: to `--output`'s file, or stdout.
pub fn print(text: &str) -> forgejo_core::error::Result<()> {
    let mut out = Sink::of_session();
    out.write_all(text.as_bytes())?;
    Ok(out.flush()?)
}

/// [`print()`], one line: the URL of what was made, or what was done.
///
/// What `println!` would be. That macro is a compile error in this crate, since it knows nothing
/// of `--output`.
pub fn say(line: impl std::fmt::Display) -> forgejo_core::error::Result<()> {
    print(&format!("{line}\n"))
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.open()?.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.open()?.flush()
    }
}

/// The typed API surface over the runtime's client.
///
/// `Api` owns a `Client`, and `Client` is one `Arc`, so this is a refcount bump rather than a
/// second connection pool.
pub fn api(rt: &crate::runtime::Runtime) -> forgejo_client::Api {
    forgejo_client::Api::new(rt.client().clone())
}

/// A typed model as a `serde_json::Value`, for the machine path.
///
/// Infallible in practice — every generated model is a plain struct of JSON-representable
/// fields — but a `Decode` error is a far better report than an `unwrap` if that ever changes.
pub fn to_value<T: serde::Serialize + ?Sized>(
    value: &T,
) -> forgejo_core::error::Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|e| {
        Error::new(ErrorKind::Decode {
            pointer: "/".to_owned(),
            expected: format!("a JSON-representable model: {e}"),
            body_excerpt: String::new(),
        })
    })
}

/// The error for a value that is required, missing, and cannot be asked for.
///
/// Naming the flag is the whole content of the message: "title is required" sends the reader to
/// the manual, "pass --title" does not.
pub fn missing(flag: &str, what: &str) -> Error {
    usage(format!("{what} is required; pass {flag} when prompting is unavailable"))
}

/// Open a URL in the user's browser, honouring `fjo config get browser` and `$BROWSER`.
///
/// **Detached**, so `fjo pr view --web` returns immediately instead of blocking until the
/// browser exits — which for a `firefox` that was not already running is the difference between
/// a prompt coming back and a hung terminal.
pub fn open_web(rt: &crate::runtime::Runtime, url: &str) -> forgejo_core::error::Result<()> {
    let browser = rt.config().resolved_browser(Some(rt.host().as_str()), &crate::env::PROCESS);
    open_url(rt.term(), browser, url)
}

/// [`open_web`] without a [`crate::runtime::Runtime`].
///
/// `auth login` needs exactly this and cannot have the other: `Runtime::new` fails with "no
/// Forgejo host is set up yet", which is the very state `auth login` exists to leave. Rather
/// than let that command reach for `open::` directly and quietly lose the `browser` preference
/// and the non-TTY behaviour, both callers share this.
pub fn open_url(
    term: &Term,
    browser: Option<String>,
    url: &str,
) -> forgejo_core::error::Result<()> {
    if !term.tty {
        // The URL is the answer when nobody is watching a browser: `fjo pr view --web | cat`
        // should still tell you where it would have gone.
        return say(url);
    }
    warn(&format!("Opening {url} in your browser."));
    let result = match browser {
        Some(b) => open::with_detached(url, b),
        None => open::that_detached(url),
    };
    result.map_err(|e| {
        usage(format!(
            "could not open a browser for {url}: {e}\nset one with `fjo config set browser <cmd>`"
        ))
    })
}

/// The "nothing matched" note. **Emptiness is exit 0**, so this is a note and not an error.
pub fn empty_note(term: &Term, what: &str) {
    note(term, &format!("no {what} matched"));
}

/// A timestamp as `gh` shows one in a table: `about 2 hours ago`.
///
/// Routed through [`crate::output::template::funcs::timeago`] rather than reimplemented, so a
/// column and a `--template {{timeago .updated_at}}` agree on the words.
pub fn ago(ts: Option<&forgejo_core::types::Timestamp>) -> String {
    match ts {
        // An unset timestamp is the zero value, which `timeago` would render as "55 years ago".
        Some(t) if !t.is_unset() => crate::output::template::funcs::timeago(&t.to_string()),
        _ => String::new(),
    }
}

/// A progress or status line. **stderr**, and only when the output terminal is real.
///
/// stdout is the machine channel: `fjo topic add rust --json topics | jq` must not receive
/// prose. The TTY check is because a note in a log file nobody reads is just noise.
///
/// `writeln!` with the result discarded rather than `eprintln!`: `eprintln!` *panics* when the
/// write fails, so `fjo issue list 2>&1 | head -1` would abort the process on `EPIPE` instead
/// of printing a table. A note is advisory; failing to deliver it is not worth a crash.
pub fn note(term: &Term, message: &str) {
    if term.tty {
        let _ = writeln!(crate::output::stderr(), "{message}");
    }
}

/// Something the caller needs even when nobody is watching. **stderr, always.**
///
/// The difference from [`note`] is who the message is for. A note is advisory — a hint a human
/// might like and a script has no use for — so gating it on a TTY keeps logs free of noise, and
/// that reasoning is right for what `note` carries.
///
/// It is wrong for a message reporting that the command did *not* fully do what its output
/// implies, which is exactly what a script cannot infer and most needs. The case this was added
/// for: an AGit push is accepted, the pull request exists, and reading it back fails. Exit 0 with
/// an empty stdout is then indistinguishable from success to `URL=$(fjo pr create --agit …)`,
/// and gating the only explanation on a TTY makes it a silent failure in precisely the situation
/// where it matters.
///
/// Same discarded `writeln!` as `note`, for the same reason: `eprintln!` panics on `EPIPE`.
pub fn warn(message: &str) {
    let _ = writeln!(crate::output::stderr(), "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `pr edit 5 --milestone https://bob:secret@…` refused with the password
    /// in the message or in its `request:` line. A label, a milestone, an asset, a package or a
    /// quota rule may be called anything, so each command takes the name, and what it says about
    /// one that is not there shows the URL without its userinfo.
    #[test]
    fn a_name_that_is_a_url_is_quoted_without_its_password() {
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::Method;
        use forgejo_core::http::transport::Canned;
        let url = "https://bob:hunter2@h.test/x";
        // Read inside a message, this one ends at the quote.
        let quoted = "https://bob:12'hunter2@h.test/x";
        let cases: &[&[&str]] = &[
            &["label", "edit", url, "--name", "x", "-R", "o/r"],
            &["label", "delete", url, "--yes", "-R", "o/r"],
            &["label", "delete", quoted, "--yes", "-R", "o/r"],
            &["milestone", "edit", url, "--title", "x", "-R", "o/r"],
            &["milestone", "delete", url, "--yes", "-R", "o/r"],
            &["issue", "edit", "5", "--add-label", url, "-R", "o/r"],
            &["pr", "edit", "5", "--milestone", url, "-R", "o/r"],
            &["release", "delete-asset", "v1", url, "--yes", "-R", "o/r"],
            &["package", "view", url, "--owner", "o"],
            &["package", "delete", url, "1", "--type", "generic", "--owner", "o", "--yes"],
            &["variable", "get", url, "-R", "o/r"],
            &["secret", "delete", url, "--yes", "-R", "o/r"],
            &["quota", "rules", "view", url],
            &["quota", "groups", "view", url],
        ];
        let mut failed = std::collections::BTreeSet::new();
        let echo = r#"{"message":"nothing is called https://bob:hunter2@h.test/x"}"#;
        for missing in [Canned::json(404, "{}"), Canned::json(404, echo), Canned::json(200, "[]")] {
            for argv in cases {
                let release = r#"{"id":1,"tag_name":"v1","assets":[]}"#;
                let pull = r#"{"number":5,"title":"t","labels":[],"state":"open"}"#;
                let fake = std::sync::Arc::new(
                    FakeTransport::new()
                        .on(
                            Method::GET,
                            "/api/v1/repos/o/r/releases/tags/v1",
                            Canned::json(200, release),
                        )
                        .on(Method::GET, "/api/v1/repos/o/r/issues/5", Canned::json(200, pull))
                        .on(Method::GET, "/api/v1/repos/o/r/pulls/5", Canned::json(200, pull))
                        .fallback(missing.clone()),
                );
                let Err(e) = testing::run_argv(argv, fake, testing::checkout) else {
                    continue;
                };
                failed.insert(argv);
                let color = forgejo_core::error::render::Color::Never;
                let shown = forgejo_core::error::render::render(&e, color);
                let json = crate::exit::error_json(&e).to_string();
                assert!(!shown.contains("hunter2"), "{argv:?}\n{shown}");
                assert!(!json.contains("hunter2"), "{argv:?}\n{json}");
            }
        }
        assert_eq!(failed.len(), cases.len(), "only these failed: {failed:#?}");
        let e = not_found(Resource::Branch, url, &"o/r".parse().unwrap());
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }

    #[test]
    fn stdin_is_read_whole_as_text_or_bytes() {
        assert_eq!(read_stdin("--body-file -", &mut &b"a\nb\n"[..]).unwrap(), "a\nb\n");
        assert_eq!(read_stdin_bytes("", &mut &[0xff, 0x00][..]).unwrap(), vec![0xff, 0x00]);
    }

    /// The flag that asked for stdin is what the reader needs to find the mistake.
    #[test]
    fn a_failed_read_names_the_flag_and_is_a_usage_error() {
        let e = read_stdin("--input -", &mut &[0xff, 0xfe][..]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("--input -: could not read stdin: "), "{m}");

        let e = read_stdin("", &mut &[0xff][..]).unwrap_err();
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("could not read stdin: "), "{m}");
    }
}
