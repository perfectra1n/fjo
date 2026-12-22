//! Dry runs: send the reads, withhold the writes, and say what the writes would have been.
//!
//! # The shape, and why it is structural
//!
//! A dry run is not something each command implements. It is a property of the two seams every
//! command already goes through to change anything: the HTTP [`Transport`] and the [`GitCtx`]
//! that runs `git`. [`DryRunTransport`] and [`DryRunGit`] wrap those seams, so a command that
//! was written before dry runs existed — or one written next year by somebody who never heard of
//! them — withholds its writes without a line of code to forget.
//!
//! - A **read** passes through untouched: `GET`, `HEAD` and `OPTIONS` on the wire, but for the
//!   few routes where Forgejo writes on a `GET` ([`is_read`]); `rev-parse`,
//!   `log`, `config --get` and their kin in git. A dry run that refused to read could not find
//!   the issue it was about to close, and would preview nothing.
//! - A **write** is recorded in the shared [`DryRunLog`] and answered with
//!   [`ErrorKind::DryRunWithheld`]. The command therefore **stops at its first write**: there is
//!   no invented response for it to carry on with, so it cannot go on to print a URL for a pull
//!   request that does not exist, or to act on an id the server never assigned.
//!
//! The binary prints the log when the command returns. A loop over independent targets can keep
//! going past a withheld write ([`withheld`] tells it which error that is) and every write it
//! would have made ends up in the same log.
//!
//! # What is printed is what would have been sent, minus the secrets
//!
//! URLs go through [`redact::url`]; JSON and form bodies have every value under a
//! secret-looking key replaced with [`redact::MASK`] (see [`redact::is_sensitive_body_key`]).
//! A dry run exists to be read and pasted into a review, which is exactly where a leaked
//! password would end up.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use http::Method;
use serde_json::Value;

use crate::context::git::{GitCtx, GitIo, GitOutput, RedirectsOff, Remote, contacts_a_remote};
use crate::error::{Error, ErrorKind, Result};
use crate::http::Source;
use crate::http::multipart::Part;
use crate::http::redact::{self, BodyContext};
use crate::http::transport::{HttpRequest, OutBody, Response, Transport};

/// Everything a dry run withheld, in the order it was withheld.
///
/// Shared (`Arc`) between the transports, the git wrapper and whoever prints the report. A
/// `std` mutex because it is only ever held for one push or one clone, never across an `.await`.
#[derive(Debug, Default)]
pub struct DryRunLog {
    entries: Mutex<Vec<Withheld>>,
}

impl DryRunLog {
    /// A fresh, empty log, already shareable.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record a withheld write and return the error that stops the command there.
    pub fn withhold(&self, what: Withheld) -> Error {
        let mut err = Error::new(ErrorKind::DryRunWithheld { what: what.to_string() });
        if let Withheld::Request(r) = &what {
            err.ctx.withheld_body = Some(r.body.clone());
        }
        if let Ok(mut entries) = self.entries.lock() {
            entries.push(what);
        }
        err
    }

    /// Everything withheld so far.
    pub fn entries(&self) -> Vec<Withheld> {
        self.entries.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().map(|e| e.is_empty()).unwrap_or(true)
    }
}

/// Whether `err` is a dry run's withheld write rather than a real failure.
///
/// For a command that acts on several independent targets: it may treat a withheld write as
/// done and carry on to the next target, so the report lists all of them. It must not print a
/// per-target success line for it.
pub fn withheld(err: &Error) -> bool {
    matches!(err.kind(), ErrorKind::DryRunWithheld { .. })
}

/// One write a dry run did not perform.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Withheld {
    /// An HTTP request other than a read.
    Request(WithheldRequest),
    /// A local command that would have changed something: a `git push`, a `git clone`.
    Command(WithheldCommand),
}

impl fmt::Display for Withheld {
    /// The one-line form: `POST https://host/api/v1/…` or `git -C dir push origin main`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(r) => write!(f, "{} {}", r.method, r.url),
            Self::Command(c) => c.fmt(f),
        }
    }
}

/// An HTTP request a dry run withheld. The URL is already redacted.
#[derive(Debug, Clone, PartialEq)]
pub struct WithheldRequest {
    pub method: Method,
    pub url: String,
    pub body: WithheldBody,
}

/// The body of a withheld request, in the most readable form available.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum WithheldBody {
    None,
    /// A JSON document, secret values masked.
    Json(Value),
    /// `application/x-www-form-urlencoded` pairs, secret values masked.
    Form(Vec<(String, String)>),
    /// A body that is not shown byte for byte: an upload, a multipart form, opaque bytes. The
    /// text says what it would have been.
    Described(String),
}

impl WithheldBody {
    /// The body as a dry run's report shows it under the request's line, unindented: the JSON
    /// pretty-printed, a form's `key=value` pairs, or in parentheses what an upload would have
    /// been. Nothing for no body. The one rendering of a withheld body, for the report and for
    /// the error that stops the command.
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Json(v) => serde_json::to_string_pretty(v)
                .unwrap_or_else(|_| v.to_string())
                .lines()
                .map(str::to_owned)
                .collect(),
            Self::Form(pairs) => pairs.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            Self::Described(text) => vec![format!("({text})")],
        }
    }
}

/// A local command a dry run withheld.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldCommand {
    pub program: String,
    /// Where it would have run; `None` is the current directory.
    pub dir: Option<PathBuf>,
    /// Arguments, credentials in URLs already redacted.
    pub args: Vec<String>,
}

impl fmt::Display for WithheldCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        if let Some(dir) = &self.dir {
            write!(f, " -C {}", shell_word(&dir.to_string_lossy()))?;
        }
        for arg in &self.args {
            write!(f, " {}", shell_word(arg))?;
        }
        Ok(())
    }
}

