//! The output facade: one way for a command to answer `--json`, `--jq`, `--template`, `--csv` and
//! `--output`, and to print its human view.
//!
//! A command goes through it in two steps, because they happen at two different times:
//!
//! 1. [`Emit::prepare`], **before the runtime exists**. It validates `--json` against the
//!    command's [`FieldTable`], answers a bare `--json` with the field list (and the command
//!    stops: [`Prepared::Listed`]), and compiles `--jq` and `--template`, so a typo in any of the
//!    three is a usage error before anything is sent. Field discovery needs no host, no token and
//!    no network.
//! 2. [`Emit::bind`], once the terminal is known, and then one of [`Emit::one`],
//!    [`Emit::one_text`], [`Emit::list`], [`Emit::detail`], [`Emit::json`], [`Emit::line`] or
//!    [`Emit::text`]. Each decides between the machine document and the human view, so a command
//!    never makes that decision itself and cannot print a table into a pipe that asked for JSON.
//!
//! The destination is a [`Sink`]: whatever `--output` named, or stdout. A test swaps in a buffer
//! with [`Emit::to`] and asserts on the bytes, with no process and no terminal. A file is drawn
//! for as a pipe is, whatever terminal the command runs on: `fjo pr diff 5 --output fix.patch`
//! is read by `git apply`, not by a person, so it gets no colour, padding or banner.

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;

use forgejo_client::meta_types::FieldSpec as GenSpec;
use forgejo_core::error::{Error, ErrorKind, Result, StepFailure};
use serde::Serialize;
use serde_json::Value;

use super::machine::Triad;
use super::{banner, fields, note, truncation_banner, usage};
use crate::global::GlobalOpts;
use crate::output::{self, FieldSpec, Selection, Table, Term, project};

