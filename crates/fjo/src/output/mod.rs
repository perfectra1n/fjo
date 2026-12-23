//! The output system.
//!
//! ```text
//! Value ─> project (--json: keep requested top-level keys) ─> jq (jaq) ─> render
//!                                                                         ├─ --template
//!                                                                         ├─ JSON (pretty on TTY, compact piped)
//!                                                                         └─ Table / TSV
//! ```
//!
//! **Order matters, and it matches `gh`: projection happens before `--jq`.** So
//! `--json number,title --jq '.[].title'` filters first and then queries the *filtered*
//! document. Reversing them would make `--json` look like a no-op whenever `--jq` reshaped the
//! value, and a user's two flags would interact differently here than in `gh`.
//!
//! Module map:
//!
//! | module | responsibility |
//! | --- | --- |
//! | [`project`] | `--json` selection, projection, and field discovery |
//! | [`jq`] | the only place a `jaq` type is named |
//! | [`template`] | the hand-written Go-template subset |
//! | [`table`] | the one `Table`, shared by the human view and `tablerender` |
//! | [`tty`] | TTY / width / color / hyperlink detection |
//! | [`color`] | styling, and the ANSI-aware width primitives |
//! | [`escape`] | control characters in server data, made visible on a terminal |
//! | [`whole`] | a streamed body, which replaces a file only once all of it is there |
//! | [`pager`] | `FJO_PAGER` → `PAGER` → config |
//!
//! The **Table / TSV** branch is driven by the command layer rather than by [`Pipeline`]:
//! only the command knows which columns its resource has and what its `Showing N of M` banner
//! should say. It reaches the same [`table::Table`] type, so there is still one width
//! algorithm.

pub mod color;
pub mod csv;
pub mod escape;
pub mod jq;
pub mod pager;
pub mod project;
pub mod table;
pub mod template;
pub mod tty;
pub mod whole;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use forgejo_core::Error;
use forgejo_core::error::usage;
use forgejo_core::http::redact::Typed;
use serde_json::Value;

pub use color::{display_width, strip_ansi, truncate_visible};
pub use jq::Filter;
pub use project::{FieldKind, FieldSpec, Selection};
pub use table::Table;
pub use template::Template;
pub use tty::{Env, MapEnv, Term};
pub use whole::Whole;

/// What a command produced.
///
/// Mirrors the runtime's response shapes: the spec declares `text/plain`, `text/html`,
/// `application/zip`, `application/octet-stream`, `application/gzip`, and `application/ld+json`
/// alongside JSON, plus 204-no-content endpoints.
pub enum Payload {
    Json(Value),
    /// `text/plain` and `text/html` responses (raw file contents, a rendered markdown blob).
    /// Written through verbatim: adding a trailing newline would corrupt a file fetched with
    /// `fjo api repos/o/r/raw/README`.
    Text(String),
    /// A streamed non-JSON body: release assets, action artifacts, archives.
    ///
    /// A `Read` rather than an async stream so that rendering stays synchronous and testable.
    /// The command layer bridges the runtime's async `ByteStream` (with
    /// `tokio_util::io::SyncIoBridge`, or by buffering when the body is known to be small).
    Bytes {
        mime: String,
        body: Box<dyn Read + Send>,
    },
    /// A 204, or a command whose only output is its exit code.
    Empty,
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(v) => f.debug_tuple("Json").field(v).finish(),
            Self::Text(t) => f.debug_tuple("Text").field(t).finish(),
            Self::Bytes { mime, .. } => {
                f.debug_struct("Bytes").field("mime", mime).finish_non_exhaustive()
            }
            Self::Empty => f.write_str("Empty"),
        }
    }
}

/// How a machine-readable document is written once `--json`'s field selection has been applied.
///
/// `--json` and `--csv` select fields from the same table and differ only here, which is why CSV
/// is an encoding of the one pipeline rather than a second output path: a command that supports
/// `--json` supports `--csv` without knowing it exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Json,
    Csv,
}

/// Where a payload goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dest {
    Stdout,
    /// `--output <file>`.
    File(PathBuf),
}

impl Dest {
    /// The terminal what is written here is drawn for, by a command running on `console`:
    /// `console` itself for stdout, and a pipe for a file. A file is read by a program
    /// (`git apply`, `cut`, `jq`) as a pipe is, so it gets no padding, banner or pretty-printing,
    /// whatever terminal wrote it, and colour only when it was asked for (`--color always`).
    pub fn drawn_for(&self, console: &Term) -> Term {
        match self {
            Self::Stdout => *console,
            Self::File(_) => Term { color: crate::session::color() == Some(true), ..Term::piped() },
        }
    }
}

