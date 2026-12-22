//! Porcelain plumbing shared by the `issue`, `label`, `milestone` and `release` groups.
//!
//! What is left here is the part that is **about issues, labels, milestones and releases**: the
//! sparse patch bodies, the newtyped API wrappers, and the name-to-id resolvers. The general
//! plumbing this file used to carry — the stderr note, `usage`, the editor split, the limit
//! chain — moved to [`crate::cmd::support`] once `cmd/mod.rs` could be edited again, and `@me` is
//! [`crate::args::UserArg`]. There is one `@me` resolver, which is what stops `-a @me` from coming
//! to mean two things.
//!
//! Three decisions here are worth reading before using any of it.
//!
//! # 1. Sparse patch bodies, not the generated `Edit*Option` models
//!
//! The Forgejo Swagger document does not record which properties are Go pointers, so the
//! generated `Edit*Option` structs have plain `String`/`bool`/`Vec` fields with no
//! `skip_serializing_if`. Every one of them therefore serialises **every** field, and Forgejo
//! reads a present-but-empty field as an instruction:
//!
//! | sent | Forgejo does |
//! | --- | --- |
//! | `"body": ""` | clears the issue body |
//! | `"state": ""` | `"" != "closed"`, so it **reopens a closed issue** |
//! | `"milestone": 0` | unsets the milestone |
//! | `"assignees": []` | unassigns everybody |
//! | `"draft": false` | **publishes a draft release** |
//!
//! So `fjo issue close 42` written the obvious way would close the issue and wipe its body,
//! and `fjo release edit v1 -n notes` would publish a draft. The bodies in this module are
//! `Option`-per-field and skip `None`, so an unmentioned field is genuinely absent from the
//! JSON.
//!
//! **The emitter has since been fixed** — a generated `Edit*Option` now skips the fields nobody
//! set, which `the_generated_edit_option_sends_nothing_it_was_not_given` below pins. These
//! structs stay because they are also how this module says "clear this field" as distinct from
//! "leave it alone", which the generated models still cannot express.
//!
//! # 2. Field discovery runs before the runtime exists
//!
//! [`Out::prepare`] is called at the top of a synchronous `run`, before `block_on`, so bare
//! `--json` needs no host, no token, and no network. That is a contract; see `docs/output.md`.
//!
//! Human output goes to stdout, notes and progress to stderr:
//!
//! `Out` owns the destination so that a command never reaches for `println!`, and so that
//! tests can capture what a command wrote without a subprocess.
//!
//! # 3. `IssueIndex` never becomes an `i64` outside this module
//!
//! The generated client takes `index: i64` and `id: i64` — it cannot tell them apart. The
//! wrappers at the bottom of this file take the newtypes, so every call site in layers above
//! is type-checked, and `.get()` appears in exactly one place per operation.

use std::io::{self, Write};
#[cfg(test)]
use std::sync::{Arc, Mutex};

use forgejo_client::Api;
use forgejo_client::meta_types::FieldSpec as GenSpec;
use forgejo_core::config::HostKey;
use forgejo_core::error::{Error, Resource, Result};
use forgejo_core::http::Request;
use forgejo_core::types::ids::{
    AttachmentId, CommentId, IssueIndex, LabelId, MilestoneId, ReleaseId,
};
use forgejo_core::types::{HexColor, RepoSlug, Timestamp};
use forgejo_model::{Comment, Issue, Label, Milestone, Release};
use serde::Serialize;
use serde_json::Value;

use crate::args::OpenClosed;
use crate::cmd::support::resolve::LabelScope;
use crate::cmd::support::{self, machine::Triad};
use crate::global::GlobalOpts;
use crate::output::template::funcs::timeago_between;
use crate::output::{self, Dest, Selection, Table, Term, project};
use crate::runtime::Runtime;

// ------------------------------------------------------------------------------- output

/// Where a command's primary output goes.
///
/// `Buffer` exists so that a snapshot test can assert on what a command *wrote* rather than on
/// what it returned. Without it every rendering test would need a subprocess, and subprocess
/// tests cannot inject a `FakeTransport`.
#[derive(Clone)]
enum Target {
    Dest(Dest),
    #[cfg(test)]
    Buffer(Arc<Mutex<Vec<u8>>>),
}