/// What `--json` can select, for one command.
#[derive(Debug, Clone, Copy)]
pub enum FieldTable {
    /// The response shape of a generated operation, by its id (`"repoListHooks"`).
    ///
    /// Not always the operation the command calls: `fjo admin repo list` calls `repoSearch` but
    /// emits the repositories inside `data`, so it names `repoGet`.
    Op(&'static str),
    /// A generated model's field table (`forgejo_client::fields::FIELDS_PULL_REQUEST`), for output
    /// that is a resource but not the whole response of any one operation.
    Model(&'static [GenSpec]),
    /// A command-local document: one `fjo` computes rather than fetches (`times list --total`,
    /// a project board). `docs/porcelain-conventions.md` forbids inventing field names for an API
    /// document; this is the case it allows, where the document is not the API's.
    Local(&'static [FieldSpec]),
    /// No selectable fields: `--json` is refused, naming why (`"`wiki view` prints the page's
    /// markdown, not a JSON document"`), while `--jq` and `--template` still apply to whatever
    /// document the command does produce.
    None(&'static str),
    /// The command prints prose or text and no document at all, so `--json`, `--csv`, `--jq` and
    /// `--template` are all refused, naming why, before anything is sent: a filter that silently
    /// did nothing would read as success, and by then the write has happened.
    Prose(&'static str),
}

impl FieldTable {
    /// A write whose only output is a note on stderr (a delete answered with 204).
    pub const REPORTS: Self = Self::Prose(REPORTS);

    /// A command that prints a line for a person: a confirmation, a name.
    pub const MESSAGE: Self = Self::Prose(MESSAGE);

    /// The selectable fields, as a bare `--json` lists them; empty when there are none.
    pub fn specs(self) -> Vec<FieldSpec> {
        match self {
            Self::Op(op_id) => fields::for_op(op_id),
            Self::Model(table) => fields::for_table(table),
            Self::Local(table) => table.to_vec(),
            Self::None(_) | Self::Prose(_) => Vec::new(),
        }
    }

    /// The fields `--json` may name, or why it may name none.
    fn selectable(self, globals: &GlobalOpts) -> Result<Vec<FieldSpec>> {
        let flag = globals.fields_flag();
        match self {
            Self::Op(op_id) => {
                let specs = fields::for_op(op_id);
                if specs.is_empty() {
                    return Err(usage(format!(
                        "no selectable {flag} fields for `{op_id}`. Use --jq to filter the \
                         response."
                    )));
                }
                Ok(specs)
            }
            Self::Model(_) | Self::Local(_) => Ok(self.specs()),
            Self::None(why) | Self::Prose(why) => Err(no_fields(globals, why)),
        }
    }
}

/// Why [`FieldTable::REPORTS`] has no document.
pub const REPORTS: &str = "this command reports what it changed on stderr and prints no document";

/// Why [`FieldTable::MESSAGE`] has no document.
pub const MESSAGE: &str = "this command prints a message, not a document";

/// Refuse `--json`, `--csv`, `--jq` and `--template` for a command that prints no document, `why`
/// saying what it prints instead.
///
/// The one rule for such a command. [`Emit::prepare`] applies it to [`FieldTable::Prose`]; one
/// that prints without a table (`auth`, `config set`) calls it before it does anything. Under a
/// dry run of a write the flags ask for the report and are gone by now
/// ([`GlobalOpts::validate`]), so nothing is refused.
pub fn no_document(globals: &GlobalOpts, why: &str) -> Result<()> {
    if globals.json.is_some() {
        return Err(no_fields(globals, why));
    }
    if globals.wants_machine_output() {
        return Err(nothing_to_filter(why, globals.machine_flag()));
    }
    Ok(())
}

fn nothing_to_filter(why: &str, flag: &str) -> Error {
    usage(format!("{why}, so {flag} has nothing to work on; drop {flag}"))
}

/// The refusal of `--json` (or `--csv`) by a command with no fields to select, `why` saying what it
/// prints instead.
fn no_fields(globals: &GlobalOpts, why: &str) -> Error {
    let flag = globals.fields_flag();
    usage(format!("{why}, so there are no {flag} fields to select; drop {flag}"))
}

/// What `--json` resolved to.
#[derive(Debug)]
enum Json {
    /// `--json` was absent, or named fields that validated. Carry them into the pipeline.
    Fields(Option<Vec<String>>),
    /// Bare `--json`: the field list has been printed and the command is finished.
    Listed,
}

/// Resolve `--json` against `table`: the validated field list, or the field listing printed.
fn select(globals: &GlobalOpts, table: FieldTable) -> Result<Json> {
    let Some(raw) = globals.json.as_deref() else { return Ok(Json::Fields(None)) };
    let specs = table.selectable(globals)?;
    match project::resolve(raw, &specs)? {
        Selection::Discover => {
            fields::print_list(globals, &specs)?;
            Ok(Json::Listed)
        }
        Selection::Fields(f) => Ok(Json::Fields(Some(f))),
    }
}

/// The result of answering the output flags before any request.
pub enum Prepared {
    /// Carry on: this is the command's output channel.
    Ready(Emit),
    /// Bare `--json` printed the field list. The command is finished and must return `Ok(())`
    /// without making a request.
    Listed,
}

/// Where a command's primary output goes.
#[derive(Debug, Clone)]
pub enum Sink {
    /// `--output`'s file, or stdout when it is `None`.
    Output(Option<PathBuf>),
    /// A buffer a test reads back.
    #[cfg(test)]
    Buffer(output::capture::Buffer),
    /// A reader that has gone away (`fjo … | head -1`): every write fails with `BrokenPipe`.
    #[cfg(test)]
    ClosedPipe,
}

/// The writer behind [`Sink::ClosedPipe`].
#[cfg(test)]
struct ClosedPipe;

#[cfg(test)]
impl Write for ClosedPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The destination.
pub(crate) enum Dest {
    /// `sink`, opened on the first write and held for the rest of the run: `--output`'s file is
    /// created (truncated) whenever it is opened, so reopening it per write would keep only the
    /// last write. Lazily, so a command that fails before printing leaves an existing file alone.
    Lazy { sink: Sink, open: Option<Box<dyn Write>> },
}

impl Dest {
    fn shared(sink: Sink) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self::Lazy { sink, open: None }))
    }

    /// The terminal output written here is drawn for, on a command running on `console`: the
    /// pipe's plain form for `--output`'s file (see [`output::Dest::drawn_for`]), and `console`
    /// for stdout or a test's buffer.
    fn drawn_for(&self, console: &Term) -> Term {
        let Self::Lazy { sink, .. } = self;
        match sink {
            Sink::Output(path) => output::dest_for(path.as_deref()).drawn_for(console),
            #[cfg(test)]
            Sink::Buffer(_) | Sink::ClosedPipe => *console,
        }
    }
}

/// One command's output channel: the compiled `--json`/`--jq`/`--template` triad, the terminal
/// description, and somewhere to write.
pub struct Emit {
    /// What the output is drawn for: [`Emit::console`], or a pipe when it goes to a file.
    term: Term,
    /// The terminal the command runs on, which the stderr notes are for.
    console: Term,
    /// Shared, not copied: a compiled filter and template are large, an `Emit` is moved around by
    /// value, and a document [`held`] for a plan's one array is printed through this triad.
    triad: Rc<Triad>,
    /// The flag that asked for machine output, as typed, for a refusal to name.
    machine_flag: &'static str,
    /// Shared with the documents [`held`] for a plan's one array, which are printed here after
    /// the last target.
    dest: Rc<RefCell<Dest>>,
    /// Whether [`Emit::record`] has written a record yet, so `--csv` writes its header once.
    streaming: bool,
}

impl Emit {
    /// Answer the output flags for a command whose `--json` selects from `table`.
    ///
    /// Call this **first**, before the runtime exists. A bare `--json` prints the field list and
    /// returns [`Prepared::Listed`]; an unknown field, a bad `--jq` and a bad `--template` are
    /// usage errors here rather than after a request (or a mutation). The result writes to
    /// `--output` or stdout; [`Emit::bind`] gives it the terminal.
    pub fn prepare(globals: &GlobalOpts, table: FieldTable) -> Result<Prepared> {
        if let FieldTable::Prose(why) = table {
            no_document(globals, why)?;
        }
        let triad = match select(globals, table)? {
            Json::Listed => return Ok(Prepared::Listed),
            Json::Fields(fields) => Triad::compile(globals, fields)?,
        };
        Ok(Prepared::Ready(Emit {
            // Until `bind`: the plainest form, so nothing styled reaches an unknown destination.
            term: Term::piped(),
            console: Term::piped(),
            triad: Rc::new(triad),
            machine_flag: globals.machine_flag(),
            dest: Dest::shared(Sink::Output(globals.output.clone())),
            streaming: false,
        }))
    }

    /// The output channel of a command that prints a message or a generated text and has already
    /// refused the output flags with [`no_document`], before it did anything.
    pub fn plain(globals: &GlobalOpts) -> Self {
        debug_assert!(!globals.wants_machine_output(), "refuse the flags with `no_document` first");
        Emit {
            term: Term::piped(),
            console: Term::piped(),
            triad: Rc::default(),
            machine_flag: globals.machine_flag(),
            dest: Dest::shared(Sink::Output(globals.output.clone())),
            streaming: false,
        }
    }

    /// Attach the terminal the command runs on (`rt.term()`). The human view is drawn for it on
    /// stdout, and as for a pipe in `--output`'s file.
    #[must_use]
    pub fn bind(mut self, term: &Term) -> Self {
        self.console = *term;
        self.term = self.dest.borrow().drawn_for(term);
        self
    }

    /// Write somewhere other than `--output`/stdout: a test's `Sink::Buffer`.
    #[must_use]
    pub fn to(mut self, sink: Sink) -> Self {
        self.dest = Dest::shared(sink);
        self.term = self.dest.borrow().drawn_for(&self.console);
        self
    }
}

impl Emit {
    /// The terminal the output is drawn for: the one the command runs on, or a pipe when the
    /// output goes to `--output`'s file. Draw anything this command prints with it, never with
    /// `rt.term()`, so a file gets what a pipe would.
    pub fn term(&self) -> &Term {
        &self.term
    }

    /// The terminal the command runs on, whatever `--output` names: for what goes to stderr or
    /// to the person at it (a note, a prompt), never for what is printed.
    pub fn console(&self) -> &Term {
        &self.console
    }

    /// True when the caller asked for machine-readable output, so the human view is skipped.
    ///
    /// All three flags, not just `--json`: a command that checked only `--json` would print the
    /// human table *and* the filtered document for `--jq`.
    pub fn machine(&self) -> bool {
        self.triad.is_explicit()
    }

    /// Whether the document asked for has `field` in it, so that what costs the server work is
    /// asked for only when it will be printed. The human view decides for itself.
    pub fn selects(&self, field: &str) -> bool {
        self.triad.selects(field)
    }

    /// Whether `text` will be in what is printed for `doc`: for what can be had only once.
    pub fn prints(&self, doc: &Value, text: &str) -> bool {
        let mut out = Vec::new();
        !self.machine()
            || self.triad.render(doc.clone(), &self.term, &mut out).is_ok()
                && String::from_utf8_lossy(&out).contains(text)
    }

    /// A new [`Table`] carrying this command's terminal description.
    pub fn table(&self) -> Table {
        Table::new(&self.term)
    }

    /// Emit one document: through the pipeline if machine output was asked for, otherwise as the
    /// table `human` fills.
    pub fn one<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.json(value);
        }
        let mut table = self.table();
        human(&mut table);
        self.write_table(&table).map_err(|e| after_a_write(e, || made_of(value)))
    }