/// The `--json` / `--jq` / `--template` transform chain.
///
/// Borrows its filter and template so one `Pipeline` can be reused across every page of a
/// `--paginate` run without recompiling either.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pipeline<'a> {
    pub fields: Option<&'a [String]>,
    pub encoding: Encoding,
    pub jq: Option<&'a Filter>,
    pub template: Option<&'a Template>,
}

impl<'a> Pipeline<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn fields(mut self, fields: Option<&'a [String]>) -> Self {
        self.fields = fields;
        self
    }

    #[must_use]
    pub fn encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    #[must_use]
    pub fn jq(mut self, filter: Option<&'a Filter>) -> Self {
        self.jq = filter;
        self
    }

    #[must_use]
    pub fn template(mut self, template: Option<&'a Template>) -> Self {
        self.template = template;
        self
    }

    /// True when the pipeline asks for machine-readable output, which is how the command layer
    /// decides to skip its human table (and its `Showing N of M` banner).
    pub fn is_explicit(&self) -> bool {
        self.fields.is_some() || self.jq.is_some() || self.template.is_some()
    }

    /// Project, then run `--jq`. Returns every result the filter produced.
    ///
    /// Without `--jq` this is a single-element vector, so callers do not need two code paths.
    pub fn transform(&self, value: Value) -> Result<Vec<Value>, Error> {
        let projected = match self.fields {
            Some(fields) => project::project(value, fields)?,
            None => value,
        };
        match self.jq {
            Some(filter) => filter.run(&projected),
            None => Ok(vec![projected]),
        }
    }

    /// Transform and render one JSON document.
    ///
    /// On a terminal, control characters in the data are made visible (see [`escape`]); a pipe
    /// and a file get them as they are.
    pub fn render(&self, value: Value, term: &Term, out: &mut impl Write) -> Result<(), Error> {
        self.write(value, term, Shape::Document, out)
    }

    /// Transform and render one record of an open-ended stream: like [`Pipeline::render`], but
    /// JSON is always one compact line (NDJSON, so `while read -r line` works on a terminal too),
    /// and CSV writes its header only when `header` says so.
    pub fn render_record(
        &self,
        value: Value,
        term: &Term,
        header: csv::Header,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        self.write(value, term, Shape::Record(header), out)
    }

    fn write(
        &self,
        value: Value,
        term: &Term,
        shape: Shape,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        let results = self.transform(value)?;
        if let Some(template) = self.template {
            for value in &results {
                let shown = escape::guarded(term).then(|| escape::visible_value(value));
                let text = template.render(shown.as_ref().unwrap_or(value), term)?;
                out.write_all(text.as_bytes())?;
                // A record is a line: a template that did not end its own gets one, or the next
                // record would run on from it. One that printed nothing for this record (an
                // `if` that did not hold) prints no empty line either.
                if matches!(shape, Shape::Record(_)) && !text.is_empty() && !text.ends_with('\n') {
                    out.write_all(b"\n")?;
                }
            }
            return Ok(());
        }
        if self.jq.is_some() {
            // jq's own output rules: strings raw, everything else compact JSON, one per line.
            jq::write_results(&results, term, out)?;
            return Ok(());
        }
        if let (Encoding::Csv, Some(fields)) = (self.encoding, self.fields) {
            let header = match shape {
                Shape::Document => csv::Header::Write,
                Shape::Record(header) => header,
            };
            for value in &results {
                csv::write_rows(value, fields, header, term, out)?;
            }
            return Ok(());
        }
        for value in &results {
            match shape {
                Shape::Document => write_json(value, term, out)?,
                Shape::Record(_) => {
                    let line = serde_json::to_string(value).map_err(io::Error::other)?;
                    let shown = escape::guarded(term).then(|| escape::visible_json(&line));
                    out.write_all(shown.as_deref().unwrap_or(&line).as_bytes())?;
                    out.write_all(b"\n")?;
                }
            }
        }
        Ok(())
    }
}

/// What [`Pipeline`] is writing: a whole document, or one record of a stream.
#[derive(Debug, Clone, Copy)]
enum Shape {
    Document,
    Record(csv::Header),
}

