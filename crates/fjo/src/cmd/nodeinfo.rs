//! `fjo nodeinfo` — what kind of instance this is, **before you log in**.
//!
//! # The gap this fills
//!
//! Every other command in `fjo` assumes a configured host and a token. This one assumes neither,
//! because the question it answers comes *first*: someone has a URL and wants to know whether it
//! is Forgejo, which version, whether they can even register, and what the API will let them ask
//! for. All of that is public — `/nodeinfo` is the NodeInfo 2.1 discovery document the fediverse
//! standardised, and `/settings/api` is unauthenticated on a default instance.
//!
//! `tea` has the inverse of this problem: it probes the version on *every* command, gets it wrong
//! against a Forgejo that is not the Gitea it expects, and ships `--no-version-check` to switch the
//! probe off. Making the probe an explicit command instead means nothing else has to do it.
//!
//! # Why it can bypass [`crate::runtime::Runtime`]
//!
//! `Runtime::new` resolves a host out of `hosts.toml`, and `Hosts::adopt_env_host` only adopts a
//! `--host` that has *no* entry when a token is also in the environment — which is right for every
//! other command, and exactly wrong for this one. So when host resolution fails and `--host` was
//! given, this command builds a bare unauthenticated [`Client`] against that URL. That is what
//! makes
//!
//! ```text
//! fjo --host codeberg.org nodeinfo
//! ```
//!
//! work on a machine with no configuration at all, which is the whole point.
//!
//! # Why `/settings/api` failing is not fatal
//!
//! An instance can require authentication for `/settings/api`, or sit behind a proxy that blocks
//! it. The NodeInfo half still answers "is this Forgejo and which version", which is most of the
//! value, so a failure there is a note on stderr rather than a non-zero exit.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::config::{HostEntry, Hosts};
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Auth, Client};
use forgejo_model::{GeneralApiSettings, NodeInfo};

use crate::cmd::support::render::dash;
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};

const NODE_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_NODE_INFO);
const SETTINGS_FIELDS: FieldTable =
    FieldTable::Model(forgejo_client::fields::FIELDS_GENERAL_API_SETTINGS);

const LONG_ABOUT: &str = "\
Show server software, version, registration status, and API limits.

No authentication is required. Use --host to query an unconfigured server.
`nodeinfo` combines /nodeinfo and /settings/api; `nodeinfo limits` shows API limits,
including max_response_items (the maximum page size).

JSON fields follow each endpoint: NodeInfo uses camelCase; API settings use snake_case.

  fjo nodeinfo
  fjo nodeinfo --json software --jq .software.version
  fjo nodeinfo limits
  fjo --host codeberg.org nodeinfo";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Only the API limits, from /settings/api
    Limits,
}