    /// [`Emit::one`] for a human view that is already formatted text (a detail view, a status
    /// line), written as it is.
    pub fn one_text<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
        human: impl FnOnce(&Term) -> String,
    ) -> Result<()> {
        if self.machine() {
            return self.json(value);
        }
        let text = human(&self.term);
        self.write_bytes(text.as_bytes()).map_err(|e| after_a_write(e, || made_of(value)))
    }

    /// [`Emit::one`] for a view the command assembled itself as a [`Value`].
    pub fn value(&mut self, value: Value, human: impl FnOnce(&mut Table)) -> Result<()> {
        if self.machine() {
            return self.render_machine(value);
        }
        let mut table = self.table();
        human(&mut table);
        self.write_table(&table).map_err(|e| after_a_write(e, || made(&value)))
    }

    /// Emit a collection: the array under machine output, otherwise the table `human` fills
    /// with the banner `shown` asks for.
    ///
    /// An empty collection is **exit 0**: `[]` under `--json`, and for a human the note `shown`
    /// carries on stderr. `if fjo mirror list; then` tests reachability, not emptiness.
    pub fn list<T: Serialize>(
        &mut self,
        items: &[T],
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.json(items);
        }
        self.human_list(items.len(), shown, human)
    }

    /// [`Emit::list`] for a collection the command holds as the API's own array.
    pub fn list_value(
        &mut self,
        value: Value,
        count: usize,
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.render_machine(value);
        }
        self.human_list(count, shown, human)
    }

    fn human_list(
        &mut self,
        count: usize,
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if count == 0
            && let Empty::Note(message) = &shown.empty
        {
            return self.empty(message);
        }
        let mut table = self.table();
        human(&mut table);
        if let Some(text) = shown.banner(count, &self.term) {
            table.banner(text);
        }
        self.write_table(&table)?;
        if count == 0
            && let Empty::Table(message) = &shown.empty
        {
            note(&self.console, message);
        }
        Ok(())
    }

    /// Emit one object: the document under machine output, otherwise an aligned label/value
    /// block — a headerless [`Table`], so it pads on a terminal and is TSV in a pipe.
    pub fn detail(&mut self, value: Value, rows: Vec<(String, String)>) -> Result<()> {
        self.value(value, |table| {
            for (label, v) in rows {
                table.row([label, v]);
            }
        })
    }

    /// The machine path on its own: for a document with no human view (`mirror add` reports
    /// its result on stderr), or a response that has no sensible table (an array of strings).
    pub fn json<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let value = serde_json::to_value(value).map_err(|e| {
            // A generated model that will not serialise is a codegen bug, not user error, and
            // saying so beats a bare serde message.
            usage(format!("could not serialise the response for output: {e}"))
        })?;
        self.render_machine(value)
    }

    /// One item of an open-ended stream (a watch), written and flushed at once.
    ///
    /// Under machine output it is one compact JSON object per line (`--json` fields and `--jq` /
    /// `--template` applied per item), or one CSV row under `--csv` with the header before the
    /// first; otherwise the human line `human` returns, with a newline added. Nothing is
    /// buffered beyond the item, so a reader sees each one as it happens, and `--output`'s file
    /// receives every record of the run.
    pub fn record<T: Serialize + ?Sized>(
        &mut self,
        item: &T,
        human: impl FnOnce(&Term) -> String,
    ) -> Result<()> {
        if !self.machine() {
            let line = human(&self.term);
            return self.write_bytes(format!("{line}\n").as_bytes());
        }
        let value = super::to_value(item)?;
        let header = match self.streaming {
            true => output::csv::Header::Skip,
            false => output::csv::Header::Write,
        };
        // Rendered before the destination is opened, as [`print_document`] does.
        let (triad, term) = (&self.triad, &self.term);
        let record = output::rendered(|out| triad.render_record(value, term, header, out))?;
        self.streaming = true;
        self.write_bytes(&record)
    }

    /// The end of a stream that [`Emit::record`] printed: nothing more, except the header of a
    /// `--csv` that had no record, which is how an empty list is written there.
    pub fn end_of_stream(&mut self) -> Result<()> {
        if self.streaming || !self.triad.is_csv() {
            return self.nothing();
        }
        let (triad, term) = (&self.triad, &self.term);
        let header = output::rendered(|out| triad.render(Value::Array(Vec::new()), term, out))?;
        self.streaming = true;
        self.write_bytes(&header)
    }

    /// One line of prose on stdout (a URL, `✓ created board …`), with a newline added.
    ///
    /// Refused under `--json`/`--jq`/`--template`: prose is not a document a filter can work on,
    /// and a filter that silently did nothing would read as success.
    pub fn line(&mut self, text: &str) -> Result<()> {
        if self.machine() {
            return Err(nothing_to_filter(MESSAGE, self.machine_flag));
        }
        let written = self.write_bytes(format!("{text}\n").as_bytes());
        written.map_err(|e| after_a_write(e, || Some(text.to_owned())))
    }

    /// Text that is not a JSON document (job logs, a page's markdown), written **verbatim**.
    ///
    /// No newline is added: log text already ends with one, and a byte appended to a file
    /// someone redirected would corrupt a byte-for-byte comparison. Refused under machine
    /// output, like [`Emit::line`].
    pub fn text(&mut self, body: &str) -> Result<()> {
        self.render_text(|out| out.write_all(body.as_bytes()))
    }

    /// [`Emit::text`] for a renderer that writes into an [`std::io::Write`] (a man page, a
    /// completion script, a multi-section report) rather than returning a string.
    pub fn render_text(
        &mut self,
        render: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        if self.machine() {
            return Err(nothing_to_filter("this command returns plain text", self.machine_flag));
        }
        let mut text = Vec::new();
        render(&mut text)?;
        self.write_bytes(&text).map_err(|e| {
            // The address in it, if it has one: the rest is a view, not a name.
            let text = String::from_utf8_lossy(&text);
            let address = text.split_whitespace().find(|word| word.starts_with("http"));
            after_a_write(e, || address.map(str::to_owned))
        })
    }

    /// The destination itself, for bytes that arrive in pieces or are not text (a diff on its way
    /// to `git apply`, a response's body): everything the command prints, up to
    /// [`output::Whole::finish`], which puts it in `--output`'s file. Not for a command that has a
    /// document: nothing here looks at `--json`.
    pub fn whole(&mut self) -> Result<output::Whole<'_>> {
        if let Dest::Lazy { sink: Sink::Output(Some(path)), open: None } = &*self.dest.borrow() {
            return Ok(output::Whole::open(&output::Dest::File(path.clone()))?);
        }
        open(&mut self.dest.borrow_mut())?;
        Ok(output::Whole::direct(Box::new(Pieces(Rc::clone(&self.dest)))))
    }

    /// An empty answer (no topics, a page past the end, an empty script): `message` on stderr,
    /// terminal only, and nothing printed, as [`Emit::nothing`].
    pub fn empty(&mut self, message: &str) -> Result<()> {
        note(&self.console, message);
        self.nothing()
    }

    /// Print nothing, for a command whose answer is empty and that has said why on stderr.
    ///
    /// Still opens the destination: `--output`'s file must hold this run's empty answer, not
    /// what an earlier run left there for a script to read as this one's.
    pub fn nothing(&mut self) -> Result<()> {
        self.write_bytes(b"")
    }

    /// A one-line confirmation or hint, on stderr, terminal only.
    ///
    /// stderr because stdout is the machine channel: `fjo topic add rust --json topics | jq`
    /// must not receive prose. Terminal only because a script does not read it.
    pub fn done(&self, message: &str) {
        note(&self.console, message);
    }

    /// The pipeline half: the document through the compiled triad to the destination, or, while
    /// a plan acts on several targets, [`held`] to be printed with the others as one array.
    fn render_machine(&mut self, value: Value) -> Result<()> {
        let Some(value) = held::offer(value, self) else { return Ok(()) };
        let answered = if crate::session::wrote() { made(&value) } else { None };
        print_document(&self.triad, value, &self.term, &mut self.dest.borrow_mut())
            .map_err(|e| after_a_write(e, || answered))
    }

    fn write_table(&mut self, table: &Table) -> Result<()> {
        let mut text = Vec::new();
        table.render(&mut text)?;
        self.write_bytes(&text)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        write_all(&mut self.dest.borrow_mut(), bytes)
    }
}