/// Quote a word only when a shell would split or expand it, so the common case stays readable
/// and the uncommon one stays pasteable. The one quoting for every command fjo prints for a
/// reader to paste.
///
/// zsh counts: `^` is a glob operator there under `extendedglob`, and a word starting with `=`
/// is replaced by the path of the command it names, so both are quoted.
pub fn shell_word(s: &str) -> String {
    let plain = !s.is_empty()
        && !s.starts_with('=')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:=@,+%".contains(&b));
    if plain { s.to_owned() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

/// `s` as one PowerShell word, in single quotes. PowerShell takes the typographic quotes
/// (`‘ ’ ‚ ‛`) for the plain one, so each of them ends the word too unless it is written twice.
pub fn powershell_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

// ------------------------------------------------------------------------------------ HTTP

/// Whether a request only reads: what a dry run sends rather than withholds.
///
/// `GET`, `HEAD` and `OPTIONS`, except to a route where Forgejo changes something on a `GET`
/// (`get_writes`). Everything else — including methods nobody uses against Forgejo — is a
/// write until proven otherwise, which is the safe direction to be wrong in. `target` is the URL
/// or just its path; a query is ignored.
pub fn is_read(method: &Method, target: &str) -> bool {
    (*method == Method::GET || *method == Method::HEAD || *method == Method::OPTIONS)
        && !get_writes(target)
}

/// Whether fetching `target` is asking Forgejo to change something. These routes answer a `GET`
/// by writing, whoever fetches them and why:
///
/// - the API's `…/runners/registration-token` (a repository's, an organisation's, the user's
///   and the two under `/admin`) creates a token when there is none or the last one was used;
/// - the web's `…/runners/reset_registration_token` always replaces the token, so a runner about
///   to register with the old one no longer can;
/// - the web's `/user/activate_email` confirms an address, and `/user/activate` an account or
///   sends the mail for it again.
///
/// They are not the only `GET`s with an effect. A page is a visit: opening an issue, a pull
/// request or a repository through a web route marks its notifications read for the signed-in
/// account. Those are sent, as the reads they are; `docs/output.md` says so.
///
/// The path is judged as the HTTP client will send it — parsed as a URL, which turns `\` into
/// `/`, drops tabs and line ends and resolves `..` — and then decoded, as the server does. A
/// trailing slash or a query does not hide a route, and a file that happens to be called
/// `registration-token` is not one.
fn get_writes(target: &str) -> bool {
    let absolute =
        reqwest::Url::parse(target).ok().filter(|u| target.contains("://") && u.has_host());
    let parsed = match absolute {
        Some(url) => Ok(url),
        None => {
            reqwest::Url::parse(&format!("http://localhost/{}", target.trim_start_matches('/')))
        }
    };
    // What cannot be judged is not called a read.
    let Ok(url) = parsed else { return true };
    let path = form_decode(url.path());
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    matches!(
        segments.as_slice(),
        [.., "runners", "registration-token" | "reset_registration_token"]
            | [.., "user", "activate" | "activate_email"]
    )
}

/// A transport that sends reads through `inner` and withholds everything else.
pub struct DryRunTransport {
    inner: Arc<dyn Transport>,
    log: Arc<DryRunLog>,
}

impl DryRunTransport {
    pub fn new(inner: Arc<dyn Transport>, log: Arc<DryRunLog>) -> Self {
        Self { inner, log }
    }
}

impl fmt::Debug for DryRunTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DryRunTransport").field("inner", &self.inner.name()).finish()
    }
}

impl Transport for DryRunTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        if is_read(&req.method, req.url.as_str()) {
            return self.inner.execute(req);
        }
        let err = self.log.withhold(Withheld::Request(describe_request(&req)));
        Box::pin(async move { Err(err) })
    }

    fn name(&self) -> &'static str {
        "DryRunTransport"
    }
}

/// The record of a request, built from what would have gone on the wire.
pub fn describe_request(req: &HttpRequest) -> WithheldRequest {
    WithheldRequest {
        method: req.method.clone(),
        url: redact::url(req.url.as_str()).into_owned(),
        body: describe_body(&req.body, BodyContext::for_request(req.url.as_str())),
    }
}