impl Args {
    fn fields(&self) -> FieldTable {
        match self.command {
            Some(Cmd::Limits) => SETTINGS_FIELDS,
            None => NODE_FIELDS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Also compiles `--jq`, so `fjo nodeinfo --jq '.bad['` is reported as the typo it is before
    // a round trip to a server that was never at fault.
    let Prepared::Ready(emit) = Emit::prepare(globals, args.fields())? else {
        return Ok(());
    };
    crate::runtime::block_on(async move {
        let (client, term, host) = connect(globals)?;
        let api = Api::new(client);
        let mut emit = emit.bind(&term);
        match args.command {
            Some(Cmd::Limits) => limits(&api, &mut emit).await,
            None => match overview(&api, &mut emit, &host).await {
                Err(e) if e.is_not_found() => Err(no_nodeinfo(&api, e, &host).await),
                done => done,
            },
        }
    })
}

/// A client, a terminal, and the host's label — without insisting on a configured host.
///
/// Prefers the full [`crate::runtime::Runtime`], so a configured host keeps its retry policy, its
/// `hosts.toml` URL (including a subpath install), and any token that happens to be present — a
/// token is not *needed* here, but an instance with `REQUIRE_SIGNIN_VIEW` will refuse without one,
/// and silently dropping a credential the user has would break that case.
///
/// Falls back to a bare unauthenticated client when resolution failed *and* `--host` named
/// something, which is the fresh-install case this command exists for.
fn connect(globals: &GlobalOpts) -> Result<(Client, Term, String)> {
    match crate::runtime::Runtime::new(globals) {
        Ok(rt) => {
            let host = rt.host().to_string();
            Ok((rt.client().clone(), *rt.term(), host))
        }
        Err(e) => {
            let unconfigured = matches!(
                &*e.kind,
                ErrorKind::NoHostConfigured
                    | ErrorKind::UnknownHost { .. }
                    | ErrorKind::JobTokenElsewhere { .. }
            );
            let Some(given) = globals.host.as_deref().filter(|_| unconfigured) else {
                return Err(e);
            };
            // `HostEntry::from_input` owns the "did they mean http or https" decision, and it has
            // a test table behind it. Re-deriving the scheme here would be a second, worse copy.
            let entry = HostEntry::from_input(given)?;
            crate::runtime::spell_host(&entry);
            crate::session::ran_against(&entry.name);
            let config = crate::cmd::auth::common::Setup::load_config()?;
            let conn = crate::runtime::connection(globals, &config, None)?;
            // With no credential to keep from anyone, the hosts fjo knows do not matter.
            let client = crate::runtime::client_builder(
                &Hosts::empty_at(std::path::Path::new("")),
                &entry.url,
                Auth::None,
                &conn,
            )
            .build()?;
            Ok((client, Term::detect(), entry.name.to_string()))
        }
    }
}

// ---------------------------------------------------------------------------------- overview

async fn overview(api: &Api, emit: &mut Emit, host: &str) -> Result<()> {
    // The machine view is decided *before* any request, so it still costs exactly one: the
    // `/settings/api` half exists to fill in the human table, and `--json`/`--jq` select out of
    // the NodeInfo document alone.
    if emit.machine() {
        let info = api.misc().get_node_info().await.map_err(explain)?;
        return emit.json(&info);
    }

    // Two independent documents, so two overlapped reads rather than two round trips in a row.
    //
    // `join!`, emphatically not `try_join!`: `/settings/api` is *allowed* to fail here — see the
    // module docs and `capabilities.rs`'s "both endpoints are optional" rule — and `try_join!`
    // would abandon the NodeInfo half the moment a guarded instance answered 401, turning the note
    // below into a non-zero exit. Unwrapping in a fixed order afterwards also keeps `/nodeinfo`'s
    // error the one the user sees, whichever request happened to finish first.
    //
    // One difference to know about: sequentially, a `/nodeinfo` that failed meant `/settings/api`
    // was never asked for. Both now go out, so a wrong URL costs one extra request before the same
    // error is reported.
    //
    // `misc`/`settings` are hoisted into `let`s because each borrows `api` and the future outlives
    // the temporary an inline call would produce.
    let (misc, settings_api) = (api.misc(), api.settings());
    let (info, settings) =
        futures::join!(misc.get_node_info(), settings_api.get_general_api_settings());
    let info = info.map_err(explain)?;

    // Best-effort: the NodeInfo half already answers "is this Forgejo", so an instance that guards
    // `/settings/api` still gets a useful answer.
    let settings = match settings {
        Ok(s) => Some(s),
        Err(e) => {
            emit.done(&format!(
                "note: {host} did not answer /settings/api ({}), so the API limits below are \
                     unknown. Some instances require a token for it.",
                headline(&e)
            ));
            None
        }
    };
    let text = render_overview(emit.term(), host, &info, settings.as_ref());
    emit.text(&text)
}

/// The overview: what the instance is, what it allows, and the limits it enforces.
///
/// Two documents in one view, which is the orchestration that earns this a porcelain command:
/// `/nodeinfo` answers "is this Forgejo and which version" and `/settings/api` answers "what will
/// it let me ask for", and nobody wants those separately.
pub(crate) fn render_overview(
    term: &Term,
    host: &str,
    info: &NodeInfo,
    settings: Option<&GeneralApiSettings>,
) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail.
    use std::fmt::Write as _;
    let software = info.software.as_ref();
    let name = software.map(|s| s.name.as_str()).unwrap_or("");
    let version = software.map(|s| s.version.as_str()).unwrap_or("");
    let mut o = String::new();

    if !term.tty {
        // One TAB-separated line: `software<TAB>version<TAB>registrations<TAB>max_response_items`.
        // Four fields chosen so `fjo nodeinfo | cut -f2` is the version check a script wants.
        let _ = writeln!(
            o,
            "{}\t{}\t{}\t{}",
            name,
            version,
            if info.open_registrations { "open" } else { "closed" },
            settings.map(|s| s.max_response_items.to_string()).unwrap_or_default()
        );
        return o;
    }

    let _ = writeln!(o, "{host}");
    let _ = writeln!(o);
    let _ = writeln!(o, "software      {}", dash(&describe_software(name, version)));
    if let Some(s) = software
        && !s.homepage.is_empty()
    {
        let _ = writeln!(o, "homepage      {}", s.homepage);
    }
    let _ = writeln!(
        o,
        "registration  {}",
        if info.open_registrations {
            "open (anyone can sign up)"
        } else {
            "closed (admin creates accounts)"
        }
    );
    if !info.protocols.is_empty() {
        let _ = writeln!(o, "protocols     {}", info.protocols.join(", "));
    }
    if let Some(u) = &info.usage {
        let users = u.users.as_ref();
        let _ = writeln!(
            o,
            "users         {} total, {} active this month",
            users.map(|x| x.total).unwrap_or(0),
            users.map(|x| x.active_month).unwrap_or(0)
        );
        let _ = writeln!(o, "content       {} posts, {} comments", u.local_posts, u.local_comments);
    }
    let _ = writeln!(o, "nodeinfo      schema {}", dash(&info.version));

    let _ = writeln!(o);
    match settings {
        Some(s) => {
            let _ = writeln!(o, "api limits");
            // `max_response_items` first and explained, because it is the one that silently
            // truncates a paginated walk — the failure `forgejo_core::http::paginate` exists to
            // survive, and the reason most "my loop stopped after 50" reports happen.
            let _ = writeln!(
                o,
                "  max_response_items          {}  every `limit` is clamped to this, silently",
                s.max_response_items
            );
            let _ = writeln!(
                o,
                "  default_paging_num          {}  page size when none is asked for",
                s.default_paging_num
            );
            let _ = writeln!(
                o,
                "  default_git_trees_per_page  {}  entries per page of a git tree",
                s.default_git_trees_per_page
            );
            let _ = writeln!(
                o,
                "  default_max_blob_size       {}  above this, file contents are omitted",
                crate::args::bytes::human(s.default_max_blob_size)
            );
        }
        None => {
            let _ = writeln!(o, "api limits    unknown");
        }
    }

    if let Some(note) = flavour_note(name) {
        let _ = writeln!(o);
        let _ = writeln!(o, "{note}");
    }
    o
}

// ------------------------------------------------------------------------------------ limits

async fn limits(api: &Api, emit: &mut Emit) -> Result<()> {
    let settings = api.settings().get_general_api_settings().await;
    let settings = settings.map_err(|e| {
        if e.is_not_found() { not_an_instance(e, "no /api/v1/settings/api") } else { explain(e) }
    })?;
    emit.one(&settings, |t| fill_limits(t, &settings))
}

/// The `limits` table, with a column saying what each number does to a request.
pub(crate) fn fill_limits(t: &mut Table, settings: &GeneralApiSettings) {
    t.headers(["SETTING", "VALUE", "MEANING"]);
    t.row([
        "max_response_items".to_owned(),
        settings.max_response_items.to_string(),
        "every `limit` query parameter is clamped to this, without saying so".to_owned(),
    ]);
    t.row([
        "default_paging_num".to_owned(),
        settings.default_paging_num.to_string(),
        "page size when a request does not ask for one".to_owned(),
    ]);
    t.row([
        "default_git_trees_per_page".to_owned(),
        settings.default_git_trees_per_page.to_string(),
        "entries per page when listing a git tree".to_owned(),
    ]);
    t.row([
        "default_max_blob_size".to_owned(),
        crate::args::bytes::human(settings.default_max_blob_size),
        "file contents above this are omitted from responses".to_owned(),
    ]);
    // A terminal-only banner: a pipe's TSV has no room for one.
    t.banner(crate::cmd::support::banner(t.len(), None, "settings"));
}

// ------------------------------------------------------------------------------------ shared

fn describe_software(name: &str, version: &str) -> String {
    match (name.is_empty(), version.is_empty()) {
        (true, true) => String::new(),
        (true, false) => version.to_owned(),
        (false, true) => name.to_owned(),
        (false, false) => format!("{name} {version}"),
    }
}

/// A line about what the reported software means for `fjo`.
///
/// The honest version of a version check: `fjo` is generated from Forgejo's specification, so a
/// Gitea instance mostly works and a few endpoints do not exist there at all — quotas being the
/// clearest example. Saying that once, here, is why no other command has to probe.
fn flavour_note(name: &str) -> Option<String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "forgejo" => None,
        "gitea" => Some(
            "This server runs Gitea. Forgejo-specific commands, including fjo quota and AGit, may be unavailable."
                .to_owned(),
        ),
        "" => Some(
            "The instance did not name its software. That is unusual for Forgejo; it may be a \
             proxy answering /nodeinfo, or a fork that trimmed the document."
                .to_owned(),
        ),
        other => Some(format!(
            "This server reports {other:?}, not Forgejo. Unsupported API endpoints will return 404."
        )),
    }
}