/// `result` of printing the answer to a request, which `answer` gives as JSON when it is, for a
/// command that prints without an [`Emit`] (`fjo api`, `fjo raw`, `fjo web`).
pub(crate) fn printed(result: Result<()>, answer: impl FnOnce() -> Option<Value>) -> Result<()> {
    result.map_err(|e| after_a_write(e, || answer().as_ref().and_then(made)))
}

/// Print, with `print`, what a command made or found, and return how it `ended`: when that is an
/// error, it is the command's answer and its exit code, whatever becomes of the printing. Returned
/// in its place, a failed print would say that the command itself succeeded, and a reader that has
/// gone away would end the process with nothing said at all.
pub fn print_and_end(ended: Result<()>, print: impl FnOnce() -> Result<()>) -> Result<()> {
    let Err(failure) = ended else { return print() };
    crate::exit::outlive_closed_pipes();
    if let Err(e) = print()
        && !crate::exit::is_broken_pipe(&e)
    {
        super::warn(&format!("could not print what was done: {}", why_unprinted(&e)));
    }
    Err(failure)
}

/// What went wrong with the printing itself, without the rest that [`unprinted`] says for a command
/// that ends with it.
fn why_unprinted(e: &Error) -> String {
    match e.kind() {
        ErrorKind::PartlyDone { failed, .. } => {
            failed.iter().map(|(_, why)| why.reason.as_str()).collect::<Vec<_>>().join("; ")
        }
        _ => forgejo_core::error::render::error_line(e),
    }
}

/// `e`, a failure to print a command's answer: as it is, or, when the command has sent a write by
/// then, saying that the write happened and what it `made`. Without that the failure reads as the
/// command's own, and running it again does it twice.
fn after_a_write(e: Error, made: impl FnOnce() -> Option<String>) -> Error {
    if !crate::session::wrote() || crate::exit::is_broken_pipe(&e) {
        return e;
    }
    let hint = match made() {
        Some(made) => format!("the command itself succeeded; only its output is lost: {made}"),
        None => "the command itself succeeded; only its output is lost".to_owned(),
    };
    unprinted(e, "the change was sent".to_owned(), Vec::new()).with_hint(hint)
}

/// `e`, met while printing the answer of a command that had done what it was asked by then
/// (`what`, and each of `done`). Left as a usage error (`--jq '. + 1'` on an object, which only
/// the document shows to be wrong) it would exit 2, which says nothing was done.
///
/// A reader that has gone away is still that: it stopped reading, and wants no report.
pub(super) fn unprinted(e: Error, what: String, done: Vec<String>) -> Error {
    if crate::exit::is_broken_pipe(&e) {
        return e;
    }
    let failed = vec![("print the result".to_owned(), StepFailure::from(&e))];
    Error::new(ErrorKind::PartlyDone { what, done, failed, retry: Vec::new() })
}

fn made_of<T: Serialize + ?Sized>(answer: &T) -> Option<String> {
    serde_json::to_value(answer).ok().as_ref().and_then(made)
}

/// What a write's answer describes, in a few words: its address, or else its name and id. Never
/// any other field: a new token's answer holds the token.
fn made(answer: &Value) -> Option<String> {
    if let Value::Array(items) = answer {
        let made: Vec<String> = items.iter().filter_map(made).collect();
        return (!made.is_empty()).then(|| made.join(", "));
    }
    let text = |key: &str| answer.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(address) = text("html_url") {
        return Some(address.to_owned());
    }
    let name = ["full_name", "name", "title", "tag_name"].into_iter().find_map(text);
    match (name, answer.get("id").and_then(Value::as_i64)) {
        (Some(name), Some(id)) => Some(format!("{name} (id {id})")),
        (Some(name), None) => Some(name.to_owned()),
        (None, Some(id)) => Some(format!("id {id}")),
        (None, None) => None,
    }
}

/// Print `value` on `dest` as `triad` asks, drawn for `term`: the one way a document of the
/// facade's is printed.
///
/// Rendered whole before `dest` is opened, because a `--jq` or a `--template` can fail on the
/// document itself, and `--output`'s file is truncated the moment it is opened.
pub(crate) fn print_document(
    triad: &Triad,
    value: Value,
    term: &Term,
    dest: &mut Dest,
) -> Result<()> {
    let document = output::rendered(|out| triad.render(value, term, out))?;
    write_all(dest, &document)
}

fn write_all(dest: &mut Dest, bytes: &[u8]) -> Result<()> {
    let out = open(dest)?;
    out.write_all(bytes)?;
    Ok(out.flush()?)
}

/// The writer for `dest`, opened on the first call and reused after: `--output`'s file is
/// created or truncated whenever it is opened (see [`output::open_dest`]), so it is opened once
/// per run and several writes keep all.
fn open(dest: &mut Dest) -> Result<&mut dyn Write> {
    match dest {
        Dest::Lazy { open: Some(out), .. } => Ok(out.as_mut()),
        Dest::Lazy { sink, open: open @ None } => {
            let writer: Box<dyn Write> = match sink {
                Sink::Output(path) => output::open_dest(&output::dest_for(path.as_deref()))?,
                #[cfg(test)]
                Sink::Buffer(buf) => Box::new(buf.clone()),
                #[cfg(test)]
                Sink::ClosedPipe => Box::new(ClosedPipe),
            };
            Ok(open.insert(writer).as_mut())
        }
    }
}

/// What [`Emit::whole`] writes to stdout with: the destination, borrowed for one write at a time,
/// so a caller may wait for its next piece in between.
struct Pieces(Rc<RefCell<Dest>>);