/// Serialize a JSON document: **pretty on a TTY, compact when piped.**
///
/// A human reading a 40-field pull request needs the indentation; a program reading it wants
/// one line per document so `while read -r line` works, and pretty-printing costs bytes for no
/// benefit. `gh` makes the same split, and scripts rely on it.
pub fn write_json(value: &Value, term: &Term, out: &mut impl Write) -> io::Result<()> {
    if term.tty {
        let pretty = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
        out.write_all(escape::visible_json(&pretty).as_bytes())?;
    } else {
        serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
    }
    out.write_all(b"\n")
}

/// Mime types that are safe to print to a terminal.
///
/// Everything else is treated as binary. The allowlist direction matters: a mime type we have
/// never seen should default to "do not dump this to the user's terminal", because the cost of
/// being wrong is a wedged terminal, not a missing byte.
fn is_text_mime(mime: &str) -> bool {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    m.starts_with("text/")
        || m.ends_with("+json")
        || m.ends_with("+xml")
        || matches!(
            m.as_str(),
            "application/json" | "application/ld+json" | "application/xml" | "application/x-yaml"
        )
}

/// Refuse to write binary data to a terminal.
///
/// This is `curl`'s guard, and it exists because a few kilobytes of a zip file interpreted as
/// terminal input will change the character set, disable line wrapping, or leave the terminal
/// in a state that needs `reset`. The remedy is named in the message, because "binary output
/// can mess up your terminal" without a next step is just an obstacle.
pub fn guard_binary(mime: &str, term: &Term, dest: &Dest, force: bool) -> Result<(), Error> {
    if force || matches!(dest, Dest::File(_)) || !term.tty || is_text_mime(mime) {
        return Ok(());
    }
    Err(usage(format!(
        "refusing to write {mime} to the terminal; it would likely corrupt your session.\n\
         redirect it with `--output FILE`, pipe it somewhere, or pass --force to override"
    )))
}

/// Stream a `Bytes` payload to its destination, returning the byte count.
///
/// Streamed rather than buffered so a 2 GB release asset never lands in RAM.
pub fn write_bytes(
    mime: &str,
    body: &mut dyn Read,
    dest: &Dest,
    term: &Term,
    force: bool,
) -> Result<u64, Error> {
    let mut out = open_body(mime, dest, term, force)?;
    let n = io::copy(body, &mut out)?;
    out.finish()?;
    Ok(n)
}

/// The destination for a body the server sent as it is, once it is known that it may go there:
/// binary data is refused on a terminal ([`guard_binary`]), and text is shown on one without any
/// of its escapes. A file is replaced by [`Whole::finish`], once all of the body is there.
///
/// `--force` is for binary data, which then goes out untouched.
pub fn open_body(
    mime: &str,
    dest: &Dest,
    term: &Term,
    force: bool,
) -> Result<Whole<'static>, Error> {
    guard_binary(mime, term, dest, force)?;
    Ok(match dest {
        Dest::Stdout if !is_text_mime(mime) => Whole::direct(unguarded_stdout()),
        Dest::Stdout => Whole::direct(server_text(open_dest(dest)?, term)),
        Dest::File(_) => Whole::open(dest)?,
    })
}

/// `out`, for text the server sent and fjo prints as it is: on a terminal none of its escapes
/// pass, not even a colour, because none of them is fjo's.
pub fn server_text<'a>(out: Box<dyn Write + 'a>, term: &Term) -> Box<dyn Write + 'a> {
    if escape::guarded(term) { Box::new(escape::Guard::text_only(out)) } else { out }
}

/// Standard output, as a command's primary output reaches it: the one way anything a command
/// prints gets to stdout, almost always through the output facade (`cmd::support::emit`) built on
/// it. On a terminal it shows control characters rather than sending them; see [`escape`].
///
/// Anywhere else, `std::io::stdout` and `println!` are compile errors (`clippy.toml`, and the lint
/// in `lib.rs`), because output written past this one is output that `--output` does not catch and
/// that a terminal would act on.
///
/// A dry run of a write with `--json` or `--jq` promises that stdout carries the JSON report and
/// nothing else, so `fjo … --dry-run --json | jq` always parses (see
/// [`crate::session::report_owns_stdout`]). The report is written by `crate::exit` after the
/// command, to [`process_stdout`]; whatever the command prints on the way here (a table, a "nothing
/// to do" line) goes to stderr instead, where a person still sees it.
///
/// Under test, a thread that installed a `capture::Buffer` gets that instead, which is how a
/// whole command run in-process has what it printed asserted on.
pub fn stdout() -> Box<dyn Write> {
    #[cfg(test)]
    if let Some(buf) = capture::installed() {
        return Box::new(buf);
    }
    match Stream::current() {
        Stream::Stdout => process_stdout(),
        Stream::Stderr => stderr(),
    }
}