#[cfg(test)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("output buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The `--json` / `--jq` / `--template` triad, resolved once, plus the destination.
pub struct Out {
    triad: Triad,
    target: Target,
}

impl Out {
    /// Resolve the output flags against a resource's generated field table.
    ///
    /// `Ok(None)` means bare `--json` already printed the field list and the command is done —
    /// on **stdout**, with exit **0**, which is `fjo`'s deliberate divergence from `gh`.
    pub fn prepare(globals: &GlobalOpts, table: &'static [GenSpec]) -> Result<Option<Self>> {
        let specs = support::fields::for_table(table);
        let fields = match globals.json.as_deref() {
            None => None,
            Some(raw) => match project::resolve(raw, &specs)? {
                Selection::Discover => {
                    support::fields::print_list(&specs)?;
                    return Ok(None);
                }
                Selection::Fields(f) => Some(f),
            },
        };
        Ok(Some(Self {
            triad: Triad::compile(globals, fields)?,
            target: Target::Dest(output::dest_for(globals.output.as_deref())),
        }))
    }

    /// An `Out` that renders into `buf`. Tests only; `prepare` is the real entry point.
    #[cfg(test)]
    pub fn to_buffer(
        globals: &GlobalOpts,
        table: &'static [GenSpec],
        buf: &Arc<Mutex<Vec<u8>>>,
    ) -> Self {
        let mut out = Self::prepare(globals, table)
            .expect("test output flags parse")
            .expect("test does not use bare --json");
        out.target = Target::Buffer(Arc::clone(buf));
        out
    }

    /// True when the user asked for machine-readable output, so the human renderer must not run.
    pub fn is_machine(&self) -> bool {
        self.triad.is_explicit()
    }

    fn writer(&self) -> Result<Box<dyn Write + '_>> {
        Ok(match &self.target {
            Target::Dest(d) => output::open_dest(d)?,
            #[cfg(test)]
            Target::Buffer(b) => Box::new(SharedBuf(Arc::clone(b))),
        })
    }

    /// Render a value through `--json`/`--jq`/`--template`.
    pub fn machine(&self, value: Value, term: &Term) -> Result<()> {
        let mut w = self.writer()?;
        self.triad.render(value, term, &mut w)
    }

    /// Render a table (padded on a terminal, TSV when piped).
    pub fn table(&self, table: &Table) -> Result<()> {
        let mut w = self.writer()?;
        table.render(&mut w)?;
        w.flush()?;
        Ok(())
    }

    /// Render pre-formatted human text — a detail view, a created object's URL.
    pub fn text(&self, text: &str) -> Result<()> {
        let mut w = self.writer()?;
        w.write_all(text.as_bytes())?;
        w.flush()?;
        Ok(())
    }
}

/// Everything a porcelain command in these four groups needs.
pub struct Cx {
    pub api: Api,
    pub term: Term,
    pub out: Out,
    /// The instance's web root, for `-w/--web` and for `html_url` fallbacks.
    pub web: String,
    /// The instance, as `hosts.toml` names it.
    pub host: HostKey,
    repo: Option<RepoSlug>,
    prompt: bool,
    /// Resolved — `git config core.editor` and all — only when an editor is opened.
    editor: support::editor::EditorChoice,
    /// For that `core.editor` read: `--cwd`'s checkout, or the current directory's.
    git: Box<dyn forgejo_core::context::GitCtx>,
    browser: Option<String>,
    debug: bool,
}

impl Cx {
    /// For a command that needs a repository. Resolution happens here, once.
    pub fn in_repo(rt: &Runtime, globals: &GlobalOpts, out: Out) -> Result<Self> {
        let slug = rt.repo(globals)?.slug.clone();
        Ok(Self { repo: Some(slug), ..Self::global(rt, globals, out) })
    }