/// Describe a request body, masked for where it is going (see [`redact::body_value`]).
pub fn describe_body(body: &OutBody, cx: BodyContext<'_>) -> WithheldBody {
    match body {
        OutBody::Empty => WithheldBody::None,
        OutBody::Bytes { mime, data } => describe_bytes(mime, data, cx),
        OutBody::Stream { mime, src, .. } => WithheldBody::Described(match src {
            // The size comes from the file's metadata: a dry run never opens the file it would
            // have uploaded, which may be large or not readable until the real run.
            Source::Path(p) => match std::fs::metadata(p) {
                Ok(meta) => format!("{mime} body: <{} bytes from {}>", meta.len(), p.display()),
                Err(_) => format!("{mime} body: <unreadable file {}>", p.display()),
            },
            Source::Bytes(_) | Source::Stdin => {
                format!("{mime} body from {}", describe_source(src))
            }
        }),
        OutBody::Multipart { parts, .. } => WithheldBody::Described(format!(
            "multipart form: {}",
            parts.iter().map(describe_part).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn describe_bytes(mime: &str, data: &[u8], cx: BodyContext<'_>) -> WithheldBody {
    let essence = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if (essence == "application/json" || essence.ends_with("+json"))
        && let Ok(mut value) = serde_json::from_slice::<Value>(data)
    {
        redact::json_body(cx, &mut value);
        return WithheldBody::Json(value);
    }
    if essence == "application/x-www-form-urlencoded" {
        let decoded: Vec<(String, String)> = String::from_utf8_lossy(data)
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (form_decode(k), form_decode(v))
            })
            .collect();
        return form(cx, &decoded);
    }
    WithheldBody::Described(format!("{} bytes of {mime}", data.len()))
}

/// Describe a web-route request body, as [`crate::web::WebClient`] would have sent it to `url`.
pub fn describe_web_body(url: &str, body: &crate::web::client::WebBody) -> WithheldBody {
    use crate::web::client::WebBody;
    let cx = BodyContext::for_request(url);
    match body {
        WebBody::None => WithheldBody::None,
        WebBody::Form(fields) => form(cx, fields),
        WebBody::Json(data) => describe_bytes("application/json", data, cx),
    }
}

/// Form fields as a dry run shows them: every value through [`redact::body_pairs`].
fn form(cx: BodyContext<'_>, fields: &[(String, String)]) -> WithheldBody {
    WithheldBody::Form(redact::body_pairs(cx, fields.iter().map(|(k, v)| (k.as_str(), v.as_str()))))
}

/// Decode one half of a form pair, with the same rules the query string uses. A value that does
/// not decode to UTF-8 is shown as sent rather than dropped.
fn form_decode(s: &str) -> String {
    crate::http::encode::decode_query(s).map_or_else(|| s.to_owned(), |d| d.into_owned())
}

fn describe_source(src: &Source) -> String {
    match src {
        Source::Path(p) => p.display().to_string(),
        Source::Bytes(b) => format!("{} bytes in memory", b.len()),
        Source::Stdin => "stdin".to_owned(),
    }
}

fn describe_part(part: &Part) -> String {
    match &part.filename {
        Some(name) => format!("{} = {name} ({})", part.name, describe_source(&part.src)),
        None => format!("{} ({})", part.name, describe_source(&part.src)),
    }
}

// ------------------------------------------------------------------------------------- git

/// A [`GitCtx`] that runs reads and withholds writes.
///
/// Wraps the context a command was going to use, so `clone`, `fetch`, `push`, `checkout` and
/// every other provided method — all written in terms of [`GitCtx::exec`] — are covered by
/// classifying one argv.
pub struct DryRunGit<G> {
    inner: G,
    log: Arc<DryRunLog>,
    /// Shown as `git -C <dir>` in the report.
    dir: Option<PathBuf>,
}

impl<G: GitCtx> DryRunGit<G> {
    pub fn new(inner: G, log: Arc<DryRunLog>, dir: Option<PathBuf>) -> Self {
        Self { inner, log, dir }
    }

    fn withhold(&self, args: &[OsString]) -> Error {
        let remote = contacts_a_remote(args);
        let own = if remote { self.inner.instance_args() } else { Vec::new() };
        self.log.withhold(Withheld::Command(WithheldCommand {
            program: "git".to_owned(),
            dir: self.dir.clone(),
            // Each argument as free text: git reads a password only in a `scheme://` URL, and an
            // `@` elsewhere (`user.email=a@b`, a ref) is not one to mask.
            args: own
                .into_iter()
                .chain(args.iter().map(|a| a.to_string_lossy().into_owned()))
                .map(|a| redact::argument(&a).into_owned())
                .collect(),
        }))
    }
}

impl<G: GitCtx> GitCtx for DryRunGit<G> {
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        if !git_reads_only(argv) {
            return Err(self.withhold(argv));
        }
        match read_argv(argv, || self.inner.git_version()) {
            Some(read) => self.inner.exec(&read, io),
            // This git cannot run it as a read (a fetch without `--refmap`): it is withheld.
            None => Err(self.withhold(argv)),
        }
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        self.inner.git_dir()
    }

    fn git_version(&self) -> Option<GitVersion> {
        self.inner.git_version()
    }

    fn redirects_off(&self) -> Option<RedirectsOff> {
        self.inner.redirects_off()
    }

    fn instance_args(&self) -> Vec<String> {
        self.inner.instance_args()
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        self.inner.remotes()
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        self.inner.config_get(key)
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        self.inner.config_get_regexp(pattern)
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        Err(self.withhold(&os(&["config", "--local", key, value])))
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        Err(self.withhold(&os(&["config", "--local", "--unset-all", key])))
    }

    fn current_branch(&self) -> Result<Option<String>> {
        self.inner.current_branch()
    }
}

pub use crate::context::git::GitVersion;

/// An option a dry-run read is run with, and the git release that first has it.
#[derive(Debug, Clone, Copy)]
pub struct GatedOption {
    pub option: &'static str,
    pub since: GitVersion,
    /// Without it the read is not safe to run: an older git has the read withheld instead.
    /// Without an inessential one, the read runs and the one effect it prevented happens.
    pub essential: bool,
}

const fn gated(option: &'static str, since: GitVersion, essential: bool) -> GatedOption {
    GatedOption { option, since, essential }
}

/// Since when git honours `GIT_OPTIONAL_LOCKS=0`, which `GitCli` sets on every invocation, dry
/// run or not, so a read does not refresh the index behind an editor's back. `status` is the
/// read that would: it takes the index lock and writes refreshed stat data back. Before 2.15
/// nothing turns that off, so there a dry-run `status` is withheld ([`OPTIONAL_LOCK_TAKERS`]);
/// every other read fjo runs leaves the index alone either way.
pub const OPTIONAL_LOCKS_HONOURED_SINCE: GitVersion = GitVersion(2, 15);

/// Reads that write the index when allowed to.
pub const OPTIONAL_LOCK_TAKERS: &[&str] = &["status"];

/// Configuration every dry-run read runs with, on every git: no `gc --auto` and no
/// `maintenance --auto`, either of which a fetch (or a commit-graph-writing read) may start, and
/// which repack, prune and rewrite files in the repository. `-c` is git's own and older than any
/// git fjo runs on, and an unknown key is ignored, so there is nothing to gate.
pub const DRY_RUN_CONFIG: &[&str] = &["-c", "gc.auto=0", "-c", "maintenance.auto=false"];

/// Options a fetch runs with under a dry run, so that it adds objects and changes nothing a user
/// can see: no tags, no pruning, no `FETCH_HEAD`, no submodules, and — `--refmap=` with the
/// refspecs on the command line — no remote-tracking ref updated either. A command that needs
/// what it fetched resolves it by object id, never through a ref (`pr create --fill`, `pr
/// merge`'s head check), so it still finds it.
///
/// On an older git: before 2.29 there is no `--no-write-fetch-head`, so `FETCH_HEAD` is written
/// (the one visible effect a dry-run fetch can have, and only there); before 2.17 there is no
/// `--no-prune-tags`, and no `fetch.pruneTags` for it to override either; before 2.1 there is no
/// `--refmap`, and a fetch is withheld rather than run.
pub const DRY_RUN_FETCH: &[GatedOption] = &[
    gated("--no-tags", GitVersion(1, 0), true),
    gated("--no-prune", GitVersion(1, 0), true),
    gated("--no-prune-tags", GitVersion(2, 17), false),
    gated("--no-write-fetch-head", GitVersion(2, 29), false),
    gated("--no-recurse-submodules", GitVersion(1, 8), true),
    gated("--refmap=", GitVersion(2, 1), true),
];

/// The argv a read actually runs with during a dry run, decided here once for every read: with
/// [`DRY_RUN_CONFIG`], and a `fetch` with [`DRY_RUN_FETCH`] as far as the git underneath has
/// each option. `None` when the read cannot be run safely on that git (an essential fetch option
/// missing, or a `status` before [`OPTIONAL_LOCKS_HONOURED_SINCE`]), so it is withheld.
///
/// `version` is asked only for a `fetch` or a `status`, the reads that depend on it; an unknown
/// version is taken to be current.
pub fn read_argv(
    argv: &[OsString],
    version: impl FnOnce() -> Option<GitVersion>,
) -> Option<Vec<OsString>> {
    let words: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let sub_at = words.len() - skip_global_options(&words).len();
    let sub = words.get(sub_at).map(String::as_str);
    let is_status = sub.is_some_and(|s| OPTIONAL_LOCK_TAKERS.contains(&s));
    let version = if sub == Some("fetch") || is_status { version() } else { None };
    let has = |since: GitVersion| version.is_none_or(|v| v >= since);
    if is_status && !has(OPTIONAL_LOCKS_HONOURED_SINCE) {
        return None;
    }
    let mut out: Vec<OsString> = Vec::with_capacity(argv.len() + 4 + DRY_RUN_FETCH.len());
    out.extend(DRY_RUN_CONFIG.iter().map(OsString::from));
    out.extend(argv[..sub_at].iter().cloned());
    if let Some(sub) = argv.get(sub_at) {
        out.push(sub.clone());
        if sub == "fetch" {
            for option in DRY_RUN_FETCH {
                match (has(option.since), option.essential) {
                    (true, _) => out.push(option.option.into()),
                    (false, true) => return None,
                    (false, false) => {}
                }
            }
        }
        out.extend(argv[sub_at + 1..].iter().cloned());
    }
    Some(out)
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// What a read-only form of one `git` subcommand may carry.
struct ReadForm {
    sub: &'static str,
    /// Options it may take. An entry ending in `=` matches any `--opt=value`; anything not
    /// listed makes the invocation a write, however harmless it might be.
    flags: &'static [&'static str],
    positionals: Positionals,
}

/// Which non-option words a read-only form may carry.
#[derive(Clone, Copy)]
enum Positionals {
    /// Revisions, ranges, paths, patterns: none of them writes.
    Any,
    /// At most this many (`symbolic-ref NAME` reads; `symbolic-ref NAME REF` writes).
    AtMost(usize),

    /// A remote and at least one refspec, each a single ref name (`src:dst` writes `dst`, and
    /// `tag NAME` writes the tag). Without a refspec git fetches the configured ones, which update remote-tracking
    /// refs, and `--refmap=` cannot stop that (git refuses it without command-line refspecs).
    RefspecsWithoutDestination,
}

/// Every read-only form fjo, or anything built on its `GitCtx`, is allowed to run during a dry
/// run. An allowlist of options per subcommand rather than a denylist of writing ones: git
/// grows options (`diff --output`, `fetch --unshallow`) faster than a denylist could follow,
/// and an unknown option costs a dry run its preview where a missed one would break its promise.
const READ_FORMS: &[ReadForm] = &[
    ReadForm {
        sub: "rev-parse",
        flags: &[
            "--git-dir",
            "--absolute-git-dir",
            "--git-common-dir",
            "--show-toplevel",
            "--is-inside-work-tree",
            "--is-shallow-repository",
            "--verify",
            "--quiet",
            "-q",
            "--abbrev-ref",
            "--short",
            "--short=",
            "--symbolic-full-name",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "symbolic-ref",
        flags: &["--quiet", "-q", "--short"],
        positionals: Positionals::AtMost(1),
    },
    ReadForm {
        sub: "merge-base",
        flags: &["--is-ancestor", "--all", "--fork-point", "--octopus", "--independent"],
        positionals: Positionals::Any,
    },
    // Adds the objects of the merge, as a fetch does, and touches no ref, index or file.
    ReadForm {
        sub: "merge-tree",
        flags: &["--write-tree", "--merge-base="],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "status",
        flags: &[
            "--porcelain",
            "--porcelain=",
            "-s",
            "--short",
            "-b",
            "--branch",
            "-z",
            "--untracked-files=",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "log",
        flags: &[
            "--reverse",
            "--no-merges",
            "--first-parent",
            "--pretty=",
            "--format=",
            "--oneline",
            "--max-count=",
            "--abbrev-commit",
            "--no-decorate",
            "--no-color",
            "--date=",
            "-z",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "diff",
        flags: &[
            "--name-only",
            "--name-status",
            "--stat",
            "--numstat",
            "--shortstat",
            "--quiet",
            "--exit-code",
            "--no-color",
            "--no-ext-diff",
            "--patch",
            "-p",
            "--binary",
            "--cached",
            "--staged",
            "-z",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "show",
        flags: &[
            "--format=",
            "--pretty=",
            "--no-patch",
            "-s",
            "--stat",
            "--name-only",
            "--oneline",
            "--quiet",
            "--no-color",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "rev-list",
        flags: &[
            "--count",
            "--reverse",
            "--no-merges",
            "--first-parent",
            "--max-count=",
            "--left-right",
            "--parents",
            "--format=",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "for-each-ref",
        flags: &["--format=", "--sort=", "--count=", "--points-at=", "--contains=", "--merged="],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "ls-remote",
        flags: &["--heads", "--tags", "--refs", "--quiet", "-q", "--exit-code", "--symref"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "show-ref",
        flags: &["--verify", "--quiet", "-q", "--heads", "--tags", "--hash", "-s"],
        positionals: Positionals::Any,
    },
    ReadForm { sub: "cat-file", flags: &["-t", "-s", "-e", "-p"], positionals: Positionals::Any },
    ReadForm {
        sub: "ls-files",
        flags: &["--cached", "-c", "--others", "-o", "--exclude-standard", "--error-unmatch", "-z"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "describe",
        flags: &["--tags", "--always", "--abbrev=", "--exact-match", "--long"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "name-rev",
        flags: &["--name-only", "--no-undefined"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "check-ref-format",
        flags: &["--branch", "--normalize", "--allow-onelevel"],
        positionals: Positionals::Any,
    },
    ReadForm { sub: "var", flags: &[], positionals: Positionals::Any },
    ReadForm { sub: "version", flags: &[], positionals: Positionals::AtMost(0) },
    ReadForm {
        sub: "branch",
        flags: &[
            "--show-current",
            "--list",
            "-l",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--format=",
            "--sort=",
        ],
        positionals: Positionals::AtMost(0),
    },
    // A fetch of named refspecs, none with a local destination, run with [`DRY_RUN_FETCH`]
    // ([`read_argv`]) adds objects and moves no ref. `--prune`, `--tags`, `--depth`,
    // `--unshallow` and the rest are not listed, so each is a write.
    ReadForm {
        sub: "fetch",
        flags: &["--quiet", "-q", "--no-tags", "--progress"],
        positionals: Positionals::RefspecsWithoutDestination,
    },
];

/// Whether `argv` (the arguments after `git`) only reads.
///
/// An allowlist all the way down: a subcommand, an option, or a shape of positional this does
/// not know is a write. Wrongly withholding a read costs a dry run its preview; wrongly running
/// a write breaks the promise the flag makes.
pub fn git_reads_only(argv: &[OsString]) -> bool {
    let words: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let rest = skip_global_options(&words);
    let Some((sub, args)) = rest.split_first() else { return true };
    match sub.as_str() {
        "config" => config_reads_only(args),
        "remote" => remote_reads_only(args),
        "worktree" => {
            args.first().is_some_and(|a| a == "list")
                && args.iter().skip(1).all(|a| matches!(a.as_str(), "--porcelain" | "-v" | "-z"))
        }
        "tag" => {
            let listing = args.iter().any(|a| a == "-l" || a == "--list");
            args.iter().all(|a| {
                if a.starts_with('-') {
                    matches!(a.as_str(), "-l" | "--list")
                        || a.starts_with("--sort=")
                        || a.starts_with("--format=")
                } else {
                    listing
                }
            })
        }
        other => {
            READ_FORMS.iter().find(|f| f.sub == other).is_some_and(|form| form_allows(form, args))
        }
    }
}

fn form_allows(form: &ReadForm, args: &[String]) -> bool {
    // `--` ends the options: what follows is paths, which only a form taking any positionals
    // reads, and which are never options however they are spelled.
    let (args, after) = match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], Some(&args[i + 1..])),
        None => (args, None),
    };
    if after.is_some() && !matches!(form.positionals, Positionals::Any) {
        return false;
    }
    let (flags, positionals): (Vec<&String>, Vec<&String>) =
        args.iter().partition(|a| a.starts_with('-') && a.len() > 1);
    let flag_ok = |a: &str| {
        form.flags.iter().any(|f| if f.ends_with('=') { a.starts_with(f) } else { a == *f })
    };
    if !flags.iter().all(|a| flag_ok(a)) {
        return false;
    }
    match form.positionals {
        Positionals::Any => true,
        Positionals::AtMost(n) => positionals.len() <= n,
        // After the remote, each refspec must be one ref name: a `:` names a destination, and
        // `tag <name>` is shorthand for `refs/tags/<name>:refs/tags/<name>`.
        Positionals::RefspecsWithoutDestination => {
            positionals.len() >= 2
                && positionals.iter().skip(1).all(|p| p.as_str() != "tag" && !p.contains(':'))
        }
    }
}

/// `git remote` reads only as `remote`, `remote -v`, or `remote get-url [--push|--all] NAME`.
/// `remote -v add …` is an `add`, whatever came before it.
fn remote_reads_only(args: &[String]) -> bool {
    match args.split_first() {
        None => true,
        Some((first, rest)) if first == "-v" || first == "--verbose" => rest.is_empty(),
        Some((first, rest)) if first == "get-url" => {
            rest.iter().all(|a| !a.starts_with('-') || a == "--push" || a == "--all")
        }
        Some(_) => false,
    }
}

/// `git config` reads only with a get or list action, and only read-only modifiers beside it.
fn config_reads_only(args: &[String]) -> bool {
    const GETS: &[&str] = &["--get", "--get-all", "--get-regexp", "--get-urlmatch", "--list", "-l"];
    const MODIFIERS: &[&str] = &[
        "--local",
        "--global",
        "--system",
        "--null",
        "-z",
        "--name-only",
        "--includes",
        "--show-origin",
        "--show-scope",
    ];
    let mut flags = args.iter().filter(|a| a.starts_with('-'));
    let has_get = args.iter().any(|a| GETS.contains(&a.as_str()));
    has_get
        && flags.all(|a| {
            GETS.contains(&a.as_str())
                || MODIFIERS.contains(&a.as_str())
                || a.starts_with("--type=")
        })
}

/// Drop `git`'s own options (`-C dir`, `-c k=v`, `--no-pager`, …) to reach the subcommand.
fn skip_global_options(words: &[String]) -> &[String] {
    let mut i = 0;
    while let Some(w) = words.get(i) {
        match w.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            w if w.starts_with('-') => i += 1,
            _ => break,
        }
    }
    words.get(i..).unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::git::FakeGit;
    use crate::http::transport::{Canned, FakeTransport, Redirects};
    use bytes::Bytes;
    use http::HeaderMap;

    /// Bug this prevents: a printed command that zsh expands rather than runs as shown. With
    /// `extendedglob`, `^` anywhere is a glob operator (`^main` is every file but `main`), and a
    /// word starting with `=` is replaced by the path of the command it names (`=ls`).
    #[test]
    fn shell_word_quotes_what_zsh_would_expand() {
        assert_eq!(shell_word("^main"), "'^main'");
        assert_eq!(shell_word("v1^2"), "'v1^2'");
        assert_eq!(shell_word("=ls"), "'=ls'");
        // `=` after the first character is a plain word in every shell (`key=value`).
        assert_eq!(shell_word("key=value"), "key=value");
        for plain in ["main", "o/r", "v1.0.0-rc.1+build", "-rc1", "user@host:8080", "50%"] {
            assert_eq!(shell_word(plain), plain);
        }
        assert_eq!(shell_word("it's"), r"'it'\''s'");
    }

    /// Bug this prevents: a fetch that fails during a dry run losing the hint that certificate
    /// checks, and with them redirects, are off.
    #[test]
    fn a_dry_run_says_whether_certificate_checks_are_off() {
        use crate::config::Insecure;
        use crate::context::git::{GitCli, GitTls, RedirectsOff, TrustedRoots};
        let dry = |git: GitCli| DryRunGit::new(git, DryRunLog::new(), None).redirects_off();
        let tls = GitTls { insecure: Insecure::SkipVerification, ..GitTls::default() };
        let roots = TrustedRoots::for_instance("https://git.example.org", tls);
        let on = dry(GitCli::in_dir(".").with_trusted_roots(roots));
        assert_eq!(on, Some(RedirectsOff::Unverified));
        assert_eq!(dry(GitCli::in_dir(".")), None);
    }

    fn req(method: Method, url: &str, body: OutBody) -> HttpRequest {
        HttpRequest {
            method,
            url: url.parse().expect("a url"),
            headers: HeaderMap::new(),
            body,
            timeout: None,
            instance: None,
            signer: None,
            redirects: Redirects::default(),
        }
    }

    fn json(v: &str) -> OutBody {
        OutBody::Bytes { mime: "application/json".into(), data: Bytes::from(v.to_owned()) }
    }

    /// Bug this prevents: `fjo web GET o/r/settings/actions/runners/reset_registration_token
    /// --dry-run` replacing the token runners register with, however the path is spelled.
    #[tokio::test]
    async fn a_get_that_forgejo_answers_by_writing_is_withheld() {
        for path in [
            "api/v1/repos/o/r/actions/runners/registration-token",
            "api/v1/orgs/acme/actions/runners/registration-token",
            "api/v1/user/actions/runners/registration-token",
            "api/v1/admin/actions/runners/registration-token",
            "api/v1/admin/runners/registration-token",
            "o/r/settings/actions/runners/reset_registration_token",
            "api/v1/admin/runners/registration-token/",
            "api/v1/admin/runners/registration-token?x=1/2",
            "api/v1/admin/runners/registration%2Dtoken",
            "api/v1/admin/runners/x/../registration-token/.",
            // What the HTTP client makes of these is the route.
            r"api/v1/admin/runners\registration-token",
            r"o\r\settings\actions\runners\reset_registration_token",
            "api/v1/admin/runners/registration-\ttoken",
            "api/v1/admin/run\nners/registration-token\r\n",
            "api/v1/admin/runners/x/%2E%2e/registration-token",
            "api/v1/admin/runners%2Fregistration-token",
            "user/activate_email?code=c&email=a@b.example",
            "user/activate?code=c",
        ] {
            for method in [Method::GET, Method::HEAD] {
                assert!(!is_read(&method, path), "{path}");
                let fake = Arc::new(FakeTransport::new());
                let log = DryRunLog::new();
                let t = DryRunTransport::new(fake.clone(), log.clone());
                let e = t.execute(req(method, &format!("https://h/{path}"), OutBody::Empty)).await;
                assert!(e.is_err_and(|e| withheld(&e)), "{path}");
                assert_eq!((fake.call_count(), log.entries().len()), (0, 1), "{path}");
            }
        }
        for path in [
            "api/v1/admin/actions/runners",
            "api/v1/admin/actions/runners/7",
            "api/v1/repos/o/r/contents/docs/registration-token",
            "o/r/settings/actions/runners?q=runners/registration-token",
            "o/r/settings/actions/runners#/runners/registration-token",
            "user/settings",
            "",
            "/",
        ] {
            assert!(is_read(&Method::GET, path), "{path}");
        }
    }

    /// The promise the flag makes: a write never reaches the transport underneath, and a read
    /// does, unrecorded.
    #[tokio::test]
    async fn reads_pass_through_and_writes_are_recorded_but_never_sent() {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let log = DryRunLog::new();
        let t = DryRunTransport::new(fake.clone(), log.clone());

        t.execute(req(Method::GET, "https://h/api/v1/user", OutBody::Empty)).await.unwrap();
        assert!(log.is_empty(), "a read is not a withheld write");

        for m in [Method::POST, Method::PATCH, Method::PUT, Method::DELETE] {
            let e = t
                .execute(req(m.clone(), "https://h/api/v1/repos/o/r/issues", json("{}")))
                .await
                .unwrap_err();
            assert!(withheld(&e), "{m}: {e:?}");
        }
        assert_eq!(fake.call_count(), 1, "only the GET may reach the inner transport");
        assert_eq!(log.entries().len(), 4);
    }

    /// Bug this prevents: `fjo admin user create --password … --dry-run` printing the password
    /// into a terminal scrollback or a CI log, which is the very place a dry run gets pasted.
    #[test]
    fn secrets_in_bodies_and_urls_are_masked() {
        let r = describe_request(&req(
            Method::POST,
            "https://h/api/v1/admin/users?token=s3cretvalue",
            json(
                r#"{"username":"bob","password":"hunter2","must_change_password":true,"nested":{"secret":"x"}}"#,
            ),
        ));
        assert!(!r.url.contains("s3cretvalue"), "{}", r.url);
        let WithheldBody::Json(v) = r.body else { panic!("a JSON body stays JSON") };
        assert_eq!(v["username"], "bob");
        assert_eq!(v["password"], redact::MASK);
        assert_eq!(v["must_change_password"], true, "a flag is not a secret");
        assert_eq!(v["nested"]["secret"], redact::MASK);

        let secret = describe_request(&req(
            Method::PUT,
            "https://h/api/v1/repos/o/r/actions/secrets/TOKEN",
            json(r#"{"data":"the-secret"}"#),
        ));
        let WithheldBody::Json(v) = secret.body else { panic!("JSON") };
        assert_eq!(v["data"], redact::MASK, "an Actions secret's data is the secret");

        let form = describe_body(
            &OutBody::Bytes {
                mime: "application/x-www-form-urlencoded".into(),
                data: Bytes::from_static(b"user_name=bob&password=hunter%202"),
            },
            BodyContext::default(),
        );
        assert_eq!(
            form,
            WithheldBody::Form(vec![
                ("user_name".into(), "bob".into()),
                ("password".into(), redact::MASK.into())
            ])
        );
    }

    /// Bug this prevents: a form value carrying credentials in a URL (`clone_addr` with
    /// userinfo) printed in clear because only its key was checked. Every body encoding goes
    /// through one rule.
    #[test]
    fn a_url_in_a_form_value_is_redacted_in_every_encoding() {
        let urlencoded = describe_body(
            &OutBody::Bytes {
                mime: "application/x-www-form-urlencoded".into(),
                data: Bytes::from_static(
                    b"clone_addr=https%3A%2F%2Fbob%3Atok123secret%40h%2Fo%2Fr",
                ),
            },
            BodyContext::default(),
        );
        let web = describe_web_body(
            "https://h/o/r/settings",
            &crate::web::client::WebBody::Form(vec![(
                "clone_addr".into(),
                "https://bob:tok123secret@h/o/r".into(),
            )]),
        );
        for body in [urlencoded, web] {
            let WithheldBody::Form(pairs) = body else { panic!("a form") };
            assert!(!pairs[0].1.contains("tok123secret"), "{pairs:?}");
            assert!(!pairs[0].1.contains("bob"), "the whole userinfo is masked: {pairs:?}");
        }
    }

    /// Bug this prevents: `fjo webhook create --url https://hooks.slack.com/services/…
    /// --dry-run` printing the receiver's secret, which for Slack, Discord and the like is the
    /// URL's path itself.
    #[test]
    fn a_foreign_webhook_url_keeps_only_its_host() {
        let slack = "https://hooks.slack.com/services/T000/B000/XXXXsecretXXXX";
        let discord = "https://discord.com/api/webhooks/1234/tok_SECRET_value";
        let r = describe_request(&req(
            Method::POST,
            "https://git.example.org/api/v1/repos/o/r/hooks",
            json(&format!(
                r#"{{"type":"slack","config":{{"url":"{slack}","content_type":"json"}},"target_url":"{discord}"}}"#
            )),
        ));
        let WithheldBody::Json(v) = r.body else { panic!("JSON") };
        assert_eq!(v["config"]["url"], format!("https://hooks.slack.com/{}", redact::MASK));
        assert_eq!(v["target_url"], format!("https://discord.com/{}", redact::MASK));
        assert_eq!(v["config"]["content_type"], "json", "other settings are untouched");

        // The instance's own URLs are repositories and users, which the reader needs to see.
        let own = describe_request(&req(
            Method::POST,
            "https://git.example.org/api/v1/repos/migrate",
            json(r#"{"clone_url":"https://git.example.org/o/r.git"}"#),
        ));
        let WithheldBody::Json(v) = own.body else { panic!("JSON") };
        assert_eq!(v["clone_url"], "https://git.example.org/o/r.git");

        // A form, through the web routes, follows the same rule.
        let web = describe_web_body(
            "https://git.example.org/o/r/settings/hooks/slack/new",
            &crate::web::client::WebBody::Form(vec![("payload_url".into(), slack.into())]),
        );
        let WithheldBody::Form(pairs) = web else { panic!("a form") };
        assert!(!pairs[0].1.contains("secret"), "{pairs:?}");
    }

    /// The argv rewrite every dry-run read goes through: one place, so no read can forget it.
    #[test]
    fn a_dry_run_read_starts_no_gc_and_a_fetch_moves_no_ref() {
        let words = |v: Vec<OsString>| -> Vec<String> {
            v.into_iter().map(|a| a.to_string_lossy().into_owned()).collect()
        };
        assert_eq!(
            words(read_argv(&os(&["status", "--porcelain"]), || None).unwrap()),
            ["-c", "gc.auto=0", "-c", "maintenance.auto=false", "status", "--porcelain"]
        );
        assert_eq!(
            words(
                read_argv(&os(&["-c", "http.x=y", "fetch", "--quiet", "origin", "main"]), || None)
                    .unwrap()
            ),
            [
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                "http.x=y",
                "fetch",
                "--no-tags",
                "--no-prune",
                "--no-prune-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--refmap=",
                "--quiet",
                "origin",
                "main",
            ]
        );
        // The wrapper runs exactly the rewritten argv.
        let git = DryRunGit::new(FakeGit::repo(), DryRunLog::new(), None);
        git.fetch(&crate::context::git::FetchSpec::new("origin").with_refspec("main")).unwrap();
        let ran = git.inner.actions()[0].argv.join(" ");
        assert!(ran.starts_with("-c gc.auto=0 -c maintenance.auto=false fetch --no-tags"), "{ran}");
        assert!(ran.contains("--refmap= origin main"), "{ran}");
    }

    /// Bug this prevents: a dry-run fetch failing outright on a git older than one of its
    /// options (`--no-write-fetch-head` is 2.29). The version is asked once, an inessential
    /// option is left out, and a fetch that cannot be made safe is withheld instead of run.
    #[test]
    fn a_dry_run_read_adapts_to_an_older_git() {
        let line = |v: &str| GitVersion::parse(&format!("git version {v}"));
        assert_eq!(line("2.39.2.windows.1"), Some(GitVersion(2, 39)));
        assert_eq!(
            GitVersion::parse("git version 2.39.3 (Apple Git-146)"),
            Some(GitVersion(2, 39))
        );
        assert_eq!(GitVersion::parse("not git"), None);

        let fetch = || crate::context::git::FetchSpec::new("origin").with_refspec("main");
        let git = DryRunGit::new(
            FakeGit::repo().with_version("git version 2.28.0"),
            DryRunLog::new(),
            None,
        );
        git.fetch(&fetch()).unwrap();
        git.fetch(&fetch()).unwrap();
        let ran = git.inner.actions()[0].argv.join(" ");
        assert!(!ran.contains("--no-write-fetch-head"), "{ran}");
        assert!(ran.contains("--no-prune-tags") && ran.contains("--refmap="), "{ran}");
        assert_eq!(git.inner.actions().len(), 2, "the version is not asked again");

        let ancient = DryRunGit::new(
            FakeGit::repo().with_version("git version 2.0.5"),
            DryRunLog::new(),
            None,
        );
        let e = ancient.fetch(&fetch()).unwrap_err();
        assert!(withheld(&e), "no --refmap: withheld, not run: {e:?}");
        assert!(ancient.inner.actions().is_empty());
        // Before 2.15 a `status` would write the index, so it is withheld; a read that leaves
        // the index alone runs, with no automatic gc on any git.
        let status = ancient.exec(&os(&["status", "--porcelain"]), GitIo::Capture).unwrap_err();
        assert!(withheld(&status), "{status:?}");
        ancient.exec(&os(&["rev-parse", "--git-dir"]), GitIo::Capture).unwrap();
        let ran = ancient.inner.actions()[0].argv.join(" ");
        assert_eq!(ran, "-c gc.auto=0 -c maintenance.auto=false rev-parse --git-dir");
    }

    /// Bug this prevents: a `git version` subprocess before every dry-run read. It is asked only
    /// for the reads that depend on it, a `fetch` or a `status`.
    #[test]
    fn the_version_is_asked_only_for_a_read_that_depends_on_it() {
        let asked = std::cell::Cell::new(0);
        let version = || {
            asked.set(asked.get() + 1);
            Some(GitVersion(2, 40))
        };
        for argv in [&["rev-parse", "--git-dir"][..], &["log", "--reverse"], &["remote", "-v"]] {
            read_argv(&os(argv), version).unwrap();
        }
        assert_eq!(asked.get(), 0, "no other read asks");
        read_argv(&os(&["status", "--porcelain"]), version).unwrap();
        read_argv(&os(&["fetch", "origin", "main"]), version).unwrap();
        assert_eq!(asked.get(), 2);
    }

    /// The rewrite against a real `git`: a fetch under a dry run brings the commit in, so a
    /// command can resolve it by id, and leaves every ref, tag and `FETCH_HEAD` as it was.
    #[test]
    fn a_dry_run_fetch_changes_no_ref_in_a_real_repository() {
        use crate::context::git::GitCli;
        let run = |dir: &std::path::Path, args: &[&str]| {
            let out = fjo_testenv::git()
                .current_dir(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let tmp = tempfile::tempdir().unwrap();
        let up = tmp.path().join("up");
        std::fs::create_dir(&up).unwrap();
        run(&up, &["init", "-q"]);
        run(&up, &["commit", "-q", "--allow-empty", "-m", "a"]);
        run(tmp.path(), &["clone", "-q", "up", "down"]);
        run(&up, &["commit", "-q", "--allow-empty", "-m", "b"]);
        run(&up, &["tag", "v2"]);
        let new_commit = run(&up, &["rev-parse", "HEAD"]);
        let down = tmp.path().join("down");
        let refs = || run(&down, &["for-each-ref", "--format=%(refname) %(objectname)"]);
        let before = refs();

        let git = DryRunGit::new(GitCli::in_dir(&down), DryRunLog::new(), None);
        git.fetch(&crate::context::git::FetchSpec::new("origin").with_refspec("main").quiet())
            .expect("a read runs");

        assert_eq!(refs(), before, "no ref, tag or remote-tracking branch moved");
        assert!(!down.join(".git/FETCH_HEAD").exists(), "no FETCH_HEAD");
        assert!(git.rev_exists(&format!("{new_commit}^{{commit}}")).unwrap(), "fetched by id");
    }

    #[test]
    fn uploads_are_described_rather_than_dumped() {
        let body = describe_body(
            &OutBody::Multipart {
                parts: vec![Part::file("attachment", "/tmp/a.zip")],
                progress: Default::default(),
            },
            BodyContext::default(),
        );
        let WithheldBody::Described(text) = body else { panic!("described") };
        assert!(text.contains("attachment = a.zip (/tmp/a.zip)"), "{text}");
    }

    #[test]
    fn git_reads_are_classified_by_an_allowlist() {
        let reads: &[&[&str]] = &[
            &["rev-parse", "--git-dir"],
            &["-C", "x", "log", "--reverse"],
            &["config", "--get", "remote.origin.url"],
            &["remote", "-v"],
            &["remote"],
            &["branch", "--show-current"],
            &["symbolic-ref", "refs/remotes/origin/HEAD"],
            &["fetch", "origin", "main"],
            &["fetch", "https://h/o/r.git", "main"],
            &["worktree", "list"],
            &["status", "--porcelain"],
            &["rev-parse", "--absolute-git-dir"],
            &["rev-parse", "--is-shallow-repository"],
            &["-C", "/r", "rev-parse", "--git-common-dir"],
            &["log", "--reverse", "--no-merges", "--pretty=format:%s", "main..HEAD"],
            &["merge-base", "--is-ancestor", "a", "b"],
            &["merge-tree", "--write-tree", "--merge-base=a^", "refs/heads/b", "a"],
            // The commits a merge brought in.
            &["rev-list", "--parents", "--max-count=1", "m"],
            &["rev-list", "--reverse", "--format=%an <%ae> %at %s", "--no-merges", "b..h"],
            &["rev-parse", "--verify", "--quiet", "abc^{commit}"],
            &["config", "--get-regexp", "remote\\..*\\.url"],
            &["remote", "get-url", "origin"],
            &["fetch", "--quiet", "origin", "main"],
            &["ls-remote", "origin", "refs/pull/5/head"],
            &["tag", "--list", "v*"],
            &["version"],
            &["config", "--get-urlmatch", "credential.helper", "https://h/"],
            // How `GitCli` carries `--insecure-skip-tls-verify`'s trusted roots, should they ever
            // reach an argv: git's own options, skipped before the subcommand is classified.
            &["-c", "http.https://h/.sslVerify=false", "fetch", "origin", "main"],
            // `--` ends the options: every word before it a revision, after it a path.
            &["rev-list", "--max-count=1", "a..b", "--"],
            &["log", "--reverse", "--no-merges", "--pretty=format:%s", "a..b", "--"],
            &["diff", "--cached", "--quiet", "HEAD", "--"],
            &["diff", "--name-only", "HEAD", "--", "--output=x"],
        ];
        let writes: &[&[&str]] = &[
            &["push", "origin", "main"],
            &["clone", "https://h/o/r.git", "r"],
            &["checkout", "-b", "x"],
            &["config", "--local", "fjo.repo", "o/r"],
            &["remote", "add", "fork", "url"],
            &["branch", "-D", "x"],
            &["branch", "new-branch"],
            &["fetch", "origin", "pull/5/head:pr-5"],
            &["fetch", "--prune", "origin"],
            // `--upload-pack` runs a program of the caller's choosing.
            &["ls-remote", "--upload-pack=x", "origin", "refs/pull/5/head"],
            // `tag NAME` fetches into refs/tags/NAME.
            &["fetch", "origin", "tag", "v1.0"],
            &["fetch", "origin", "main", "tag", "v1.0"],
            // No refspec: the configured ones would move remote-tracking refs.
            &["fetch", "--quiet", "origin"],
            &["symbolic-ref", "HEAD", "refs/heads/x"],
            &["worktree", "add", "p"],
            &["reset", "--hard", "x"],
            &["merge", "--ff-only", "x"],
            &["submodule", "update"],
            &["frobnicate"],
            &["-c", "http.https://h/.sslVerify=false", "push", "origin", "main"],
            // Options that make a read-looking command write, each one a reason the classifier
            // is an allowlist of options rather than of subcommands.
            &["fetch", "-P", "origin"],
            &["fetch", "--prune-tags", "origin"],
            &["fetch", "--tags", "origin"],
            &["fetch", "--depth=1", "origin"],
            &["fetch", "--unshallow", "origin"],
            &["fetch", "--deepen=2", "origin"],
            &["fetch", "--shallow-since=2020-01-01", "origin"],
            &["fetch", "--force", "origin", "main"],
            &["diff", "--output=/tmp/x", "a", "b"],
            &["diff", "--output", "/tmp/x"],
            &["log", "--output=/tmp/x"],
            &["config", "--get", "x", "--unset"],
            &["config", "user.name", "x"],
            &["remote", "set-url", "origin", "u"],
            &["remote", "-v", "add", "fork", "u"],
            &["remote", "--verbose", "remove", "fork"],
            &["tag", "v1"],
            &["worktree", "list", "--frob"],
            &["symbolic-ref", "--delete", "HEAD"],
            &["version", "--build-options", "x"],
            // A `--` does not make a write a read, nor end a limited form's count.
            &["checkout", "--no-overwrite-ignore", "main", "--"],
            &["log", "--output=/tmp/x", "--"],
            &["symbolic-ref", "HEAD", "--"],
        ];
        for argv in reads {
            assert!(git_reads_only(&os(argv)), "{argv:?} reads");
        }
        for argv in writes {
            assert!(!git_reads_only(&os(argv)), "{argv:?} writes");
        }
    }

    #[test]
    fn a_withheld_git_command_is_recorded_and_not_run() {
        let log = DryRunLog::new();
        let git = DryRunGit::new(FakeGit::repo(), log.clone(), Some(PathBuf::from("/work/r")));
        let e =
            git.run(&["push", "https://bob:pw@h/o/r.git", "HEAD:refs/for/main/topic"]).unwrap_err();
        assert!(withheld(&e));
        assert!(git.inner.actions().is_empty(), "nothing reached git");
        let line = log.entries()[0].to_string();
        assert_eq!(
            line,
            "git -C /work/r push 'https://<redacted>@h/o/r.git' HEAD:refs/for/main/topic"
        );
        assert!(withheld(&git.config_set_local("fjo.repo", "o/r").unwrap_err()));
    }

    /// The tests here run a real git, and are often run by one, which then names its repository.
    #[test]
    fn the_callers_repository_is_left_alone() {
        fjo_testenv::assert_tests_leave_the_callers_repository_alone(&[
            "a_dry_run_fetch_changes_no_ref",
        ]);
    }
}