/// [`stdout`] with nothing between the command and the stream: for binary data `--force` sent to
/// a terminal.
fn unguarded_stdout() -> Box<dyn Write> {
    match Stream::current() {
        Stream::Stdout => Box::new(raw_stdout()),
        Stream::Stderr => Box::new(raw_stderr()),
    }
}

/// The process stream a command's output reaches through [`stdout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// The process's stdout: the usual case.
    Stdout,
    /// stderr, because the dry run's JSON report owns stdout.
    Stderr,
}

impl Stream {
    /// Where [`stdout`] writes in this invocation.
    pub fn current() -> Self {
        if crate::session::report_owns_stdout() { Self::Stderr } else { Self::Stdout }
    }
}

/// The process's own standard output, whatever [`stdout`] is: for the dry-run report, which comes
/// after the command and owns stdout in its JSON mode, and for the final flush in
/// [`crate::exit`]. A command's output never goes here directly.
pub fn process_stdout() -> Box<dyn Write> {
    if Term::detect_stdout().tty {
        Box::new(escape::Guard::new(raw_stdout()))
    } else {
        Box::new(raw_stdout())
    }
}

static MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// From now on, whatever this process would say on standard error is said to nobody: for a shell's
/// completion, where it would land on the line being typed. For every thread, and for good.
pub fn mute() {
    MUTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

static TYPED: std::sync::OnceLock<Typed> = std::sync::OnceLock::new();

/// From now on, mask the credentials in `arguments`, the command line and the addresses in the
/// environment, in whatever this process says on standard error. The messages mask what they quote; this has what they cannot tell.
pub fn hide_typed<S: AsRef<str>>(arguments: impl IntoIterator<Item = S>) {
    let typed = Typed::of(arguments);
    if !typed.is_empty() {
        let _ = TYPED.set(typed);
    }
}

/// Holds what is written until it is flushed or dropped, and passes it on without the credentials
/// of `typed`: one may come in several pieces.
struct Hiding<'a> {
    typed: &'a Typed,
    held: Vec<u8>,
    to: Box<dyn Write>,
}

impl Write for Hiding<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.held.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let held = std::mem::take(&mut self.held);
        self.to.write_all(self.typed.masked(&String::from_utf8_lossy(&held)).as_bytes())?;
        self.to.flush()
    }
}

impl Drop for Hiding<'_> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Standard error, likewise: the one place it is taken, and guarded on a terminal.
///
/// `FJO_FORCE_TTY` counts as a terminal here too: someone reads what it is set for.
///
/// Under test, a thread inside `capture::said_by` writes to that instead.
pub fn stderr() -> Box<dyn Write> {
    if MUTED.load(std::sync::atomic::Ordering::Relaxed) {
        return Box::new(io::sink());
    }
    #[cfg(test)]
    if let Some(buf) = capture::said() {
        return Box::new(buf);
    }
    let to: Box<dyn Write> = if tty::stderr_is_terminal() || Term::detect().tty {
        Box::new(escape::Guard::diagnostics(raw_stderr()))
    } else {
        Box::new(raw_stderr())
    };
    match TYPED.get() {
        Some(typed) => Box::new(Hiding { typed, held: Vec::new(), to }),
        None => to,
    }
}

/// `text` as [`stderr`] would say it, for a report on standard output that quotes a refusal.
pub fn without_typed(text: String) -> String {
    match TYPED.get() {
        Some(typed) => typed.masked(&text).into_owned(),
        None => text,
    }
}

/// Whether [`stderr`] has something to mask, and so has to have everything.
pub fn hides_typed() -> bool {
    TYPED.get().is_some()
}

#[expect(clippy::disallowed_methods, reason = "this is the one place")]
fn raw_stdout() -> io::Stdout {
    io::stdout()
}

#[expect(clippy::disallowed_methods, reason = "this is the one place")]
fn raw_stderr() -> io::Stderr {
    io::stderr()
}