impl Pieces {
    fn with<T>(&self, f: impl FnOnce(&mut dyn Write) -> std::io::Result<T>) -> std::io::Result<T> {
        f(open(&mut self.0.borrow_mut()).map_err(std::io::Error::other)?)
    }
}

impl Write for Pieces {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.with(|out| out.write(buf))
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.with(|out| out.write_all(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.with(|out| out.flush())
    }
}

/// The documents a command acting on several targets prints as **one** array.
///
/// Each target's step prints through [`Emit`] exactly as it does for a single target, so no
/// group words its output twice; while a [`Plan`](super::targets::Plan) runs over several
/// targets, the machine path holds each document here instead, and the plan prints them, in
/// order, as one array through the same `--json`/`--jq`/`--template`/`--csv` pipeline once the
/// last target is done. A script reads one JSON document, as it does from a list, rather than
/// one per target. With one target nothing is held: the document is printed as it always was.
pub(super) mod held {
    use std::cell::RefCell;
    use std::rc::Rc;

    use forgejo_core::error::Result;
    use serde_json::Value;

    use super::{Dest, Emit, Triad, print_document};
    use crate::output::Term;

    /// The documents held for one destination, with the triad and terminal to print them by.
    struct Batch {
        term: Term,
        triad: Rc<Triad>,
        dest: Rc<RefCell<Dest>>,
        docs: Vec<Value>,
    }

    thread_local! {
        /// `Some` while a plan over several targets runs: what it has held so far.
        static HELD: RefCell<Option<Vec<Batch>>> = const { RefCell::new(None) };
    }

    /// Holding, from [`hold`] until [`Holding::print`]; dropped unprinted, what was held is
    /// discarded rather than left for a later command.
    #[must_use = "the held documents are printed by `print`"]
    pub(in crate::cmd::support) struct Holding {
        /// False for a plan inside another's: the outer one prints.
        owner: bool,
    }

    /// Start holding the documents [`Emit`] would print.
    pub(in crate::cmd::support) fn hold() -> Holding {
        let owner = HELD.with(|h| {
            let mut h = h.borrow_mut();
            let fresh = h.is_none();
            if fresh {
                *h = Some(Vec::new());
            }
            fresh
        });
        Holding { owner }
    }

    impl Holding {
        /// How many documents are held so far.
        pub(in crate::cmd::support) fn len(&self) -> usize {
            HELD.with(|h| h.borrow().iter().flatten().map(|b| b.docs.len()).sum())
        }

        /// Print what was held, one array per destination, and stop holding. Nothing at all
        /// when no target printed a document (every one failed, or the command prints none).
        pub(in crate::cmd::support) fn print(self) -> Result<()> {
            if !self.owner {
                return Ok(());
            }
            let batches = HELD.with(|h| h.borrow_mut().take()).unwrap_or_default();
            for Batch { term, triad, dest, docs } in batches {
                print_document(&triad, Value::Array(docs), &term, &mut dest.borrow_mut())?;
            }
            Ok(())
        }
    }

    impl Drop for Holding {
        fn drop(&mut self) {
            if self.owner {
                HELD.with(|h| h.borrow_mut().take());
            }
        }
    }

    /// `value`, back to be printed now, or `None` once it is held.
    pub(super) fn offer(value: Value, emit: &Emit) -> Option<Value> {
        HELD.with(|h| {
            let mut h = h.borrow_mut();
            let Some(batches) = h.as_mut() else { return Some(value) };
            match batches.iter_mut().find(|b| Rc::ptr_eq(&b.dest, &emit.dest)) {
                Some(batch) => batch.docs.push(value),
                None => batches.push(Batch {
                    term: emit.term,
                    triad: Rc::clone(&emit.triad),
                    dest: Rc::clone(&emit.dest),
                    docs: vec![value],
                }),
            }
            None
        })
    }
}

/// How a list states its size on a terminal, and what an empty one prints.
#[derive(Debug, Clone)]
pub struct Shown<'a> {
    noun: &'a str,
    total: Option<u64>,
    banner: Banner,
    empty: Empty,
}

/// Which `Showing …` banner a list carries; see [`super::page::truncation_banner`] for why
/// there are two.
#[derive(Debug, Clone, Copy)]
enum Banner {
    /// `Showing N noun` (or `N of M`) whenever the list is shown on a terminal.
    Count,
    /// `Showing N of M noun` only when the list is incomplete.
    Truncated,
}

/// What an empty list prints for a human.
#[derive(Debug, Clone)]
enum Empty {
    /// Nothing on stdout; this note on stderr.
    Note(String),
    /// The table anyway (its header, on a terminal), then this note on stderr.
    Table(String),
}

impl<'a> Shown<'a> {
    /// `Showing N noun` on a terminal, and for an empty list nothing on stdout and `no noun` on
    /// stderr.
    pub fn counted(noun: &'a str) -> Self {
        Self { noun, total: None, banner: Banner::Count, empty: Empty::Note(format!("no {noun}")) }
    }

    /// `Showing N of M noun` only when the list is incomplete, and for an empty list the table
    /// header followed by `no noun found`.
    pub fn truncated(noun: &'a str) -> Self {
        Self {
            noun,
            total: None,
            banner: Banner::Truncated,
            empty: Empty::Table(format!("no {noun} found")),
        }
    }

    /// The collection's whole size, when the server said (`x-total-count`, `total_count`).
    #[must_use]
    pub fn total(mut self, total: Option<u64>) -> Self {
        self.total = total;
        self
    }

    /// What an empty list says instead: nothing on stdout, and `message` on stderr. A message
    /// that names the next step (`fjo mirror add <address>`) beats `no mirrors`.
    #[must_use]
    pub fn when_empty(mut self, message: impl Into<String>) -> Self {
        self.empty = Empty::Note(message.into());
        self
    }

    /// What an empty list says when `window` starts past the end: `page 3 is empty (41 total)`,
    /// whatever it says otherwise, and without the header of a table that has no rows there. Give
    /// [`Shown::total`] first.
    #[must_use]
    pub fn window(mut self, window: super::Window) -> Self {
        if window.skips() {
            self.empty = Empty::Note(window.empty_note(self.total, String::new()));
        }
        self
    }