    /// For a command that works without one — `fjo label list --org acme`.
    pub fn global(rt: &Runtime, _globals: &GlobalOpts, out: Out) -> Self {
        let env = &crate::env::PROCESS;
        let host = Some(rt.host().as_str());
        Self {
            api: Api::new(rt.client().clone()),
            term: *rt.term(),
            out,
            web: rt.client().web_base().to_owned(),
            host: rt.host().key().clone(),
            repo: None,
            // The one gate, so --no-input, --dry-run and FJO_PROMPT_DISABLED hold here too.
            prompt: support::can_prompt(rt),
            editor: support::editor::EditorChoice::of(rt),
            git: rt.git_here(),
            browser: rt.config().resolved_browser(host, env),
            debug: rt.is_debug(),
        }
    }

    /// A context wired to a fake transport, for unit tests.
    #[cfg(test)]
    pub fn for_test(api: Api, slug: Option<RepoSlug>, term: Term, out: Out) -> Self {
        Self {
            web: "https://git.example.org".to_owned(),
            host: HostKey::parse("git.example.org").expect("a host"),
            api,
            term,
            out,
            repo: slug,
            prompt: false,
            editor: support::editor::EditorChoice::fixed("true"),
            git: Box::new(forgejo_core::context::git::FakeGit::not_a_repo()),
            browser: None,
            debug: false,
        }
    }

    pub fn repo(&self) -> Result<&RepoSlug> {
        self.repo.as_ref().ok_or_else(|| {
            support::usage(
                "this command needs a repository; pass -R owner/name or run inside a clone",
            )
        })
    }

    pub fn owner(&self) -> Result<&str> {
        Ok(self.repo()?.owner.as_str())
    }

    pub fn name(&self) -> Result<&str> {
        Ok(self.repo()?.name.as_str())
    }

    /// Whether an interactive prompt is allowed: **both** streams are terminals, and prompting
    /// has not been switched off. Stdout matters as much as stdin — a prompt written into a
    /// pipe is invisible, and the command then looks hung.
    pub fn can_prompt(&self) -> bool {
        self.prompt
    }

    pub fn trace(&self, message: &str) {
        if self.debug {
            support::warn(&format!("debug: {message}"));
        }
    }

    /// Open a URL in the configured browser, detached, or print it when stdout is not a
    /// terminal — [`support::open_url`], the one way every `--web` does it.
    pub fn browse(&self, url: &str) -> Result<()> {
        support::open_url(&self.term, self.browser.clone(), url)
    }

    /// The editor on a temporary `.md` file, returning what came back.
    pub fn edit_text(&self, initial: &str) -> Result<String> {
        support::interact::edit_text(&self.editor.resolve(self.git.as_ref())?, initial, "md")
    }

    /// A destructive action's confirmation. `--yes` skips it; a non-terminal requires it.
    pub fn confirm(&self, what: &str, yes: bool) -> Result<()> {
        support::confirm_action(self.can_prompt(), yes, what)
    }

    /// Ask for one line of text, which `flag` supplies otherwise. Callers must check
    /// [`Cx::can_prompt`] first.
    pub fn ask(&self, flag: &str, message: &str) -> Result<String> {
        support::interact::ask(support::interact::Needed::Flag(flag), message, None)
    }
}

/// Where a title and a body came from on the command line.
///
/// Held as one struct so that the precedence rules — and the "first line is the title" rule —
/// live in one place instead of being re-derived by `issue create`, `issue comment` and
/// `release create`.
#[derive(Debug, Default, Clone)]
pub struct BodyFlags<'a> {
    pub body: Option<&'a str>,
    pub body_file: Option<&'a str>,
    pub editor: bool,
}

impl BodyFlags<'_> {
    /// The body as written on the command line, with no editor involved.
    ///
    /// `-F -` reads stdin, which is why this takes the reader: a test must not need a real one.
    pub fn read(&self, stdin: &mut dyn io::Read) -> Result<Option<String>> {
        match (self.body, self.body_file) {
            (Some(_), Some(_)) => Err(support::usage(
                "-b/--body and -F/--body-file both set the body; use one of them",
            )),
            (Some(b), None) => Ok(Some(b.to_owned())),
            (None, Some("-")) => {
                let mut buf = String::new();
                stdin.read_to_string(&mut buf)?;
                Ok(Some(buf))
            }
            (None, Some(path)) => Ok(Some(
                std::fs::read_to_string(path)
                    .map_err(|e| support::usage(format!("-F/--body-file {path}: {e}")))?,
            )),
            (None, None) => Ok(None),
        }
    }
}