/// The `--output <file>` destination for a text or JSON payload.
pub fn open_dest(dest: &Dest) -> io::Result<Box<dyn Write>> {
    match dest {
        Dest::Stdout => Ok(stdout()),
        // `--output` under a JSON dry-run report is the report's: the command's own output goes
        // to stderr, as it does from stdout (see `crate::session::report_owns_stdout`).
        Dest::File(path) if crate::session::report_owns_output(path) => Ok(stderr()),
        Dest::File(path) => Ok(Box::new(create_file(path)?)),
    }
}

/// What `render` writes, whole: rendering can fail on the data (a `--jq` that indexes a string),
/// and a destination opened before that has already lost what it held.
pub fn rendered(render: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    render(&mut out)?;
    Ok(out)
}

/// Write what `render` produces to `dest`, which is opened only once rendering has succeeded (see
/// [`rendered`]). For output outside the facade: layer 1, layer 2 and the field listing.
pub fn write_rendered(
    dest: &Dest,
    render: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
) -> Result<(), Error> {
    let document = rendered(render)?;
    let mut out = open_dest(dest)?;
    out.write_all(&document)?;
    Ok(out.flush()?)
}

/// A shared byte buffer standing in for a standard stream, so tests can read what a command wrote.
#[cfg(test)]
pub mod capture {
    use std::cell::RefCell;
    use std::io::{self, Write};
    use std::rc::Rc;

    /// The bytes written so far. Clones share them.
    #[derive(Debug, Clone, Default)]
    pub struct Buffer(Rc<RefCell<Vec<u8>>>);

    impl Buffer {
        /// What was written, as text.
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.bytes()).into_owned()
        }

        /// What was written, byte for byte.
        pub fn bytes(&self) -> Vec<u8> {
            self.0.borrow().clone()
        }
    }

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    thread_local! {
        static STDOUT: RefCell<Option<Buffer>> = const { RefCell::new(None) };
        static STDERR: RefCell<Option<Buffer>> = const { RefCell::new(None) };
    }

    /// Send this thread's [`super::stdout`] into a fresh buffer until [`release`].
    pub fn install() -> Buffer {
        let buf = Buffer::default();
        STDOUT.with(|s| *s.borrow_mut() = Some(buf.clone()));
        buf
    }

    /// What `run` writes to this thread's [`super::stderr`].
    pub fn said_by<T>(run: impl FnOnce() -> T) -> (T, String) {
        let buf = install_stderr();
        let out = run();
        release_stderr();
        (out, buf.text())
    }

    pub(super) fn said() -> Option<Buffer> {
        STDERR.with(|s| s.borrow().clone())
    }

    /// Give this thread its real standard output back.
    pub fn release() {
        STDOUT.with(|s| *s.borrow_mut() = None);
    }

    /// [`install`], for [`super::stderr`], until [`release_stderr`]: [`said_by`] for a test that
    /// awaits in between.
    pub fn install_stderr() -> Buffer {
        let buf = Buffer::default();
        STDERR.with(|s| *s.borrow_mut() = Some(buf.clone()));
        buf
    }

    /// Give this thread its real standard error back.
    pub fn release_stderr() {
        STDERR.with(|s| *s.borrow_mut() = None);
    }

    pub(super) fn installed() -> Option<Buffer> {
        STDOUT.with(|s| s.borrow().clone())
    }
}

/// A destination file, created or truncated — every time, whatever was opened before. The
/// opening is noted for the session, which remembers it only if it is `--output`'s file (see
/// [`crate::session::note_opened`]).
fn create_file(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::File::create(path)?;
    crate::session::note_opened(path);
    Ok(file)
}

/// Refuse an `--output` nothing could be written to, before the command does anything: found out
/// only when printing, it would hide the answer to a write that has already happened.
///
/// The file is neither created nor changed, since the command may yet fail and leave it as it was.
/// A device or a pipe is taken as it is: opening one can block or lose data.
pub fn check_writable(path: &Path) -> Result<(), Error> {
    let refused = |why: &dyn std::fmt::Display| {
        forgejo_core::error::usage(format!("cannot write --output {}: {why}", path.display()))
    };
    match std::fs::metadata(path) {
        Ok(found) if found.is_dir() => Err(refused(&"it is a directory")),
        Ok(found) if found.is_file() => {
            let opened = std::fs::OpenOptions::new().write(true).open(path);
            opened.map(drop).map_err(|e| refused(&e))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let target = end_of_links(path).map_err(|e| refused(&e))?;
            // As written: `Path` drops a last `.`, and would read `missing/.` as a file to create.
            let written = target.to_string_lossy();
            let last = written.rsplit(std::path::is_separator).next().unwrap_or_default();
            if matches!(last, "" | "." | "..") {
                return Err(refused(&"there is no such directory"));
            }
            let parent = parent_of(&target);
            can_create_in(parent).map_err(|e| refused(&format!("{}: {e}", parent.display())))
        }
        Err(e) => Err(refused(&e)),
    }
}