/// The first line of a rendered error, for a one-line note.
fn headline(e: &Error) -> String {
    forgejo_core::error::render::error_headline(e)
}

/// What a server's version string says it is. Forgejo's names the Gitea API it is compatible with
/// after its own version (`17.0.3+gitea-1.22.0`), which nothing else does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Software<'a> {
    Forgejo { version: &'a str },
    Other { version: &'a str },
}

impl<'a> Software<'a> {
    pub(crate) fn of(version: &'a str) -> Self {
        match version.trim().split_once("+gitea-") {
            Some((version, _)) => Self::Forgejo { version },
            None => Self::Other { version: version.trim() },
        }
    }
}

impl std::fmt::Display for Software<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, version) = match self {
            Self::Forgejo { version } => ("Forgejo", version),
            Self::Other { version } => ("version", version),
        };
        let version = version.lines().next().unwrap_or_default();
        write!(f, "{name} {}", crate::output::escape::visible(version))
    }
}

/// `e`, from a server that has no `/nodeinfo`, with what `/version` says of it: Forgejo has the
/// one only with federation on, which it is not by default, and the other always. The error stays
/// what it was, since the document that was asked for is not there.
async fn no_nodeinfo(api: &Api, e: Error, host: &str) -> Error {
    let e = match api.misc().get_version().await {
        Ok(found) => {
            let limits = crate::cmd::support::command("nodeinfo limits").with_host(host);
            return e.with_hint(format!(
                "{host} answers as {}, but has no nodeinfo document: Forgejo offers one only with \
                 federation turned on, and it is off by default. `{limits}` shows its API limits",
                Software::of(&found.version)
            ));
        }
        Err(refused) if refused.is_not_found() => e,
        // Something is there, and does not say what.
        Err(refused) => {
            return e.with_hint(format!(
                "Forgejo offers this document only with federation turned on, and {host} does not \
                 say what it is: {}",
                headline(&refused)
            ));
        }
    };
    not_an_instance(e, "neither /api/v1/nodeinfo nor /api/v1/version")
}

