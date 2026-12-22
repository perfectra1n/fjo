//! Test scaffolding shared by every group's unit tests.
//!
//! `http::Method` is deliberately never named here. `fjo` does not depend on the `http` crate,
//! and taking a dependency purely so tests can spell one type would put a public crate in
//! `Cargo.toml` for the benefit of `#[cfg(test)]` code. [`on`] therefore takes the method as a
//! string and routes it through the same `Request` constructors the client uses, which is also
//! the shape a reader of the test wants: `on(fake, "POST", path, reply)`.
//!
//! A `#[cfg(test)]` module rather than a `tests/` file, because everything worth testing is
//! crate-private: the renderers take `&Term` and the fetchers take `&Api`, and an integration
//! test could only reach them by widening their visibility for no other reason.

use std::sync::Arc;

use forgejo_client::Api;
use forgejo_core::http::transport::{Canned, RecordedCall};
use forgejo_core::http::{Auth, Client, FakeTransport, Request, RetryPolicy};
use serde_json::Value;

use super::emit::{Emit, FieldTable, Prepared, Shown, Sink};
use crate::global::GlobalOpts;
use crate::output::Term;

/// The base every fake-transport test that does not care about the host uses.
pub const BASE: &str = "https://forge.test";

/// An [`Api`] over a fake transport, at [`BASE`].
///
/// Retries are off so an assertion on the recorded call count measures the command's behaviour
/// rather than the retry policy's, and the 404 repository probe is off so it does not show up as
/// an extra recorded call.
pub fn api(fake: Arc<FakeTransport>) -> Api {
    api_at(BASE, fake)
}

/// The base the `repo`/`pr` wave's fixtures and snapshots use.
pub const EXAMPLE: &str = "https://git.example.org";