    fn banner(&self, count: usize, term: &Term) -> Option<String> {
        match self.banner {
            Banner::Count => term.tty.then(|| banner(count, self.total, self.noun)),
            Banner::Truncated => truncation_banner(
                count,
                self.total.and_then(|t| usize::try_from(t).ok()),
                self.noun,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::output::FieldKind;

    const LOCAL: &[FieldSpec] = &[
        FieldSpec { name: "host", kind: FieldKind::Str, doc: "the host" },
        FieldSpec { name: "user", kind: FieldKind::Str, doc: "who" },
    ];

    fn globals(json: Option<&str>) -> GlobalOpts {
        GlobalOpts { json: json.map(str::to_owned), ..GlobalOpts::default() }
    }

    /// An `Emit` for `table` over a fresh buffer, as a command would have it after `bind`.
    fn ready(g: &GlobalOpts, table: FieldTable, term: &Term) -> (Emit, output::capture::Buffer) {
        let Prepared::Ready(emit) = Emit::prepare(g, table).expect("output flags resolve") else {
            panic!("bare --json is not under test here")
        };
        let buf = output::capture::Buffer::default();
        (emit.bind(term).to(Sink::Buffer(buf.clone())), buf)
    }

    fn orgs(term: &Term, g: &GlobalOpts) -> String {
        let (mut e, buf) = ready(g, FieldTable::Op("orgGetAll"), term);
        let value = json!([{"username": "acme", "visibility": "public"}]);
        e.list_value(value, 1, Shown::truncated("organizations").total(Some(4)), |t| {
            t.headers(["NAME", "VISIBILITY"]);
            t.row(["acme", "public"]);
        })
        .unwrap();
        buf.text()
    }

    /// Bug this prevents: a command asking for (and failing on) a field nobody selected, or
    /// leaving out one that a filter without `--json` reads.
    #[test]
    fn a_field_is_selected_unless_json_names_only_others() {
        let selects = |g: GlobalOpts| {
            let (e, _) = ready(&g, FieldTable::Local(LOCAL), &Term::piped());
            (e.selects("host"), e.selects("user"))
        };
        assert_eq!(selects(globals(Some("user"))), (false, true));
        assert_eq!(selects(globals(Some("user, host"))), (true, true));
        let jq = GlobalOpts { jq: Some(".host".into()), ..GlobalOpts::default() };
        assert_eq!(selects(jq), (true, true));
        assert_eq!(selects(globals(None)), (false, false), "no machine output at all");
    }

    fn records(g: &GlobalOpts, term: &Term) -> String {
        let (mut e, buf) = ready(g, FieldTable::Local(LOCAL), term);
        for (host, user) in [("a.example", "ada"), ("b.example", "bob")] {
            e.record(&json!({"host": host, "user": user}), |_| format!("{user}@{host}")).unwrap();
        }
        buf.text()
    }

    /// A watch's consumer reads line by line, so even on a terminal a record is one line, never
    /// the pretty-printed document `--json` gives a whole result.
    #[test]
    fn record_writes_one_compact_line_per_item_under_json() {
        let out = records(&globals(Some("user")), &Term::tty(80));
        assert_eq!(out, "{\"user\":\"ada\"}\n{\"user\":\"bob\"}\n");
    }

    #[test]
    fn record_writes_the_csv_header_once() {
        let g = GlobalOpts {
            json: Some("user,host".into()),
            encoding: output::Encoding::Csv,
            ..GlobalOpts::default()
        };
        assert_eq!(records(&g, &Term::piped()), "user,host\nada,a.example\nbob,b.example\n");
    }

    /// Bug this prevents: a watch under `--csv` that saw nothing writing a file without a header,
    /// which a reader of CSV refuses where the empty list has one.
    #[test]
    fn a_stream_without_a_record_is_an_empty_list() {
        let ended = |g: &GlobalOpts, records: usize| {
            let (mut e, buf) = ready(g, FieldTable::Local(LOCAL), &Term::piped());
            for _ in 0..records {
                e.record(&json!({"host": "h", "user": "u"}), |_| String::new()).unwrap();
            }
            e.end_of_stream().unwrap();
            buf.text()
        };
        let encoding = output::Encoding::Csv;
        let csv = GlobalOpts { json: Some("user,host".into()), encoding, ..Default::default() };
        assert_eq!(ended(&csv, 0), "user,host\n");
        assert_eq!(ended(&csv, 1), "user,host\nu,h\n");
        assert_eq!(ended(&GlobalOpts { jq: Some(".user".into()), ..csv }, 0), "");
        assert_eq!(ended(&globals(Some("user")), 0), "");
        assert_eq!(ended(&globals(None), 0), "");
    }

    #[test]
    fn record_applies_jq_per_item() {
        let g = GlobalOpts { jq: Some(".user".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n");
    }

    #[test]
    fn record_ends_each_template_result_with_a_newline() {
        let g = GlobalOpts { template: Some("{{.user}}".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n");
        let g = GlobalOpts { template: Some("{{.user}}\n".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n", "no second newline");
        // A template that prints nothing for a record prints no blank line for it.
        let g = GlobalOpts {
            template: Some("{{if .host}}{{.user}}{{end}}".into()),
            ..GlobalOpts::default()
        };
        let (mut e, buf) = ready(&g, FieldTable::Local(LOCAL), &Term::piped());
        e.record(&json!({"host": "a.example", "user": "ada"}), |_| String::new()).unwrap();
        e.record(&json!({"host": "", "user": "nobody"}), |_| String::new()).unwrap();
        e.record(&json!({"host": "b.example", "user": "bob"}), |_| String::new()).unwrap();
        assert_eq!(buf.text(), "ada\nbob\n");
    }

    #[test]
    fn record_human_lines_are_flushed_in_order() {
        assert_eq!(records(&globals(None), &Term::piped()), "ada@a.example\nbob@b.example\n");
    }

    /// Bug this prevents: `--json nosuchfield` reaching the network and failing at the server,
    /// or bare `--json` on a typed operation being treated as a usage error.
    #[test]
    fn bare_json_lists_named_fields_validate_and_a_missing_table_is_refused() {
        let captured = output::capture::install();
        let listed = Emit::prepare(&globals(Some("")), FieldTable::Op("repoListHooks"));
        output::capture::release();
        assert!(matches!(listed, Ok(Prepared::Listed)));
        assert!(captured.text().lines().any(|l| l == "events"), "{}", captured.text());

        let named = globals(Some("id,active"));
        let Ok(Json::Fields(Some(f))) = select(&named, FieldTable::Op("repoListHooks")) else {
            panic!("named fields should resolve")
        };
        assert_eq!(f, vec!["id".to_owned(), "active".to_owned()]);

        let wrong = Emit::prepare(&globals(Some("activ")), FieldTable::Op("repoListHooks"));
        let Err(e) = wrong else { panic!("an unknown field must be refused") };
        assert!(matches!(&*e.kind, ErrorKind::UnknownJsonField { .. }), "{e:?}");

        // An operation with no typed response must say so and point at `--jq`.
        let Err(e) = Emit::prepare(&globals(Some("")), FieldTable::Op("adminUnadoptedList")) else {
            panic!("no table, no listing")
        };
        assert!(e.to_string().contains("--jq"), "{e}");
    }

    /// Bug this prevents: an op id in one of the command modules being a typo (or renamed by a
    /// spec bump), which would silently turn `--json` into "no selectable fields" for that
    /// command only — an error nobody sees until a user tries the flag.
    #[test]
    fn every_op_id_the_list_groups_name_has_a_field_table() {
        for op_id in [
            "ActionRun",
            "DispatchWorkflow",
            "ListActionRunArtifacts",
            "ListActionRunJobs",
            "getRepoRunners",
            "getRepoVariable",
            "getRepoVariablesList",
            "issueSearchIssues",
            "notifyGetList",
            "orgGet",
            "orgGetAll",
            "orgGetTeam",
            "orgListMembers",
            "orgListTeamMembers",
            "orgListTeamRepos",
            "orgListTeams",
            "repoGet",
            "repoListActionsSecrets",
            "userCreateToken",
            "userCurrentListGPGKeys",
            "userCurrentListKeys",
            "userCurrentListStarred",
            "userGet",
            "userGetTokens",
        ] {
            assert!(!fields::for_op(op_id).is_empty(), "no field table for {op_id:?}");
        }
    }

    /// Every kind of table validates against its own names.
    #[test]
    fn model_and_local_tables_validate_against_their_own_names() {
        let model = FieldTable::Model(forgejo_client::fields::FIELDS_PULL_REQUEST);
        assert!(Emit::prepare(&globals(Some("number,head")), model).is_ok());
        assert_eq!(
            Emit::prepare(&globals(Some("headRefName")), model).err().map(|e| e.exit_code()),
            Some(2)
        );
        assert!(Emit::prepare(&globals(Some("host")), FieldTable::Local(LOCAL)).is_ok());
        assert_eq!(
            Emit::prepare(&globals(Some("hots")), FieldTable::Local(LOCAL))
                .err()
                .map(|e| e.exit_code()),
            Some(2)
        );
    }

    /// Bug this prevents: bare `--json` on a command with no JSON document printing an empty
    /// listing, which reads as "this resource has no fields" rather than "wrong flag".
    #[test]
    fn a_command_with_no_document_says_why_and_still_takes_jq_when_it_has_one() {
        let none = FieldTable::None("`wiki view` prints the page's markdown");
        let Err(e) = Emit::prepare(&globals(Some("")), none) else { panic!("refused") };
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("markdown"), "{e}");
        let jq = GlobalOpts { jq: Some(".".into()), ..GlobalOpts::default() };
        assert!(Emit::prepare(&jq, none).is_ok());

        // Prose refuses all three, before anything is sent.
        let prose = FieldTable::Prose("`project create` prints a confirmation");
        let Err(e) = Emit::prepare(&jq, prose) else { panic!("refused") };
        assert!(e.to_string().contains("--jq"), "{e}");
        assert!(Emit::prepare(&globals(Some("id")), prose).is_err());
        assert!(Emit::prepare(&GlobalOpts::default(), prose).is_ok());
    }

    /// A refusal names the flag to drop, and never offers to show what it has just said does not
    /// exist.
    #[test]
    fn a_refusal_ends_with_the_flag_to_drop() {
        let secret = "a secret cannot be read back";
        let jq = GlobalOpts { jq: Some(".".into()), ..GlobalOpts::default() };
        let template = GlobalOpts { template: Some("x".into()), ..GlobalOpts::default() };
        let mut csv = GlobalOpts { csv: Some("id".into()), ..GlobalOpts::default() };
        csv.validate(crate::global::Effect::MayWrite).expect("--csv alone is fine");
        for (g, end) in [
            (globals(Some("")), "fields to select; drop --json"),
            (globals(Some("id")), "fields to select; drop --json"),
            (csv, "fields to select; drop --csv"),
            (jq, "nothing to work on; drop --jq"),
            (template, "nothing to work on; drop --template"),
        ] {
            let e = no_document(&g, secret).expect_err("refused").to_string();
            assert!(e.starts_with(secret) && e.ends_with(end), "{e}");
            let Err(prepared) = Emit::prepare(&g, FieldTable::Prose(secret)) else {
                panic!("refused")
            };
            assert_eq!(prepared.to_string(), e);
        }
        assert!(no_document(&GlobalOpts::default(), secret).is_ok());
    }

    /// Bug this prevents: a new token's value in the error that says its answer was not printed.
    #[test]
    fn what_a_write_made_is_its_address_or_its_name_and_nothing_else() {
        let token = json!({"id": 3, "name": "ci", "sha1": "s3cret"});
        assert_eq!(made(&token).as_deref(), Some("ci (id 3)"));
        assert_eq!(
            made(&json!({"name": "x", "html_url": "https://h/x"})).as_deref(),
            Some("https://h/x")
        );
        assert_eq!(made(&json!([{"id": 1}, {"id": 2}])).as_deref(), Some("id 1, id 2"));
        assert_eq!(made(&json!({"sha1": "s3cret"})), None);
    }

    /// A read that cannot be printed has nothing to say about a write, and a reader that left is
    /// not a failure.
    #[test]
    fn only_a_write_says_it_succeeded() {
        let globals = GlobalOpts { jq: Some(".id.nope".into()), ..GlobalOpts::default() };
        for expected in [None, Some("id 3")] {
            if expected.is_some() {
                crate::session::note_write();
            }
            let (mut emit, _) = ready(&globals, FieldTable::Op("repoListHooks"), &Term::piped());
            let e = emit.json(&json!({"id": 3})).expect_err("no such field");
            // Exit 2 would say that nothing was sent.
            assert_eq!(e.exit_code(), if expected.is_some() { 1 } else { 2 }, "{e:?}");
            assert_eq!(e.ctx.hint.is_some(), expected.is_some());
            assert!(expected.is_none_or(|made| e.ctx.hint.expect("a hint").ends_with(made)));
        }
        let (emit, _) = ready(&GlobalOpts::default(), FieldTable::MESSAGE, &Term::piped());
        let gone = emit.to(Sink::ClosedPipe).line("done").expect_err("a closed pipe");
        assert!(crate::exit::is_broken_pipe(&gone) && gone.ctx.hint.is_none());
    }

    /// A typo in `--jq` is a usage error before any request, not after a mutation.
    #[test]
    fn a_bad_filter_fails_at_prepare() {
        let g = GlobalOpts { jq: Some(".[".into()), ..GlobalOpts::default() };
        assert_eq!(
            Emit::prepare(&g, FieldTable::Op("orgGetAll")).err().map(|e| e.exit_code()),
            Some(2)
        );
    }

    /// The truncation banner is a terminal-only, "there is more than this" hint. In a pipe it
    /// would be a bogus first record for `cut -f1`.
    #[test]
    fn the_truncation_banner_appears_only_on_a_terminal_and_only_when_truncated() {
        let out = orgs(&Term::tty(80), &GlobalOpts::default());
        assert!(out.starts_with("Showing 1 of 4 organizations\n"), "{out}");
        assert!(!orgs(&Term::piped(), &GlobalOpts::default()).contains("Showing"));
    }

    /// The counted banner states the size whenever a terminal sees the list.
    #[test]
    fn the_counted_banner_states_the_size_on_a_terminal() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &Term::tty(80));
        e.list(&[1, 2], Shown::counted("entries"), |t| {
            t.row(["1"]);
            t.row(["2"]);
        })
        .unwrap();
        assert!(buf.text().starts_with("Showing 2 entries\n"), "{}", buf.text());
    }

    /// Bug this prevents: printing the human table *and* the machine output, which is what
    /// happens when a command checks only `--json` and forgets `--jq`/`--template`.
    #[test]
    fn machine_output_replaces_the_table_for_all_three_flags() {
        assert!(!orgs(&Term::piped(), &globals(Some("username"))).contains("NAME"));
        let g = GlobalOpts { jq: Some(".[].username".to_owned()), ..GlobalOpts::default() };
        assert_eq!(orgs(&Term::piped(), &g), "acme\n");
        let g = GlobalOpts {
            template: Some("{{range .}}{{.username}}{{end}}".to_owned()),
            ..GlobalOpts::default()
        };
        assert_eq!(orgs(&Term::piped(), &g), "acme");
    }

    /// Bug this prevents: an empty result set being an error, or printing a header-only table
    /// into a pipe where it becomes a bogus record.
    #[test]
    fn an_empty_list_is_success_and_writes_nothing_or_an_empty_array() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &Term::piped());
        e.list::<Value>(&[], Shown::counted("webhooks").when_empty("none here"), |_| {
            unreachable!("an empty list has no rows")
        })
        .unwrap();
        assert!(buf.text().is_empty(), "{}", buf.text());

        let (mut e, buf) =
            ready(&globals(Some("id")), FieldTable::Op("repoListHooks"), &Term::piped());
        e.list::<Value>(&[], Shown::counted("webhooks"), |_| unreachable!()).unwrap();
        assert_eq!(buf.text(), "[]\n");

        // The truncated form still draws its table, whose header a terminal shows.
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &Term::tty(80));
        e.list::<Value>(&[], Shown::truncated("runs"), |t| {
            t.headers(["ID"]);
        })
        .unwrap();
        assert_eq!(buf.text().trim(), "ID");
    }

    /// A detail view is a headerless table, and the document under machine output.
    #[test]
    fn a_detail_view_is_label_value_rows_or_the_document() {
        let rows = || vec![("name".to_owned(), "acme".to_owned())];
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Op("orgGet"), &Term::piped());
        e.detail(json!({"username": "acme"}), rows()).unwrap();
        assert_eq!(buf.text(), "name\tacme\n");
        let (mut e, buf) =
            ready(&globals(Some("username")), FieldTable::Op("orgGet"), &Term::piped());
        e.detail(json!({"username": "acme", "id": 1}), rows()).unwrap();
        assert_eq!(buf.text(), "{\"username\":\"acme\"}\n");
    }

    /// Prose and verbatim text: `line` adds the newline, `text` adds nothing, and both refuse a
    /// machine flag rather than silently ignoring it.
    #[test]
    fn prose_and_text_are_written_as_given_and_refuse_machine_flags() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &Term::piped());
        e.line("https://forge.test/o/r").unwrap();
        e.text("log line\nno newline").unwrap();
        assert_eq!(buf.text(), "https://forge.test/o/r\nlog line\nno newline");

        let jq = GlobalOpts { jq: Some(".".into()), ..GlobalOpts::default() };
        let (mut e, buf) = ready(&jq, FieldTable::None("logs are text"), &Term::piped());
        assert_eq!(e.text("x").err().map(|e| e.exit_code()), Some(2));
        assert!(e.line("x").err().is_some_and(|e| e.to_string().contains("--jq")));
        assert!(buf.text().is_empty());
    }