/// `3 minutes ago`, `2 days ago`, `—` for an unset timestamp.
///
/// The doc comment this replaces said a second implementation "would disagree in the first
/// week", and it did. The hand-rolled buckets here said `about 3 minutes ago` where the
/// documented helper says `3 minutes ago`, `just now` where it says `less than a minute ago`,
/// and had no future case at all — so a Forgejo whose clock ran a minute ahead of the client's
/// rendered as `just now` in a column and `in 1 minute` under
/// `--template '{{timeago .updated_at}}'`, for the same field of the same response.
///
/// [`timeago_between`] is the one implementation, so this delegates to it rather than matching
/// its vocabulary by hand — matching by hand is what failed. Only the unset case stays local:
/// the template helper renders an absent timestamp as the empty string, which is right in a
/// template and wrong in a table, where a blank cell is indistinguishable from a missing column.
pub fn timeago(ts: Option<Timestamp>) -> String {
    match ts.filter(|t| !t.is_unset()) {
        Some(t) => timeago_between(jiff::Timestamp::now(), t.as_jiff()),
        None => "—".to_owned(),
    }
}

/// `2026-09-12` for a date-only column, `—` when unset.
pub fn date(ts: Option<Timestamp>) -> String {
    match ts.filter(|t| !t.is_unset()) {
        Some(t) => t.as_jiff().to_zoned(jiff::tz::TimeZone::UTC).strftime("%Y-%m-%d").to_string(),
        None => "—".to_owned(),
    }
}

/// A label's name, painted in the label's own colour on a colour terminal.
///
/// Forgejo stores the colour as `RRGGBB` or `RGB` (sometimes with a leading `#`); anything else,
/// such as a name, leaves the label plain rather than failing. It is applied as a
/// **foreground** colour: as a background it would be unreadable against half the themes in
/// use, since Forgejo does not record whether the label was designed for a light or dark one.
pub fn label_chip(term: &Term, label: &Label) -> String {
    match (term.color, label.color.parse::<HexColor>()) {
        (true, Ok(color)) => {
            let (r, g, b) = color.rgb();
            let style = anstyle::Style::new()
                .fg_color(Some(anstyle::Color::Rgb(anstyle::RgbColor(r, g, b))));
            output::color::paint(term, style, &label.name)
        }
        _ => label.name.clone(),
    }
}

/// A very small markdown renderer for terminal detail views.
///
/// No markdown crate: adding a dependency is out of scope for this change, and the useful
/// subset is small. Headings become bold, list bullets become `•`, fenced code is indented and
/// dimmed, and inline emphasis markers are dropped. Everything else is passed through
/// verbatim, because mangling text nobody asked to be reformatted is worse than leaving a `*`
/// on screen. When output is not a terminal the text is returned unchanged — a piped body must
/// stay byte-identical to what the server holds.
pub fn markdown(term: &Term, text: &str) -> String {
    if !term.tty {
        return text.to_owned();
    }
    let bold = anstyle::Style::new().bold();
    let dim = anstyle::Style::new().dimmed();
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push_str(&output::color::paint(term, dim, &format!("    {trimmed}")));
        } else if let Some(rest) = trimmed.trim_start().strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            out.push_str(&output::color::paint(term, bold, heading));
        } else if let Some(rest) = bullet(trimmed) {
            out.push_str(&format!("  • {}", inline(rest)));
        } else {
            out.push_str(&inline(trimmed));
        }
        out.push('\n');
    }
    out
}

fn bullet(line: &str) -> Option<&str> {
    let t = line.trim_start();
    ["- ", "* ", "+ "].iter().find_map(|m| t.strip_prefix(m))
}