/// The default 404 message talks about resources and tokens, neither of which is the issue when
/// a route every instance has is absent. Naming the likely cause — wrong URL, or a plain web
/// server — is the difference between one more command and half an hour.
fn not_an_instance(e: Error, missing: &str) -> Error {
    e.with_hint(format!(
        "there is {missing} here: this may not be a Forgejo server, or the URL may be \
         wrong. Check the browser address, including any subpath such as \
         https://example.org/forgejo"
    ))
}

/// A refused credential, explained as a hint: the error keeps its kind, and its exit code.
fn explain(e: Error) -> Error {
    match &*e.kind {
        ErrorKind::NotAuthenticated { .. } | ErrorKind::TokenRejected { .. } => {
            e.with_hint(format!(
                "this instance requires a credential even for its public metadata, which means \
             REQUIRE_SIGNIN_VIEW is on. Run `{}` first, or pass a token in $FORGEJO_TOKEN.",
                crate::cmd::support::command("auth login")
            ))
        }
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    const NODEINFO: &str = r#"{
      "version":"2.1",
      "software":{"name":"forgejo","version":"16.0.4",
                  "repository":"https://codeberg.org/forgejo/forgejo","homepage":"https://forgejo.org/"},
      "protocols":["activitypub"],
      "services":{"inbound":[],"outbound":[]},
      "openRegistrations":false,
      "usage":{"users":{"total":3,"activeHalfyear":2,"activeMonth":1},
               "localPosts":7,"localComments":11},
      "metadata":{}
    }"#;

    const SETTINGS: &str = r#"{"max_response_items":50,"default_paging_num":30,
      "default_git_trees_per_page":1000,"default_max_blob_size":10485760}"#;

    fn info() -> NodeInfo {
        serde_json::from_str(NODEINFO).expect("the fixture is valid NodeInfo JSON")
    }

    fn settings() -> GeneralApiSettings {
        serde_json::from_str(SETTINGS).expect("the fixture is valid GeneralApiSettings JSON")
    }

    /// The property the whole command rests on, and the one the task asks for: **no credential at
    /// all**. `Auth::None` means no `Authorization` header reaches the wire, and both endpoints
    /// still answer.
    #[tokio::test]
    async fn both_endpoints_are_read_with_no_credential() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/nodeinfo", Canned::json(200, NODEINFO))
                .on(testing::method("GET"), "/api/v1/settings/api", Canned::json(200, SETTINGS))
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        // Built by hand rather than through `testing::api`, because that one attaches a token and
        // the absence of one is exactly what is under test.
        let client = Client::builder("https://git.example.org", Auth::None)
            .transport(fake.clone())
            .build()
            .expect("a well-formed base URL");
        let api = Api::new(client);

        let ni = api.misc().get_node_info().await.unwrap();
        assert_eq!(ni.software.as_ref().unwrap().name, "forgejo");
        let s = api.settings().get_general_api_settings().await.unwrap();
        assert_eq!(s.max_response_items, 50);

        for call in fake.calls() {
            assert!(
                call.header("authorization").is_none(),
                "{} {} sent an Authorization header",
                call.method,
                call.path
            );
        }
    }

    /// Bug this prevents: `/settings/api` failing taking the whole command with it. The NodeInfo
    /// half already answers "is this Forgejo and which version", which is most of the value, so a
    /// guarded or proxied `/settings/api` must degrade to "unknown" rather than to a non-zero exit.
    #[tokio::test]
    async fn a_guarded_settings_endpoint_does_not_fail_the_command() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/nodeinfo", Canned::json(200, NODEINFO))
                .on(
                    testing::method("GET"),
                    "/api/v1/settings/api",
                    Canned::json(401, r#"{"message":"token required"}"#),
                ),
        );
        let api = testing::api(fake);
        let ni = api.misc().get_node_info().await.unwrap();
        assert!(api.settings().get_general_api_settings().await.is_err());
        // The view renders without the settings half, and says the limits are unknown rather than
        // inventing a number.
        let out = render_overview(&testing::term(), "git.example.org", &ni, None);
        assert!(out.contains("api limits    unknown"), "{out}");
    }

    /// Everything `overview` writes goes to a file, so a test can call it without a snapshot of
    /// stdout being at stake — what is under test here is which requests it sends, not what it
    /// prints.
    fn to_file(extra: GlobalOpts) -> (GlobalOpts, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("a writable temporary directory");
        (GlobalOpts { output: Some(dir.path().join("out")), ..extra }, dir)
    }

    /// `overview`'s output channel, as `run` prepares it, writing to `globals`' `--output`.
    fn emit_for(globals: &GlobalOpts) -> Emit {
        let Ok(Prepared::Ready(emit)) = Emit::prepare(globals, NODE_FIELDS) else {
            panic!("the output flags resolve")
        };
        emit.bind(&testing::term())
    }

    fn both_documents() -> Arc<FakeTransport> {
        Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/nodeinfo", Canned::json(200, NODEINFO))
                .on(testing::method("GET"), "/api/v1/settings/api", Canned::json(200, SETTINGS))
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        )
    }

    /// Bug this prevents: spending a round trip before reporting a typo in `--jq`. `machine.rs`
    /// states the rule — a bad expression is a usage error, and it has to land *before* anything
    /// is sent, or the user waits on a server that was never at fault to be told they mistyped.
    #[tokio::test]
    async fn a_bad_jq_expression_is_reported_before_any_request_is_sent() {
        let (globals, _dir) =
            to_file(GlobalOpts { jq: Some(".bad[".into()), ..Default::default() });
        // `prepare` runs before the runtime exists, so failing there means nothing was sent.
        assert!(Emit::prepare(&globals, NODE_FIELDS).is_err());
    }

    /// Bug this prevents: `--json` paying for the human-only half of the view. `/settings/api`
    /// fills in a table nobody is rendering on the machine path, and a script that polls
    /// `fjo nodeinfo --json software` should not double its request count for it.
    #[tokio::test]
    async fn the_machine_view_reads_only_nodeinfo() {
        let fake = both_documents();
        let api = testing::api(fake.clone());
        let (globals, _dir) =
            to_file(GlobalOpts { json: Some("software".into()), ..Default::default() });

        overview(&api, &mut emit_for(&globals), "git.example.org").await.unwrap();
        assert_eq!(fake.calls_to(&testing::method("GET"), "/api/v1/settings/api").len(), 0);
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// The human view is two documents, and both are requested. Asserted as a *set*, not a
    /// sequence: they are joined, so which one the transport sees first is not fixed and an
    /// index-based assertion here would go flaky instead of failing honestly.
    #[tokio::test]
    async fn the_human_view_reads_both_documents_once_each() {
        let fake = both_documents();
        let api = testing::api(fake.clone());
        let (globals, _dir) = to_file(GlobalOpts::default());

        overview(&api, &mut emit_for(&globals), "git.example.org").await.unwrap();
        assert_eq!(fake.calls_to(&testing::method("GET"), "/api/v1/nodeinfo").len(), 1);
        assert_eq!(fake.calls_to(&testing::method("GET"), "/api/v1/settings/api").len(), 1);
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
    }

    /// Bug this prevents: joining the two reads with `try_join!`, which abandons the whole command
    /// the moment `/settings/api` answers 401 — turning the note this module promises into a
    /// non-zero exit. `join!` drives both arms to completion and lets the settings half be `None`.
    #[tokio::test]
    async fn a_guarded_settings_endpoint_does_not_fail_the_joined_overview() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(testing::method("GET"), "/api/v1/nodeinfo", Canned::json(200, NODEINFO))
                .on(
                    testing::method("GET"),
                    "/api/v1/settings/api",
                    Canned::json(401, r#"{"message":"token required"}"#),
                ),
        );
        let api = testing::api(fake.clone());
        let (globals, dir) = to_file(GlobalOpts::default());

        overview(&api, &mut emit_for(&globals), "git.example.org").await.unwrap();
        // A file is drawn for as a pipe is, whatever terminal the command ran on: one
        // tab-separated line, whose limit field is empty when the settings could not be read.
        let out = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(out, "forgejo\t16.0.4\tclosed\t\n");
    }

    #[test]
    fn the_overview_renders_the_same_data_two_ways() {
        insta::assert_snapshot!(
            "nodeinfo_human",
            render_overview(&testing::term(), "git.example.org", &info(), Some(&settings()))
        );
        insta::assert_snapshot!(
            "nodeinfo_piped",
            render_overview(&Term::piped(), "git.example.org", &info(), Some(&settings()))
        );
    }

    #[test]
    fn the_json_output_uses_the_documents_own_field_names() {
        // camelCase here, because NodeInfo *is* camelCase — `fjo` never translates, so
        // `openRegistrations` is the name to select. See `docs/output.md`, divergence 1.
        insta::assert_snapshot!(
            "nodeinfo_json",
            testing::as_json(NODE_FIELDS, "software,openRegistrations,protocols,version", &info())
        );
        insta::assert_snapshot!(
            "nodeinfo_limits_json",
            testing::as_json(SETTINGS_FIELDS, "max_response_items,default_paging_num", &settings())
        );
    }

    #[test]
    fn the_limits_table_explains_what_each_number_does() {
        insta::assert_snapshot!(
            "nodeinfo_limits_human",
            testing::emitted(&GlobalOpts::default(), SETTINGS_FIELDS, &testing::term(), |e| {
                e.one(&settings(), |t| fill_limits(t, &settings()))
            })
        );
    }

    #[test]
    fn software_is_named_even_when_half_the_document_is_missing() {
        assert_eq!(describe_software("forgejo", "16.0.4"), "forgejo 16.0.4");
        assert_eq!(describe_software("forgejo", ""), "forgejo");
        assert_eq!(describe_software("", "16.0.4"), "16.0.4");
        assert_eq!(describe_software("", ""), "");
    }

    /// Bug this prevents: reporting a Gitea instance as if everything will work. The APIs overlap
    /// enough that most commands do, which is precisely why the difference has to be stated —
    /// otherwise `fjo quota status` 404ing looks like a bug in fjo.
    #[test]
    fn a_non_forgejo_instance_is_named_and_forgejo_is_not_nagged_about() {
        assert!(flavour_note("forgejo").is_none());
        assert!(flavour_note("Forgejo").is_none(), "the field's case is the server's choice");
        let gitea = flavour_note("gitea").unwrap();
        assert!(gitea.contains("fjo quota"), "{gitea}");
        let other = flavour_note("mastodon").unwrap();
        assert!(other.contains("mastodon"), "{other}");
        assert!(flavour_note("").is_some(), "a document with no software name is worth noting");
    }

    /// What `fjo nodeinfo` says of a server with no `/nodeinfo` whose `/version` is `version`.
    fn without_nodeinfo(version: Canned) -> Error {
        let fake = FakeTransport::new()
            .fallback(Canned::json(404, r#"{"message":"Not Found"}"#))
            .on(forgejo_core::http::Method::GET, "/api/v1/version", version);
        let api = crate::cmd::support::testing::api(Arc::new(fake));
        crate::runtime::block_on_value(async {
            let e = api.misc().get_node_info().await.expect_err("no document");
            no_nodeinfo(&api, e, "git.example.org").await
        })
    }

    /// Bug this prevents: an ordinary Forgejo, whose federation is off, said not to be one.
    #[test]
    fn a_forgejo_without_federation_is_not_called_something_else() {
        let e = without_nodeinfo(Canned::json(200, r#"{"version":"17.0.3+gitea-1.22.0"}"#));
        // Still a not-found, exit 5: the explanation is a note, not a different error.
        assert_eq!(e.exit_code(), 5);
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("answers as Forgejo 17.0.3"), "{msg}");
        assert!(msg.contains("federation"), "{msg}");
        assert!(msg.contains("fjo nodeinfo limits --host git.example.org"), "{msg}");
        assert!(!msg.contains("may not be a Forgejo"), "{msg}");
    }

    /// Bug this prevents: a 404 on `/nodeinfo` being reported as "resource not found", which
    /// sends the user looking for a missing repository rather than at the URL they typed.
    #[test]
    fn a_server_with_neither_route_blames_the_url_not_the_token() {
        let e = without_nodeinfo(Canned::json(404, r#"{"message":"Not Found"}"#));
        assert_eq!(e.exit_code(), 5);
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("may not be a Forgejo server"), "{msg}");
        assert!(msg.contains("subpath"), "{msg}");
    }

    #[test]
    fn a_version_says_which_software_it_is() {
        assert_eq!(Software::of("17.0.3+gitea-1.22.0"), Software::Forgejo { version: "17.0.3" });
        assert_eq!(
            Software::of("18.0.0-dev-12-abc+gitea-1.22.0"),
            Software::Forgejo { version: "18.0.0-dev-12-abc" }
        );
        assert_eq!(Software::of("1.24.2"), Software::Other { version: "1.24.2" });
    }

    /// A 401 here means `REQUIRE_SIGNIN_VIEW`, which is a specific setting with a specific
    /// remedy — not the generic "your token was rejected".
    #[test]
    fn a_401_on_public_metadata_names_require_signin_view() {
        let e =
            explain(Error::new(ErrorKind::NotAuthenticated { host: "git.example.org".to_owned() }));
        // Still an authentication failure, exit 4.
        assert_eq!(e.exit_code(), 4);
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("REQUIRE_SIGNIN_VIEW"), "{msg}");
    }

    /// The command's whole premise, asserted on the help text: it needs no credential, and it
    /// works against a host that is not configured.
    #[test]
    fn the_help_promises_it_works_before_logging_in() {
        assert!(LONG_ABOUT.contains("No authentication is required"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("--host codeberg.org nodeinfo"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("max_response_items"), "{LONG_ABOUT}");
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;
    use forgejo_core::http::transport::Canned;

    /// Human (piped), `--json <fields>`, `--jq` and bare `--json`, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/nodeinfo",
            Canned::json(
                200,
                r#"{"version":"2.1","software":{"name":"forgejo","version":"17.0.3"},
                    "openRegistrations":false}"#,
            ),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/settings/api",
            Canned::json(
                200,
                r#"{"max_response_items":50,"default_paging_num":30,
                    "default_git_trees_per_page":1000,"default_max_blob_size":10485760}"#,
            ),
        );
        insta::assert_snapshot!(t::output_report(
            &[
                &["nodeinfo"],
                &["nodeinfo", "--json", "software"],
                &["nodeinfo", "--jq", ".software.version"],
                &["nodeinfo", "--json"],
                &["nodeinfo", "limits"],
                &["nodeinfo", "limits", "--json", "max_response_items"],
                &["nodeinfo", "limits", "--jq", ".default_paging_num"],
                &["nodeinfo", "limits", "--json"],
            ],
            &Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo
        ));
    }
}