    /// A pre-formatted view is written as rendered for the bound terminal.
    #[test]
    fn a_text_view_is_rendered_for_the_bound_terminal() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Local(LOCAL), &Term::tty(80));
        e.one_text(&json!({"host": "h"}), |term| format!("tty={}\n", term.tty)).unwrap();
        assert_eq!(buf.text(), "tty=true\n");
    }

    /// Bug this prevents: `fjo pr diff 5 --output fix.patch` on a colour terminal writing escape
    /// codes `git apply` rejects, and `pr list --output prs.tsv` padded, coloured cells. The file
    /// is drawn for as a pipe; the notes on stderr still follow the terminal.
    #[test]
    fn a_file_is_drawn_for_as_a_pipe_while_notes_follow_the_terminal() {
        let colour = Term { color: true, hyperlinks: true, ..Term::tty(80) };
        let g = GlobalOpts { output: Some(PathBuf::from("never-opened")), ..GlobalOpts::default() };
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::REPORTS) else {
            panic!("prepared")
        };
        let emit = emit.bind(&colour);
        assert_eq!(*emit.term(), Term::piped());
        assert_eq!(*emit.console(), colour);

        let (on_stdout, _) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &colour);
        assert_eq!(*on_stdout.term(), colour);
    }

    /// Bug this prevents: an empty list leaving an old `--output` file in place, so a script reads
    /// yesterday's rows as today's. Both kinds of list replace it, with the same empty file.
    #[test]
    fn an_empty_list_replaces_an_old_output_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out.tsv");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        for shown in [Shown::counted("webhooks"), Shown::truncated("runs")] {
            std::fs::write(&path, "stale\trow\n").unwrap();
            let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::REPORTS) else {
                panic!("prepared")
            };
            let mut emit = emit.bind(&Term::tty(80));
            emit.list::<Value>(&[], shown.clone(), |t| {
                t.headers(["ID"]);
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "", "{shown:?}");
        }
    }

    /// Bug this prevents: `workflow list --page 3` past the end printing the header of a table with
    /// no rows where `label list --page 4` prints nothing but the note. Every list says it alike.
    #[test]
    fn a_page_past_the_end_prints_no_header() {
        let g = GlobalOpts {
            page: Some("3".parse().expect("a page")),
            limit: Some(10),
            ..GlobalOpts::default()
        };
        let window = crate::cmd::support::Window::new(&g);
        for shown in [Shown::counted("webhooks"), Shown::truncated("workflows").total(Some(4))] {
            let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::REPORTS, &Term::tty(80));
            e.list::<Value>(&[], shown.window(window), |t| {
                t.headers(["NAME"]);
            })
            .unwrap();
            assert_eq!(buf.text(), "");
        }
    }

    /// `--output` receives the command's output, and a second write appends rather than
    /// truncating what the first wrote.
    #[test]
    fn output_names_the_file_and_later_writes_append() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        crate::session::begin(&g);
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::REPORTS) else {
            panic!("prepared")
        };
        let mut emit = emit.bind(&Term::piped());
        emit.line("one").unwrap();
        emit.line("two").unwrap();
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }
}