/// The file that writing `path` creates: `path` itself, or what the links there lead to.
fn end_of_links(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    // As many as Linux follows. A loop is refused by the lookup before this one, unless the links
    // change meanwhile.
    for _ in 0..40 {
        match std::fs::read_link(&target) {
            Ok(next) => target = parent_of(&target).join(next),
            Err(_) => return Ok(target),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    }
}

#[cfg(unix)]
fn can_create_in(dir: &Path) -> io::Result<()> {
    use rustix::fs::{Access, access};
    if !std::fs::metadata(dir)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(access(dir, Access::WRITE_OK | Access::EXEC_OK)?)
}

/// Windows has no `access(2)`, and a directory's read-only attribute does not mean read-only.
#[cfg(not(unix))]
fn can_create_in(dir: &Path) -> io::Result<()> {
    if std::fs::metadata(dir)?.is_dir() { Ok(()) } else { Err(io::ErrorKind::NotADirectory.into()) }
}

/// `--output`'s file for the dry-run report, which comes after the command: appended to when the
/// command already wrote there, so neither overwrites the other, and created otherwise.
pub fn open_report_file(path: &Path) -> io::Result<std::fs::File> {
    if crate::session::output_written() {
        std::fs::OpenOptions::new().create(true).append(true).open(path)
    } else {
        std::fs::File::create(path)
    }
}

/// Path helper for the common "did the user ask for a file?" check.
pub fn dest_for(output: Option<&Path>) -> Dest {
    match output {
        Some(p) => Dest::File(p.to_path_buf()),
        None => Dest::Stdout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::error::ErrorKind;
    use serde_json::json;

    const FIELDS: &[FieldSpec] = &[
        FieldSpec { name: "number", kind: FieldKind::Int, doc: "index" },
        FieldSpec { name: "title", kind: FieldKind::Str, doc: "title" },
        FieldSpec { name: "state", kind: FieldKind::Str, doc: "state" },
    ];

    fn prs() -> Value {
        json!([
            {"number": 1, "title": "add a thing", "state": "open", "body": "long body"},
            {"number": 22, "title": "fix a thing", "state": "closed", "body": "another"}
        ])
    }

    fn render(p: &Pipeline, term: &Term) -> String {
        let mut buf = Vec::new();
        p.render(prs(), term, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// Bug this prevents: running `--jq` before projection. With the wrong order,
    /// `--json number --jq '.[0]'` would return the full object because the filter saw the
    /// unprojected document, and `fjo` would disagree with `gh` on a flag combination users
    /// actually type.
    #[test]
    fn projection_happens_before_jq() {
        let filter = Filter::compile(".[0]").unwrap();
        let fields = vec!["number".to_string()];
        let p = Pipeline::new().fields(Some(&fields)).jq(Some(&filter));
        assert_eq!(render(&p, &Term::piped()), "{\"number\":1}\n");
    }

    /// Bug this prevents: pretty-printing into a pipe (or compacting on a terminal), either of
    /// which breaks a habit `gh` established.
    #[test]
    fn json_is_pretty_on_a_tty_and_compact_when_piped() {
        let fields = vec!["number".to_string(), "title".to_string()];
        let p = Pipeline::new().fields(Some(&fields));
        let piped = render(&p, &Term::piped());
        assert_eq!(piped.lines().count(), 1, "{piped}");
        let tty = render(&p, &Term::tty(80));
        assert!(tty.lines().count() > 1, "{tty}");
        // Same data, so the compact form must be recoverable from the pretty one.
        let a: Value = serde_json::from_str(&piped).unwrap();
        let b: Value = serde_json::from_str(&tty).unwrap();
        assert_eq!(a, b);
    }

    /// Bug this prevents: an issue title that retitles the reader's window, or hides the rows
    /// around it, because `--json` was the only output that escaped it. A pipe still gets the
    /// bytes the server sent.
    #[test]
    fn control_characters_reach_a_pipe_and_never_a_terminal() {
        let hostile = "a\x1b]0;x\x07\u{9b}2Jb";
        let doc = json!([{ "title": hostile, "number": 1 }]);
        let fields = vec!["title".to_owned()];
        let (jq, nested) =
            (Filter::compile(".[].title").unwrap(), Filter::compile("map(.title)").unwrap());
        let template = Template::parse("{{range .}}{{.title}}{{tablerow .title}}{{end}}").unwrap();
        let record = Template::parse("{{.title}}").unwrap();
        let pipelines = [
            Pipeline::new().fields(Some(&fields)),
            Pipeline::new().fields(Some(&fields)).encoding(Encoding::Csv),
            Pipeline::new().jq(Some(&jq)),
            Pipeline::new().jq(Some(&nested)),
            Pipeline::new().template(Some(&template)),
        ];
        let mut term = Term::tty(80);
        for color in [false, true] {
            term.color = color;
            for p in &pipelines {
                let mut buf = Vec::new();
                p.render(doc.clone(), &term, &mut buf).unwrap();
                let shown = String::from_utf8(buf).unwrap();
                assert!(!shown.chars().any(|c| c.is_control() && c != '\n'), "{shown:?}");
                assert!(shown.contains("]0;x"), "still legible: {shown:?}");
            }
            // One record of a stream, in each of its forms.
            let records = [
                Pipeline::new(),
                Pipeline::new().fields(Some(&fields)).encoding(Encoding::Csv),
                Pipeline::new().template(Some(&record)),
            ];
            for p in &records {
                let mut buf = Vec::new();
                p.render_record(doc[0].clone(), &term, csv::Header::Skip, &mut buf).unwrap();
                let shown = strip_ansi(&String::from_utf8(buf).unwrap());
                assert!(!shown.chars().any(|c| c.is_control() && c != '\n'), "{shown:?}");
                assert!(shown.contains("]0;x"), "still legible: {shown:?}");
            }
            let mut table = Table::new(&term);
            table.headers(["TITLE"]).row([hostile]);
            assert!(!strip_ansi(&table.render_to_string()).contains(['\x07', '\u{9b}']));
        }
        for p in &pipelines[1..3] {
            let mut buf = Vec::new();
            p.render(doc.clone(), &Term::piped(), &mut buf).unwrap();
            assert!(String::from_utf8(buf).unwrap().contains(hostile));
        }
    }

    /// The full triad on one document, both output modes. This is the golden that would catch a
    /// stage being reordered, skipped, or double-applied.
    #[test]
    fn pipeline_goldens() {
        let filter = Filter::compile(".[] | .title").unwrap();
        let template = Template::parse("{{range .}}{{tablerow .number .state}}{{end}}").unwrap();
        let fields = vec!["number".to_string(), "state".to_string()];
        let mut report = String::new();
        for (label, p) in [
            ("bare", Pipeline::new()),
            ("--json", Pipeline::new().fields(Some(&fields))),
            ("--jq", Pipeline::new().jq(Some(&filter))),
            ("--template", Pipeline::new().template(Some(&template))),
            (
                "--json + --template",
                Pipeline::new().fields(Some(&fields)).template(Some(&template)),
            ),
        ] {
            report.push_str(&format!("== {label} / tty\n{}", render(&p, &Term::tty(80))));
            report.push_str(&format!("== {label} / piped\n{}", render(&p, &Term::piped())));
        }
        insta::assert_snapshot!(report);
    }

    /// Bug this prevents: `is_explicit` returning false when only `--template` was given, so
    /// the command layer prints its human table *and* the template output.
    #[test]
    fn is_explicit_covers_all_three_flags() {
        let filter = Filter::compile(".").unwrap();
        let template = Template::parse("x").unwrap();
        let fields = vec!["number".to_string()];
        assert!(!Pipeline::new().is_explicit());
        assert!(Pipeline::new().fields(Some(&fields)).is_explicit());
        assert!(Pipeline::new().jq(Some(&filter)).is_explicit());
        assert!(Pipeline::new().template(Some(&template)).is_explicit());
    }

    /// Bug this prevents: dumping a zip file to the user's terminal and wedging it. Also
    /// prevents the over-correction: refusing when the user *did* redirect, piped, or forced.
    #[test]
    fn binary_to_a_tty_is_refused_unless_forced() {
        let tty = Term::tty(80);
        let zip = "application/zip";
        assert!(guard_binary(zip, &tty, &Dest::Stdout, false).is_err());
        assert!(guard_binary(zip, &tty, &Dest::Stdout, true).is_ok());
        assert!(guard_binary(zip, &tty, &Dest::File("/tmp/x".into()), false).is_ok());
        assert!(guard_binary(zip, &Term::piped(), &Dest::Stdout, false).is_ok());
        // Text is always fine.
        for mime in [
            "text/plain",
            "text/plain; charset=utf-8",
            "text/html",
            "application/json",
            "application/ld+json",
        ] {
            assert!(guard_binary(mime, &tty, &Dest::Stdout, false).is_ok(), "{mime}");
        }
        // An unknown mime defaults to binary, because a wedged terminal is worse.
        assert!(guard_binary("application/x-forgejo-blob", &tty, &Dest::Stdout, false).is_err());
    }

    /// Bug this prevents: the refusal message being a dead end. Every local error owes the user
    /// a next step, and this one has three.
    #[test]
    fn the_refusal_names_a_remedy() {
        let err =
            guard_binary("application/zip", &Term::tty(80), &Dest::Stdout, false).unwrap_err();
        let ErrorKind::Usage(message) = &*err.kind else { panic!() };
        assert!(message.contains("--output"), "{message}");
        assert!(message.contains("--force"), "{message}");
    }

    /// Bug this prevents: `write_bytes` buffering the body, so a large artifact is read into
    /// memory before being written.
    #[test]
    fn bytes_stream_to_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        let mut body: &[u8] = b"PK\x03\x04binary";
        let n = write_bytes(
            "application/zip",
            &mut body,
            &Dest::File(path.clone()),
            &Term::tty(80),
            false,
        )
        .unwrap();
        assert_eq!(n, 10);
        assert_eq!(std::fs::read(&path).unwrap(), b"PK\x03\x04binary");
    }

    /// The bare-`--json` path, end to end, in both modes — this is the divergence from `gh`
    /// (stdout, exit 0) and the reason it exists.
    #[test]
    fn bare_json_discovery_end_to_end() {
        assert_eq!(project::resolve("", FIELDS).unwrap(), Selection::Discover);
        let mut piped = Vec::new();
        project::write_field_list(FIELDS, &Term::piped(), &mut piped).unwrap();
        assert_eq!(String::from_utf8(piped).unwrap(), "number\ntitle\nstate\n");

        let mut tty = Vec::new();
        project::write_field_list(FIELDS, &Term::tty(80), &mut tty).unwrap();
        let tty = String::from_utf8(tty).unwrap();
        assert!(tty.contains("number  int     index"), "{tty}");

        // `--json a,b` on the same table selects rather than discovers.
        assert_eq!(
            project::resolve("number,title", FIELDS).unwrap(),
            Selection::Fields(vec!["number".into(), "title".into()])
        );
    }

    /// Bug this prevents: a command printing with `println!` or a handle of its own from
    /// `io::stdout()`. Such a write ignores `--output`, lands in the middle of a dry run's JSON
    /// report (which owns stdout), and is invisible to a test that captures what a command
    /// printed. Everything a command prints goes through [`stdout`], directly or through the
    /// output facade (`cmd::support::emit`) built on it; only this module names the process's
    /// stdout.
    #[test]
    fn nothing_outside_the_output_module_writes_to_stdout_itself() {
        let offenders: Vec<String> = crate::cmd::support::testing::shipping_source()
            .into_iter()
            .filter(|line| !line.file.starts_with("output/"))
            .filter(|line| {
                let code = line.text.split("//").next().unwrap_or("");
                code.contains("io::stdout") || prints(code)
            })
            .map(|line| format!("{}:{}: {}", line.file, line.number, line.text))
            .collect();
        assert!(
            offenders.is_empty(),
            "print through crate::output::stdout or the output facade:\n{}",
            offenders.join("\n")
        );
    }

    /// Whether `code` invokes `print!` or `println!` (and not `eprint!`/`eprintln!`, which write
    /// to stderr).
    fn prints(code: &str) -> bool {
        ["print!", "println!"].iter().any(|mac| {
            code.match_indices(mac)
                .any(|(at, _)| !code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
    }

    #[test]
    fn the_print_scan_tells_stdout_from_stderr() {
        assert!(prints("println!(\"{x}\");"));
        assert!(prints("    print!(\"{}\", body);"));
        assert!(prints("std::println!();"));
        assert!(!prints("eprintln!(\"debug\");"));
        assert!(!prints("eprint!(\"x\");"));
        assert!(!prints("my_println!(x)"));
    }
}