/// [`api`], at a named base, for the groups whose snapshots contain URLs.
pub fn api_at(base: &str, fake: Arc<FakeTransport>) -> Api {
    Api::new(
        Client::builder(base, Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .expect("test client"),
    )
}

/// The repository `owner/name` on [`EXAMPLE`]'s host, as a command resolves the one it works
/// in: what a run or pull request URL on `git.example.org` is checked against.
pub fn here(owner: &str, name: &str) -> forgejo_core::context::RepoContext {
    forgejo_core::context::RepoContext {
        host: forgejo_core::config::Instance::alone(EXAMPLE).expect("the test host"),
        login: None,
        slug: forgejo_core::types::RepoSlug::new(owner, name),
        source: forgejo_core::context::RepoSource::Flag,
    }
}

/// A transport whose *unmatched* requests fail loudly.
///
/// A silent fallback turns "the command built the wrong path" into "the command got an empty
/// answer", which is a much longer debugging session.
pub fn transport() -> FakeTransport {
    FakeTransport::new().fallback(Canned::json(599, r#"{"message":"no route in this test"}"#))
}

/// Register a canned reply for `(method, path)`.
pub fn on(fake: FakeTransport, method: &str, path: &str, reply: Canned) -> FakeTransport {
    fake.on(carrier(method).method, path, reply)
}

/// Register a closure that sees the whole request, for pagination and body assertions.
///
/// Prefer this to a canned reply whenever the command paginates: a canned reply ignores `?page`
/// and re-serves a full page for ever, so no termination rule can fire and the walk runs to its
/// cap. Answering off the **query** rather than off a call counter is the point — a real server
/// decides from the request it was given.
pub fn on_fn<F>(fake: FakeTransport, method: &str, path: &str, f: F) -> FakeTransport
where
    F: Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
{
    fake.on_fn(carrier(method).method, path, f)
}

/// A 204, which is what most of Forgejo's mutating endpoints answer with.
pub fn empty() -> Canned {
    Canned::new(204)
}

/// `http::Method` by inference, for a test that builds a `FakeTransport` by hand.
pub fn method<T: std::str::FromStr>(name: &str) -> T {
    name.parse().unwrap_or_else(|_| panic!("{name} is a literal method name"))
}

/// A route that pages by number (a search or an Actions route) holding one page of items:
/// `first` for `?page=1` (or no page), `empty` for every later page. For `on_fn`, so a walk
/// through [`super::pages`] ends where the real route would rather than reading `first` for ever.
pub fn numbered(call: &RecordedCall, first: &str, empty: &str) -> Canned {
    match call.query_param("page") {
        None | Some("1") => Canned::json(200, first.to_owned()),
        Some(_) => Canned::json(200, empty.to_owned()),
    }
}

/// Every command `said` quotes (between backticks) pastes into a shell as it is: no
/// `<placeholder>`, which a shell reads as a redirect. A known value is filled in; an unknown one
/// is a bare word such as `BRANCH` or `URL`.
#[track_caller]
pub fn assert_pasteable(said: &str) {
    for quoted in said.split('`').skip(1).step_by(2) {
        assert!(
            !quoted.contains('<') && !quoted.contains('>'),
            "a shell reads <…> as a redirect: `{quoted}` in {said}"
        );
    }
}

/// A canned JSON page that the paginator can *terminate* on.
///
/// A bare `Canned::json` repeats for ever, and `http::paginate` deliberately refuses to treat a
/// short page as the last one (Forgejo clamps `limit` silently, so that rule loses data). A
/// `Link` header with no `rel="next"` is the authoritative end-of-collection signal, and Forgejo
/// does send one — so a fake that omits it is not modelling the real server.
pub fn one_page(body: &str) -> Canned {
    Canned::json(200, body)
        .with_header("link", "<https://git.example.org/api/v1/x?page=1>; rel=\"first\"")
}

/// Answer page 1 with `first` and every later page with `[]`, from the request's own `?page`.
///
/// The other way to give a paginated fake an end. See [`on_fn`] for why this reads the query
/// rather than counting calls.
pub fn paged(call: &RecordedCall, first: &str) -> Canned {
    let page: usize = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    Canned::json(200, if page == 1 { first } else { "[]" })
}

/// Requests matching `(method, path)`.
pub fn calls(t: &FakeTransport, method: &str, path: &str) -> Vec<RecordedCall> {
    t.calls().into_iter().filter(|c| c.method == *method && c.path == path).collect()
}

/// The command's own requests, as `METHOD path`, in order.
///
/// The client's one-off capability probe (`/settings/api` with `/nodeinfo`, then `/version`) is
/// left out: it is cached on the client and belongs to whichever walk asked first, not to the
/// command under test.
pub fn requests(t: &FakeTransport) -> Vec<String> {
    t.calls()
        .into_iter()
        .filter(|c| {
            let probe = ["/api/v1/settings/api", "/api/v1/nodeinfo", "/api/v1/version"];
            !probe.contains(&c.path.as_str())
        })
        .map(|c| format!("{} {}", c.method.as_str(), c.path))
        .collect()
}

/// The `?page=` and `?limit=` of every `GET` to `path`, in order, as `page=P limit=L`: the
/// request sequence of a walk that pages by number.
pub fn page_requests(t: &FakeTransport, path: &str) -> Vec<String> {
    calls(t, "GET", path)
        .iter()
        .map(|c| {
            let param = |k| c.query_param(k).unwrap_or("-").to_owned();
            format!("page={} limit={}", param("page"), param("limit"))
        })
        .collect()
}

/// The JSON body of the single request to `(method, path)`.
pub fn body(t: &FakeTransport, method: &str, path: &str) -> Value {
    let calls = calls(t, method, path);
    assert_eq!(calls.len(), 1, "expected exactly one {method} {path}, got {}", calls.len());
    serde_json::from_str(&calls[0].body_str()).unwrap_or_else(|e| {
        panic!("{method} {path} body was not JSON ({e}): {:?}", calls[0].body_str())
    })
}

/// A `GlobalOpts` asking for `--json` with the named fields, which is what a snapshot of machine
/// output wants: the whole document, in the API's own names.
pub fn json_globals(fields: &str) -> GlobalOpts {
    GlobalOpts { json: Some(fields.to_owned()), ..GlobalOpts::default() }
}

/// A colourless 100-column terminal. Wide enough that layout tests exercise real column widths
/// rather than truncation, and colourless so goldens are reviewable.
pub fn term() -> Term {
    Term::tty(100)
}

/// Run `body` with a prepared and bound [`Emit`] for `table` over a buffer, and return what it
/// wrote: what a command's output step prints, without the command around it.
pub fn emitted(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
    body: impl FnOnce(&mut Emit) -> forgejo_core::Result<()>,
) -> String {
    let (mut emit, buf) = buffered(globals, table, term);
    body(&mut emit).expect("output step");
    buf.text()
}

/// A prepared and bound [`Emit`] for `table` that writes into `buf`, for a test that drives a
/// verb itself and reads back with [`crate::output::capture::Buffer::text`].
pub fn emit_into(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
    buf: &crate::output::capture::Buffer,
) -> Emit {
    let Prepared::Ready(emit) = Emit::prepare(globals, table).expect("output flags") else {
        panic!("a bare --json is answered before any output step")
    };
    emit.bind(term).to(Sink::Buffer(buf.clone()))
}

/// A prepared and bound [`Emit`] for `table` over a fresh buffer, for a test that drives an
/// async output step itself; read what it wrote with [`crate::output::capture::Buffer::text`].
pub fn buffered(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
) -> (Emit, crate::output::capture::Buffer) {
    let buf = crate::output::capture::Buffer::default();
    (emit_into(globals, table, term, &buf), buf)
}

/// `value` the way `--json <select>` prints it, piped (so: compact, one line).
pub fn as_json<T: serde::Serialize + ?Sized>(table: FieldTable, select: &str, value: &T) -> String {
    emitted(&json_globals(select), table, &Term::piped(), |e| e.json(value))
}

/// `items` the way a list command prints them for a human on `term`: the table `fill` builds,
/// with the banner and empty-list behaviour `shown` asks for.
pub fn listed<T: serde::Serialize>(
    term: &Term,
    items: &[T],
    shown: Shown<'_>,
    fill: impl FnOnce(&mut crate::output::Table),
) -> String {
    emitted(&GlobalOpts::default(), FieldTable::REPORTS, term, |e| e.list(items, shown, fill))
}

/// A throwaway [`Request`] carrying the named method, so this module never names `http::Method`.
fn carrier(name: &str) -> Request {
    let mut req = Request::get("/");
    crate::api::set_method(&mut req, name).expect("test used a valid HTTP method");
    req
}

/// Run `fjo <argv>` in-process, as `main` would, against `fake` and a `git` that sees `git()`.
///
/// For a test about what a whole command line does before (or instead of) any request: the
/// answer is the command's result, and [`FakeTransport::calls`] says what reached the wire.
/// The seam and the session are reset afterwards, so the next test on this thread starts clean.
pub fn run_argv(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> forgejo_core::Result<()> {
    use crate::cli::{Cmd, Parsed};
    use crate::runtime::testing::{self as seam, Seam};

    seam::install(Seam { transport: fake, git });
    let mut words: Vec<std::ffi::OsString> = vec!["fjo".into()];
    words.extend(argv.iter().map(Into::into));
    let result = match Parsed::from_argv(&words) {
        Ok(Parsed { cli: crate::cli::Cli { command: Cmd::Raw { .. }, .. }, .. }) => run_raw(&words),
        Ok(parsed) => {
            let mut globals = parsed.globals();
            crate::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf()).and_then(|()| {
                match &parsed.cli.command {
                    Cmd::Porcelain(p) => p.run(&globals),
                    Cmd::Api(args) => crate::api::run(&globals, args, parsed.leaf()),
                    Cmd::Web(args) => crate::web::run(&globals, args, parsed.leaf()),
                    Cmd::Raw { .. } => unreachable!("matched above"),
                }
            })
        }
        Err(e) => panic!("`fjo {}` does not parse: {e:?}", argv.join(" ")),
    };
    seam::clear();
    crate::session::begin(&GlobalOpts::default());
    result
}

/// One `fjo raw <group> <command>`, parsed and run as `main` does.
fn run_raw(words: &[std::ffi::OsString]) -> forgejo_core::Result<()> {
    let peeked = fjo_raw::peek(words).expect("a `raw` command line");
    let matches = crate::raw::parse(words, peeked.group, peeked.leaf)
        .unwrap_or_else(|e| panic!("{words:?} does not parse: {e:?}"));
    let raw = matches.subcommand_matches("raw").expect("`raw`");
    let (group, in_group) = raw.subcommand().expect("a group");
    let (command, leaf) = in_group.subcommand().expect("a command");
    let op = forgejo_client::meta::lookup::op(forgejo_client::meta::OPS, group, command)
        .expect("an operation");
    let mut globals = GlobalOpts::from_chain(&[leaf, in_group, raw, &matches]);
    crate::cli::start(&mut globals, &format!("raw {group} {command}"), leaf)?;
    crate::raw::run(&globals, op, leaf)
}

/// The branch `name`, which git takes for one.
pub fn branch(name: &str) -> forgejo_core::context::git::BranchName {
    forgejo_core::context::git::BranchName::new(name).unwrap()
}

/// `git <args>` in `dir`, a scratch repository, as a committer of its own; it must succeed.
/// Returns what it printed, trimmed.
#[track_caller]
pub fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = fjo_testenv::git()
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A checkout of `o/r` on branch `feature`, whose `origin` is the seam's instance.
pub fn checkout() -> forgejo_core::context::git::FakeGit {
    forgejo_core::context::git::FakeGit::repo()
        .with_branch("feature")
        .with_remote("origin", "https://forge.test/o/r.git")
}

/// [`run_argv`], also returning what the command wrote to standard output.
pub fn run_captured(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> (forgejo_core::Result<()>, String) {
    let buf = crate::output::capture::install();
    let result = run_argv(argv, fake, git);
    crate::output::capture::release();
    (result, buf.text())
}

/// What `fjo <argv>` wrote to standard output and standard error, and how it ended.
#[derive(Debug)]
pub struct Said {
    pub result: forgejo_core::Result<()>,
    pub out: String,
    pub err: String,
}

/// [`run_captured`], also with the notes and warnings the command wrote to standard error, as a
/// script sees them: this process's stdout is no terminal under test.
pub fn run_both(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> Said {
    let ((result, out), err) =
        crate::output::capture::said_by(|| run_captured(argv, Arc::clone(fake), git));
    Said { result, out, err }
}

/// [`run_both`], returning only what the command said on standard error.
pub fn run_said(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> (forgejo_core::Result<()>, String) {
    let said = run_both(argv, &fake, git);
    (said.result, said.err)
}

/// `fjo <argv>` run twice: once as typed into a pipe, and once on a colour terminal with
/// `--output` naming a fresh file. Returns what the first printed and what the second wrote to
/// the file, having checked that the second printed nothing on stdout, wrote no escape sequence,
/// and succeeded.
///
/// For a test that a leaf's output honours `--output`: the two must be equal, because a file is
/// read by a program (`git apply`, `cut`) the way a pipe is, whatever terminal the command ran on.
pub fn printed_and_saved(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> (String, String) {
    let (result, printed) = run_captured(argv, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`fjo {}` failed: {e}", argv.join(" ")));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("out");
    let path_arg = path.display().to_string();
    let mut with = argv.to_vec();
    with.extend(["--output", path_arg.as_str()]);
    crate::runtime::testing::draw_for(crate::output::Term {
        tty: true,
        width: 80,
        color: true,
        hyperlinks: true,
    });
    // A `--web` that ignored `--output` fails here rather than opening a page on the machine
    // the tests run on.
    crate::runtime::testing::configure("browser", "fjo-test-no-such-browser");
    let (result, stdout) = run_captured(&with, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`fjo {}` failed: {e}", with.join(" ")));
    assert_eq!(stdout, "", "`fjo {}` printed on stdout despite --output", with.join(" "));
    let saved = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("`fjo {}` wrote no file: {e}", with.join(" ")));
    assert!(
        !saved.contains('\x1b'),
        "`fjo {}` on a terminal wrote escape sequences to its --output file: {saved:?}",
        with.join(" ")
    );
    (printed, saved)
}

/// `fjo <argv> --output <file>` over a file an earlier run left behind, returning what the file
/// holds afterwards, having checked that the command succeeded.
///
/// For a test that a command whose answer is empty still replaces `--output`'s file, so a script
/// does not read the earlier run's output as this one's.
pub fn saved_over_stale(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> String {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("out");
    std::fs::write(&path, STALE).expect("the stale file is written");
    let path_arg = path.display().to_string();
    let mut with = argv.to_vec();
    with.extend(["--output", path_arg.as_str()]);
    let (result, _) = run_captured(&with, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`fjo {}` failed: {e}", with.join(" ")));
    std::fs::read_to_string(&path).expect("the output file is still there")
}

/// `fjo <argv> --output <file>` over a file an earlier run left behind, for a command that fails:
/// its error, and what the file holds afterwards.
///
/// For a test that a failure before anything could be printed leaves `--output`'s file alone.
pub fn stale_after_failure(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> (forgejo_core::Error, String) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("out");
    std::fs::write(&path, STALE).expect("the stale file is written");
    let path_arg = path.display().to_string();
    let mut with = argv.to_vec();
    with.extend(["--output", path_arg.as_str()]);
    let (result, printed) = run_captured(&with, Arc::clone(fake), git);
    let e = result.expect_err(&format!("`fjo {}` succeeded", with.join(" ")));
    assert_eq!(printed, "", "`fjo {}` printed on stdout", with.join(" "));
    (e, std::fs::read_to_string(&path).expect("the output file is still there"))
}

/// What [`stale_after_failure`] finds in a file the command left alone.
pub const STALE: &str = "an earlier run's output\n";

/// Every line of `runs` through [`run_captured`], as one reviewable report: the command line,
/// what it printed, and how it ended.
///
/// For pinning a group's whole output contract (human, `--json`, `--jq`, bare `--json`, an empty
/// list) in one snapshot, so a change to any of it shows up as one reviewed diff.
pub fn output_report(
    runs: &[&[&str]],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> String {
    let mut report = String::new();
    for argv in runs {
        let (result, out) = run_captured(argv, Arc::clone(fake), git);
        let ending = match result {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("exit {}: {e}", e.exit_code()),
        };
        report.push_str(&format!("$ fjo {}\n{out}-> {ending}\n\n", argv.join(" ")));
    }
    report
}

/// The same helpers, with [`example::api`] at [`EXAMPLE`]: for the groups (`times`, `stopwatch`,
/// `wiki`, `mirror`, `package`, `nodeinfo`) whose snapshots name that host.
pub mod example {
    pub use super::{as_json, emitted, listed, method, one_page, term};

    /// An `Api` over a fake transport, at [`super::EXAMPLE`].
    pub fn api(
        fake: std::sync::Arc<forgejo_core::http::transport::FakeTransport>,
    ) -> forgejo_client::Api {
        super::api_at(super::EXAMPLE, fake)
    }
}

/// `line` split into words as a POSIX shell splits it, for the quoting [`shell_word`] writes:
/// blanks separate words, and `'…'` holds anything but a `'`, which is spelled `'\''`.
///
/// [`shell_word`]: forgejo_core::dry_run::shell_word
pub fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    w.push(q);
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(word);
    words
}

/// A printed `fjo …` command parsed back by the real command line, as if pasted into a shell:
/// what it means, or clap's refusal.
pub fn parse_back(printed: &str) -> Result<clap::ArgMatches, clap::Error> {
    crate::cli::command().try_get_matches_from(shell_words(printed))
}

/// The values the argument `id` has on the leaf [`parse_back`] reached through `path`, as given;
/// empty when it has none or there is no such leaf.
pub fn leaf_values(matches: &clap::ArgMatches, path: &[&str], id: &str) -> Vec<String> {
    path.iter()
        .try_fold(matches, |m, name| m.subcommand_matches(name))
        .and_then(|leaf| leaf.get_raw(id))
        .map(|raw| raw.map(|v| v.to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

/// One line of this crate's shipping source.
pub struct SourceLine {
    /// The file, from `src/`, with `/` between its parts.
    pub file: String,
    pub number: usize,
    /// The line without its indentation.
    pub text: String,
    /// Whether it is documentation: a comment, an attribute (clap's help is one), or a constant,
    /// which is where help text lives and what cannot know the command line.
    pub fixed: bool,
}

/// Every line of the crate's source that ships: no test module (it comes last in its file) and no
/// file that is one.
pub fn shipping_source() -> Vec<SourceLine> {
    shipping_source_of("fjo")
}

/// [`shipping_source`] of the crate `name` in this workspace.
pub fn shipping_source_of(name: &str) -> Vec<SourceLine> {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(name).join("src");
    let mut out = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let file = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
            let is_test = file.ends_with("/tests.rs")
                || file.ends_with("/testing.rs")
                || file.contains("_tests/");
            if file.ends_with(".rs") && !is_test {
                shipping_lines(&file, &std::fs::read_to_string(&path).unwrap(), &mut out);
            }
        }
    }
    assert!(out.len() > 10_000, "the walk found only {} lines", out.len());
    out
}

/// The lines of one file, for [`shipping_source`].
fn shipping_lines(file: &str, text: &str, out: &mut Vec<SourceLine>) {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    // What ends the attribute or constant being read.
    let mut until: Option<char> = None;
    for (n, line) in lines.iter().enumerate() {
        let next = lines.get(n + 1).copied().unwrap_or_default();
        if *line == "#[cfg(test)]" && next.starts_with("mod ") && next.ends_with('{') {
            return;
        }
        let comment = line.starts_with("//");
        if until.is_none() && !comment {
            let item = line.strip_prefix("pub").map_or(*line, |rest| {
                rest.split_once(") ").filter(|_| rest.starts_with('(')).map_or(rest, |(_, i)| i)
            });
            let item = item.trim_start();
            until = if line.starts_with("#[") || line.starts_with("#![") {
                Some(']')
            } else if (item.starts_with("const ") && !item.starts_with("const fn"))
                || item.starts_with("static ")
            {
                Some(';')
            } else {
                None
            };
        }
        out.push(SourceLine {
            file: file.to_owned(),
            number: n + 1,
            text: (*line).to_owned(),
            fixed: comment || until.is_some(),
        });
        if !comment && until.is_some_and(|end| line.ends_with(end)) {
            until = None;
        }
    }
}