/// Drop **paired** `**` and `__` emphasis markers. Single `*`/`_` are left alone, and so are
/// backticks: in a terminal a backtick is the only signal that `--json` is a literal rather
/// than prose, and unlike emphasis, removing it destroys the one thing the span was carrying.
///
/// # Why the pairing test
///
/// This used to replace unconditionally, which ate any line with an ODD number of markers:
///
/// | input | was | is |
/// | --- | --- | --- |
/// | `capacity is 2 ** 10 bytes` | `capacity is 2  10 bytes` | unchanged |
/// | `**********` (a rule line) | (empty line) | unchanged |
/// | `the separator is ***` | `the separator is *` | unchanged |
/// | `GLOB is a__b` | `GLOB is ab` | unchanged |
///
/// The first turns a true statement false, and the second silently deletes a line that was
/// carrying meaning. Both reach `fjo issue view` and `fjo release view`, on a TTY only.
///
/// The rule is `cmd/repo/view.rs::inline`'s, arrived at independently there and correct; this
/// copy had drifted. It is a heuristic, not a parser, and it is still wrong for an even number
/// of markers that were never emphasis — `if __name__ == "__main__":` renders as
/// `if name == "main":` here and in `repo`'s copy alike. A real fix is a markdown parser, which
/// is a larger decision than either renderer should make on its own.
fn inline(line: &str) -> String {
    let mut out = line.to_owned();
    for marker in ["**", "__"] {
        let n = out.matches(marker).count();
        if n >= 2 && n.is_multiple_of(2) {
            out = out.replace(marker, "");
        }
    }
    out
}

// ------------------------------------------------------------------ sparse patch bodies

/// A partial `PATCH /repos/{o}/{r}/issues/{index}` body. See the module docs for why this is
/// not `forgejo_model::EditIssueOption`.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct IssuePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    /// Forgejo replaces the whole set, so a caller that means "add one" must read first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_date: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unset_due_date: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
}

impl IssuePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH /repos/{o}/{r}/milestones/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct MilestonePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_on: Option<Timestamp>,
}

impl MilestonePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH` body for a repository or organization label.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LabelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_archived: Option<bool>,
}

impl LabelPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH /repos/{o}/{r}/releases/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct ReleasePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commitish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prerelease: Option<bool>,
}

impl ReleasePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

// ------------------------------------------------------------------ newtyped API wrappers
//
// The generated client takes `index: i64` and `id: i64`. Everything above these functions
// speaks in newtypes, so `IssueIndex` and `CommentId` cannot be swapped by accident. `.get()`
// appears once per operation, here, where the surrounding line names the route it builds.

pub async fn get_issue(cx: &Cx, index: IssueIndex) -> Result<Issue> {
    // GET /repos/{owner}/{repo}/issues/{index} — the number users type as `#42`.
    cx.api.issue().get_issue(cx.owner()?, cx.name()?, index.get()).await
}

pub async fn patch_issue(cx: &Cx, index: IssueIndex, patch: &IssuePatch) -> Result<Issue> {
    let path = format!(
        "/repos/{}/{}/issues/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        index
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// `POST /repos/{owner}/{repo}/issues/{index}/labels` with label **ids**.
///
/// The generated `IssueLabelsOption` carries names only, and a name lets the server choose
/// between a repository label and an organization label of that name; an id is the label meant.
pub async fn add_labels(cx: &Cx, index: IssueIndex, ids: &[LabelId]) -> Result<Vec<Label>> {
    let path = format!(
        "/repos/{}/{}/issues/{}/labels",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        index
    );
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let body = serde_json::json!({ "labels": ids });
    cx.api.client().json(Request::post(path).json_body(&body)?).await
}

/// Take `label` off the issue or pull request that carries `attached`.
///
/// Forgejo's `DELETE …/labels/{identifier}` reads the identifier as a repository label's name,
/// then an organization label's name, and only then as a repository label's id. So the name is
/// what is sent: the id of `bug` may be the name of another label. The id is for a repository's
/// label whose name another attached one shares, which the name does not tell apart, and only
/// while no attached label is named that number.
///
/// The name of a label may also be another one's that is not attached, which only the issue shows
/// afterwards: see [`detach_label_by_id`]. `.` and `..` can be no part of a path, so a label
/// called that goes there directly.
pub async fn detach_label(
    cx: &Cx,
    index: IssueIndex,
    label: &Label,
    attached: &[Label],
) -> Result<()> {
    if forgejo_core::http::encode::seg(&label.name).is_err()
        && detach_label_by_id(cx, index, label).await?
    {
        return Ok(());
    }
    let id = label.id.to_string();
    let shared = attached
        .iter()
        .any(|l| l.id != label.id && forgejo_core::types::same_name_ci(&l.name, &label.name));
    let by_id = shared
        && !is_an_organizations(label)
        && !attached.iter().any(|l| forgejo_core::types::same_name_ci(&l.name, &id));
    let identifier = if by_id { id } else { label.name.clone() };
    let body = forgejo_model::DeleteLabelsOption::default();
    cx.api.issue().remove_label(cx.owner()?, cx.name()?, index.get(), &identifier, &body).await
}

/// Take `label` off by its id, or answer `false`, having sent nothing, when Forgejo would not read
/// it as one: it looks an organization's label up by name alone, and takes a number for the name
/// of any label called that before it takes it for an id.
pub async fn detach_label_by_id(cx: &Cx, index: IssueIndex, label: &Label) -> Result<bool> {
    let id = label.id.to_string();
    if is_an_organizations(label)
        || !support::resolve::no_label_is_named(&cx.api, cx.repo()?, &id).await?
    {
        return Ok(false);
    }
    let body = forgejo_model::DeleteLabelsOption::default();
    cx.api.issue().remove_label(cx.owner()?, cx.name()?, index.get(), &id, &body).await?;
    Ok(true)
}

/// Whether a label is an organization's rather than the repository's, by the route it is at.
fn is_an_organizations(label: &Label) -> bool {
    label.url.contains("/api/v1/orgs/")
}

/// A label [`detach_label`] was asked to take off and the issue still carries: Forgejo took the
/// identifier for another label, and answers a removal of one that is not attached with success.
pub fn still_attached(cx: &Cx, index: IssueIndex, label: &Label) -> Error {
    support::usage(format!(
        "label {:?} is still attached to #{index}: another label of {} has that name or number, \
         and Forgejo resolves a removal to it. Rename one of the two, or remove the label in a \
         browser",
        label.name,
        cx.repo().map_or_else(|_| "this repository".to_owned(), ToString::to_string),
    ))
}

pub async fn patch_milestone(
    cx: &Cx,
    id: MilestoneId,
    patch: &MilestonePatch,
) -> Result<Milestone> {
    let path = format!(
        "/repos/{}/{}/milestones/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        id
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

pub async fn patch_release(cx: &Cx, id: ReleaseId, patch: &ReleasePatch) -> Result<Release> {
    let path = format!(
        "/repos/{}/{}/releases/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        id
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// `PATCH /repos/{o}/{r}/labels/{id}` or `PATCH /orgs/{org}/labels/{id}`, of `label`.
///
/// `is_archived` is always sent, as it is when `patch` leaves it alone: Forgejo reads a patch
/// without it as one that takes the label out of the archive, whatever else it changes.
pub async fn patch_label(
    cx: &Cx,
    scope: &LabelScope,
    label: &Label,
    patch: &LabelPatch,
) -> Result<Label> {
    let id = label.id;
    let patch = &LabelPatch {
        is_archived: Some(patch.is_archived.unwrap_or(label.is_archived)),
        ..patch.clone()
    };
    let path = match scope {
        LabelScope::Org(org) => {
            format!("/orgs/{}/labels/{}", forgejo_core::http::encode::seg(org)?, id)
        }
        LabelScope::Repo(slug) => format!(
            "/repos/{}/{}/labels/{}",
            forgejo_core::http::encode::seg(&slug.owner)?,
            forgejo_core::http::encode::seg(&slug.name)?,
            id
        ),
    };
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// A release by tag, with a message that says which tag when there is none.
pub async fn release_by_tag(cx: &Cx, tag: &str) -> Result<Release> {
    cx.api
        .repo()
        .get_release_by_tag(cx.owner()?, cx.name()?, tag)
        .await
        .map_err(|e| e.retarget_not_found(Resource::Release, tag, cx.repo().ok()))
}

/// An asset of a release, by name.
pub fn asset_by_name<'a>(
    release: &'a Release,
    name: &str,
) -> Option<&'a forgejo_model::Attachment> {
    release.assets.iter().find(|a| a.name == name)
}

pub fn attachment_id(asset: &forgejo_model::Attachment) -> AttachmentId {
    asset.id
}

pub fn comment_id(comment: &Comment) -> CommentId {
    comment.id
}

#[cfg(test)]
mod tests {

    /// Found by diffing this against `cmd/repo/view.rs::inline` on the same inputs, after the
    /// two were noticed to disagree. Every row here was wrong before the pairing test.
    #[test]
    fn an_odd_run_of_markers_is_not_emphasis_and_must_survive() {
        for line in [
            "capacity is 2 ** 10 bytes",
            "the separator is ***",
            "**********",
            "**Note: this is unclosed",
            "GLOB is a__b",
        ] {
            assert_eq!(inline(line), line, "an odd run of markers was eaten: {line:?}");
        }
    }

    /// The pairing test must not stop it doing its job.
    #[test]
    fn paired_emphasis_is_still_dropped_and_backticks_are_still_kept() {
        assert_eq!(inline("a **bold** word"), "a bold word");
        assert_eq!(inline("an __underlined__ word"), "an underlined word");
        // A backtick is the only mark that survives, deliberately: without it `--json` reads
        // as prose rather than as something to type.
        assert_eq!(inline("pass `--json` to it"), "pass `--json` to it");
        // Single markers were never touched, despite what the old doc comment claimed.
        assert_eq!(inline("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(inline("snake_case_name"), "snake_case_name");
    }
    use super::*;

    /// Bug this prevents: `issue view --web | cat` (and release's) starting a browser and
    /// blocking until it exits, instead of printing the URL like every other `--web`. The
    /// configured browser here is `false`, which fails if it is ever started.
    #[test]
    fn web_in_a_pipe_prints_the_url_instead_of_starting_a_browser() {
        let api =
            crate::cmd::support::testing::api(Arc::new(crate::cmd::support::testing::transport()));
        let out = Out::to_buffer(
            &GlobalOpts::default(),
            forgejo_client::fields::FIELDS_ISSUE,
            &Arc::new(Mutex::new(Vec::new())),
        );
        let mut cx = Cx::for_test(api, None, Term::piped(), out);
        cx.browser = Some("false".to_owned());
        cx.browse("https://git.example.org/o/r/issues/1").expect("printed, not opened");
    }

    /// Bug this prevents: a sparse patch that serialises its unset fields. `{"state":""}` on
    /// `PATCH /issues/{index}` **reopens a closed issue**, and `{"body":""}` erases the body.
    #[test]
    fn a_patch_body_contains_only_the_fields_that_were_set() {
        let patch = IssuePatch { title: Some("new".to_owned()), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"title":"new"}"#);

        let close = IssuePatch { state: Some(OpenClosed::Closed), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&close).unwrap(), r#"{"state":"closed"}"#);

        // The same property for the other three resources, because the failure mode differs:
        // a release's `draft: false` publishes it.
        assert_eq!(
            serde_json::to_string(&ReleasePatch {
                body: Some("notes".to_owned()),
                ..ReleasePatch::default()
            })
            .unwrap(),
            r#"{"body":"notes"}"#
        );
        assert_eq!(
            serde_json::to_string(&LabelPatch {
                color: Some("e11d21".to_owned()),
                ..LabelPatch::default()
            })
            .unwrap(),
            r#"{"color":"e11d21"}"#
        );
        assert_eq!(
            serde_json::to_string(&MilestonePatch {
                state: Some(OpenClosed::Closed),
                ..MilestonePatch::default()
            })
            .unwrap(),
            r#"{"state":"closed"}"#
        );
    }

    /// The hazard this module was written around, now fixed in the emitter: an unset
    /// request-body field is omitted rather than sent as its zero value, so a default
    /// `EditIssueOption` is an empty JSON object and not an instruction to clear the body,
    /// unset the milestone, unassign everybody and reopen the issue.
    ///
    /// Kept as a regression test. The patch structs above stay for now because they are also
    /// how this module distinguishes "clear this field" from "leave it alone".
    #[test]
    fn the_generated_edit_option_sends_nothing_it_was_not_given() {
        let sent = serde_json::to_string(&forgejo_model::EditIssueOption::default()).unwrap();
        assert_eq!(sent, "{}", "an unset request-body field must not reach the wire");

        let one = serde_json::to_string(&forgejo_model::EditIssueOption {
            state: Some("closed".to_owned()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(one, r#"{"state":"closed"}"#);
    }

    #[test]
    fn a_body_file_of_dash_reads_stdin() {
        let flags = BodyFlags { body_file: Some("-"), ..BodyFlags::default() };
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(flags.read(&mut stdin).unwrap().as_deref(), Some("from a pipe"));
    }

    #[test]
    fn body_and_body_file_together_are_a_usage_error() {
        let flags = BodyFlags { body: Some("x"), body_file: Some("y"), editor: false };
        let e = flags.read(&mut io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }

    /// Bug this prevents: a label created with a three-digit colour (`-c f00`, which Forgejo
    /// accepts) printed uncoloured, because only six digits were read.
    #[test]
    fn label_chips_are_painted_in_three_or_six_digit_colours_and_never_panic() {
        let term = Term { color: true, ..Term::tty(80) };
        let chip = |color: &str| {
            let label = Label { name: "bug".into(), color: color.into(), ..Label::default() };
            label_chip(&term, &label)
        };
        assert_eq!(chip("#e11d21"), "\x1b[38;2;225;29;33mbug\x1b[0m");
        assert_eq!(chip("e11d21"), chip("#e11d21"));
        assert_eq!(chip("f00"), "\x1b[38;2;255;0;0mbug\x1b[0m");
        assert_eq!(chip("red"), "bug");
        assert_eq!(chip(""), "bug");
        assert_eq!(chip("#12345"), "bug");
    }

    /// A piped body must be byte-identical to what the server holds: a script doing
    /// `fjo issue view 1 --json body --jq .body > file` and one doing `fjo issue view 1`
    /// should not disagree about the text.
    #[test]
    fn markdown_is_untouched_when_output_is_not_a_terminal() {
        let src = "# Title\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n";
        assert_eq!(markdown(&Term::piped(), src), src);
        let rendered = markdown(&Term::tty(80), src);
        assert!(rendered.contains("Title"), "{rendered}");
        assert!(rendered.contains("• one"), "{rendered}");
        assert!(!rendered.contains("```"), "{rendered}");
    }

    #[test]
    fn timeago_and_date_report_an_unset_timestamp_as_a_dash() {
        assert_eq!(timeago(None), "—");
        assert_eq!(timeago(Some(Timestamp::default())), "—");
        assert_eq!(date(None), "—");
    }

    /// Bug this prevents: a column and `--template '{{timeago .updated_at}}'` printing
    /// different words for the same field of the same response.
    ///
    /// This file used to carry its own buckets, and they drifted exactly as the doc comment
    /// predicted: `about 3 minutes ago` against `3 minutes ago`, `just now` against `less than
    /// a minute ago`, and no future case at all, so a server clock a minute ahead rendered as
    /// `just now` here and `in 1 minute` there. The two agreed only on the hour buckets — which
    /// is the single range the `issue` snapshots happen to exercise, which is why nothing caught
    /// it. The offsets below are chosen to sit in the ranges those snapshots do not reach.
    #[test]
    fn the_column_and_the_template_helper_render_the_same_words() {
        for offset_secs in [0_i64, 30, 60, 180, 2_700, 5_400, 90_000, 3_000_000, -60, -3_600] {
            let then = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(offset_secs);
            let column = timeago(Some(Timestamp::from_jiff(then)));
            let template = crate::output::template::funcs::timeago(&then.to_string());
            assert_eq!(column, template, "offset {offset_secs}s");
        }
    }
}
