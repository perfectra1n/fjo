//! `fjo web <path>` — layer 0, the escape hatch below the escape hatch.
//!
//! `fjo api` reaches anything under `/api/v1`. This reaches anything under the instance's web
//! root, which is where Forgejo keeps the features it never gave an API — Projects above all.
//! The flags are `fjo api`'s, deliberately, so the muscle memory transfers; only the root and
//! the credential differ.
//!
//! # The session lifecycle lives here
//!
//! [`forgejo_core::web`] knows how to mint a session and how to recognise a lapsed one. It does
//! not know where credentials are stored or when to give up, because those are decisions about
//! *this* process. So the loop is here:
//!
//! 1. send with the session we have;
//! 2. if the server says it lapsed, mint a new one, **persist it**, and retry — once;
//! 3. if minting itself fails, the remember token is gone and only a password can help.
//!
//! Step 2 is bounded at one retry on purpose. Unbounded, a dead remember token becomes a hang;
//! at zero, every ordinary session expiry becomes a failed scheduled job. One is exactly the
//! number of legitimate re-mints a single request can need.
//!
//! Persisting *before* the retry is the rule [`crate::oauth_refresh`] records for the same
//! reason: a session used but not written down is one the next invocation has to mint again.

use std::io::Write;

use clap::{ArgMatches, Args as ClapArgs};
use forgejo_core::ErrorKind;
use forgejo_core::dry_run::{Withheld, WithheldRequest};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, RequestCtx, Result, Route, WebAnswer, usage};
use forgejo_core::http::{Method, redact};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_core::web::session;
use forgejo_core::web::{
    Cookie, SESSION_COOKIE, WebBody, WebClient, WebCredential, WebResponse, flash_error,
};

use crate::api::fields::{self, Typing};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

const ID_RAW_FIELD: &str = "web-raw-field";
const ID_FIELD: &str = "web-field";

/// How close to expiry the remember token has to be before it is worth interrupting about.
///
/// Three days, because this is the one failure that cannot self-heal: everything else in this
/// file recovers silently, so a scheduled job's log should show this warning several runs before
/// it ever shows a failure.
const EXPIRY_WARNING: jiff::SignedDuration = jiff::SignedDuration::from_hours(72);

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct WebArgs {
    /// `[METHOD] PATH` — the method is optional and may be given here or with `-X`.
    ///
    /// Accepting it positionally is a deviation from `fjo api`, which takes `-X` only. It is
    /// deliberate: these routes are transcribed from a browser's network tab or from a `curl`
    /// line, where the method leads, and `fjo web POST owner/repo/projects/3/12/move` is how
    /// everyone writes it down. A leading word is treated as a method only when it IS one, so a
    /// path can never be mistaken for one.
    #[arg(value_name = "[METHOD] PATH", num_args = 1..=2, required = true)]
    pub target: Vec<String>,

    /// HTTP method; inferred as GET, or POST when any field is given
    #[arg(short = 'X', long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Add a string body parameter
    #[arg(short = 'f', long = "raw-field", id = ID_RAW_FIELD, value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,

    /// Add a typed body parameter; `@file` reads a file, `@-` reads stdin
    #[arg(short = 'F', long = "field", id = ID_FIELD, value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Send this file as the whole body; `-` reads stdin
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,

    /// Add a request header
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub header: Vec<String>,

    /// Print the status line and response headers
    #[arg(short = 'i', long)]
    pub include: bool,
}

const LONG_ABOUT: &str = "\
Call a route under the instance's web root, with a signed-in session.

For the parts of Forgejo that have no REST API -- project boards above all.
These routes are undocumented and unversioned, and a token will not work on
them: Forgejo answers one with the same redirect it gives a signed-out
request. Sign in first with `fjo auth login --with-password`.

Prefer `fjo api` whenever the endpoint exists there.

  fjo web GET  myorg/myrepo/projects/3
  fjo web POST myorg/myrepo/projects/3/12/move --input cards.json";

/// The methods recognised in the leading position.
///
/// A closed list, so that a repository called `Get` is a path and not a verb — the check is
/// exact and case-sensitive-insensitive only against these.
const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

impl WebArgs {
    /// Split `target` into an optional method and the path.
    fn split(&self) -> Result<(Option<String>, String)> {
        match self.target.as_slice() {
            [one] => {
                if METHODS.contains(&one.to_ascii_uppercase().as_str()) {
                    return Err(usage(format!(
                        "{one} is an HTTP method, not a path. Give the path too, as in \
                         `fjo web {one} owner/repo/projects/3`."
                    )));
                }
                Ok((None, one.clone()))
            }
            [first, second] => {
                let m = first.to_ascii_uppercase();
                if !METHODS.contains(&m.as_str()) {
                    return Err(usage(format!(
                        "{first} is not an HTTP method. Write `fjo web METHOD PATH`, or give \
                         the path alone."
                    )));
                }
                Ok((Some(m), second.clone()))
            }
            // clap enforces 1..=2, so this is unreachable in practice; an error beats a panic.
            _ => Err(usage("fjo web takes a path, optionally preceded by an HTTP method")),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &WebArgs, matches: &ArgMatches) -> Result<()> {
    // Web routes carry no `Link` header, so there is no next page to follow. Silently ignoring
    // the flag would hand back one page and let a script believe it had them all.
    if globals.paginate {
        return Err(usage(
            "--paginate does not work on web routes: they carry no Link header. Ask for the \
             page you want directly.",
        ));
    }

    let specs = ordered_fields(args, matches);
    let parsed = fields::parse(&specs, &mut std::io::stdin())?;
    let mut rt = Runtime::new(globals)?;
    crate::runtime::block_on(execute(&mut rt, globals, args, parsed))
}

/// The `-f`/`-F` values in the order the user typed them, which is the order they are sent.
fn ordered_fields(args: &WebArgs, matches: &ArgMatches) -> Vec<(Typing, String)> {
    let mut all: Vec<(usize, Typing, String)> = Vec::new();
    for (id, typing, values) in
        [(ID_RAW_FIELD, Typing::Raw, &args.raw_field), (ID_FIELD, Typing::Typed, &args.field)]
    {
        let indices: Vec<usize> = matches.indices_of(id).map(Iterator::collect).unwrap_or_default();
        for (n, value) in values.iter().enumerate() {
            all.push((indices.get(n).copied().unwrap_or(0), typing, value.clone()));
        }
    }
    all.sort_by_key(|(i, _, _)| *i);
    all.into_iter().map(|(_, t, v)| (t, v)).collect()
}

async fn execute(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &WebArgs,
    parsed: Vec<fields::Field>,
) -> Result<()> {
    let (method, raw_path) = method_and_path(args)?;
    let body = body_for(args, &parsed, &method)?;
    let path = substitute(&raw_path, rt, globals)?;
    if names_a_repository(&method, &path) {
        rt.repository_host()?;
    }
    // Every output flag is checked before anything is sent — a bare `--csv`, a `--jq` that does
    // not compile — so a usage error never follows a write that already happened.
    let triad = crate::cmd::support::machine::Triad::untabled(globals)?;

    let m: Method = method.parse().map_err(|_| usage(format!("{method} is not an HTTP method")))?;
    let resp = request(rt, m.clone(), &path, body).await?;
    // The body is written first even on a failure when `-i` asked for it, so the user sees what
    // the server said rather than only that it said no.
    let shown = args.include || resp.status.is_success() || resp.status.is_redirection();
    if shown {
        let written = write_response(rt, globals, args, &triad, &resp);
        let classified = classify(rt, &m, &path, &resp);
        let answered = || serde_json::from_slice(&resp.body).ok();
        return match classified {
            Ok(()) => crate::cmd::support::emit::printed(written, answered),
            Err(e) => written.and(Err(e)),
        };
    }
    classify(rt, &m, &path, &resp)
}

/// First words of a web route that are nobody's name: `reservedUsernames` in Forgejo's
/// `models/user/user.go`, those of them that have more below them.
const NOBODY: [&str; 22] = [
    "-",
    ".well-known",
    "admin",
    "api",
    "assets",
    "attachments",
    "avatar",
    "avatars",
    "captcha",
    "explore",
    "issues",
    "login",
    "metrics",
    "milestones",
    "notifications",
    "org",
    "pulls",
    "repo",
    "repo-avatars",
    "report_abuse",
    "user",
    "v2",
];

/// Whether `path`, below the instance's root, is a repository's page or below one: `/o/r/…`, and
/// not `/user/settings` or `/o/-/projects`. A path of the API is judged as `fjo api` does.
fn names_a_repository(method: &str, path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let decoded = forgejo_core::http::encode::decode_query(path);
    let path = decoded.as_deref().unwrap_or(path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["api", "v1", below @ ..] => {
            use forgejo_client::{meta, meta_types};
            meta_types::names_repository(meta::OPS, method, &below.join("/"))
        }
        [owner, name, ..] => {
            *name != "-" && !NOBODY.iter().any(|word| word.eq_ignore_ascii_case(owner))
        }
        _ => false,
    }
}

/// One authenticated web request, with the whole session lifecycle around it.
///
/// This is the single implementation of the mint/retry/persist rule described in the module
/// comment, and both `fjo web` and `fjo project` go through it. Two copies of a retry rule are
/// two places for it to drift, and that rule *is* the reliability story.
pub(crate) async fn request(
    rt: &mut Runtime,
    method: Method,
    path: &str,
    body: WebBody,
) -> Result<WebResponse> {
    let client = rt.web_client()?;
    // Withheld before the session is touched, so a dry run of a board move neither moves the
    // card nor spends a sign-in on finding out it would have. A read still goes through, and
    // still signs in if it has to: credential upkeep is what any read-only command does.
    if let Some(dry_run) = crate::session::dry_run()
        && !forgejo_core::dry_run::is_read(&method, path)
    {
        let url = client.url_for(path)?;
        return Err(dry_run.log().withhold(Withheld::Request(WithheldRequest {
            method,
            url: forgejo_core::http::redact::url(&url).into_owned(),
            body: forgejo_core::dry_run::describe_web_body(&url, &body),
        })));
    }
    let mut cred = rt
        .load_web_credential()?
        .ok_or_else(|| Error::new(ErrorKind::WebSessionMissing { host: rt.host().to_string() }))?;

    warn_if_expiring(&cred, &rt.host().to_string());

    // No session yet is normal: a credential is stored the moment it is created, and its session
    // may since have been dropped. Minting now rather than sending a cookie-less request, which
    // would take the lapsed path anyway one round trip later.
    if cred.session.is_none() {
        cred = renew(rt, &client, cred).await?;
    }

    let resp = send(&client, method.clone(), path, body.clone(), &cred).await?;
    if !worth_renewing(&resp) {
        return Ok(resp);
    }
    // Exactly one retry. See the module comment.
    let cred = renew(rt, &client, cred).await?;
    send(&client, method, path, body, &cred).await
}

/// The web session as it is saved, for what only looks: `None` when there is none. One that has
/// lapsed is not renewed, as signing in again starts a session and stores it.
pub(crate) struct AsSaved {
    client: WebClient,
    cred: WebCredential,
}

impl AsSaved {
    pub(crate) fn load(rt: &mut Runtime) -> Result<Option<Self>> {
        let Some(cred) = rt.load_web_credential()?.filter(|cred| cred.session.is_some()) else {
            return Ok(None);
        };
        Ok(Some(Self { client: rt.web_client()?, cred }))
    }

    /// The page at `path`, unless the server did not show it to this session.
    pub(crate) async fn page(&self, path: &str) -> Option<WebResponse> {
        let resp = send(&self.client, Method::GET, path, WebBody::None, &self.cred).await.ok()?;
        resp.status.is_success().then_some(resp)
    }
}

/// Refuse a command whose last step takes a web session before its first, when there is none. A
/// dry run sends nothing that needs one.
pub(crate) fn require_session(rt: &mut Runtime) -> Result<()> {
    if crate::session::dry_run().is_some() || rt.load_web_credential()?.is_some() {
        return Ok(());
    }
    Err(Error::new(ErrorKind::WebSessionMissing { host: rt.host().to_string() }))
}

/// [`request`] for a write whose answer holds nothing to read. Only a 2xx is success: these
/// routes answer one when they have done what was asked, and a redirect when they have not (the
/// repository was renamed, or the account must change its password first).
pub(crate) async fn submit(
    rt: &mut Runtime,
    method: Method,
    path: &str,
    body: WebBody,
) -> Result<()> {
    let resp = request(rt, method.clone(), path, body).await?;
    if resp.status.is_success() {
        return Ok(());
    }
    Err(refused(rt, &method, path, &resp))
}

/// [`submit`] for an HTML form that answers a success by sending the browser on to `landing`, a
/// path on the instance, and shows itself again, as a 200, when it did not like what it got.
pub(crate) async fn submit_form(
    rt: &mut Runtime,
    path: &str,
    form: Vec<(String, String)>,
    landing: &str,
) -> Result<()> {
    let resp = request(rt, Method::POST, path, WebBody::Form(form)).await?;
    let landed = resp.status.is_redirection()
        && resp
            .location()
            .and_then(|to| on_instance(rt.client().web_base(), to))
            // The server spells the owner as it was registered, not as it was typed.
            .is_some_and(|to| to.eq_ignore_ascii_case(landing));
    if landed { Ok(()) } else { Err(refused(rt, &Method::POST, path, &resp)) }
}

/// The page at `path`. Anything but the page is an error: a redirect or a "not found" read as
/// one would be a page with nothing on it.
pub(crate) async fn page(rt: &mut Runtime, path: &str) -> Result<WebResponse> {
    let resp = request(rt, Method::GET, path, WebBody::None).await?;
    if resp.status.is_success() {
        return Ok(resp);
    }
    Err(refused(rt, &Method::GET, path, &resp))
}

/// The page of issue `number`, or of the pull request with that number: Forgejo answers a pull
/// request's `/issues/N` with a redirect to its `/pulls/N`. That one redirect is followed, and
/// no other.
pub(crate) async fn issue_page(
    rt: &mut Runtime,
    slug: &RepoSlug,
    number: IssueIndex,
) -> Result<WebResponse> {
    let path = format!("{slug}/issues/{number}");
    let resp = request(rt, Method::GET, &path, WebBody::None).await?;
    if resp.status.is_success() {
        return Ok(resp);
    }
    let pull = format!("{slug}/pulls/{number}");
    let is_pull = resp.status.is_redirection()
        && resp
            .location()
            .and_then(|to| on_instance(rt.client().web_base(), to))
            .is_some_and(|to| to.eq_ignore_ascii_case(&pull));
    if is_pull { page(rt, &pull).await } else { Err(refused(rt, &Method::GET, &path, &resp)) }
}

/// What `resp` says about a request for `path` that was not carried out, in the server's words
/// where it gave any.
fn refused(rt: &Runtime, method: &Method, path: &str, resp: &WebResponse) -> Error {
    // `request` has signed in again by now, so this account cannot be signed in from here.
    if resp.redirects_to_login() {
        return Error::new(ErrorKind::WebSessionExpired { host: rt.host().to_string() });
    }
    let path = path.split('?').next().unwrap_or(path);
    let answer = match resp.location().filter(|_| resp.status.is_redirection()) {
        Some(to) => {
            let landing = on_instance(rt.client().web_base(), to);
            landing.and_then(|to| moved(path, to, rt.repo_was_named_by_url())).unwrap_or_else(
                || WebAnswer::Redirected {
                    to: redact::url(to).into_owned(),
                    account: landing.is_some_and(|to| to.starts_with("user/")),
                },
            )
        }
        None => said(resp).map_or(WebAnswer::Silent, WebAnswer::Said),
    };
    let status = resp.status.as_u16();
    let ctx = sent(method, path, rt.client().web_base());
    Error::new(ErrorKind::WebRefused { path: path.to_owned(), status, answer })
        .with_ctx(RequestCtx { status: Some(status), ..ctx })
}

/// The request an error is about: what says that a write with no answer may have arrived, as it
/// does for an API request.
fn sent(method: &Method, path: &str, web_base: &str) -> RequestCtx {
    RequestCtx {
        method: Some(method.to_string()),
        path: Some(path.split('?').next().unwrap_or(path).to_owned()),
        route: Route::Web,
        web_root: Some(redact::url(web_base).into_owned()),
        ..RequestCtx::default()
    }
}

/// The server's words for a refusal: `{"message": …}` from the routes its scripts call, and the
/// message a form shows itself again with.
fn said(resp: &WebResponse) -> Option<String> {
    let json = serde_json::from_slice::<serde_json::Value>(&resp.body).ok();
    json.and_then(|v| v["message"].as_str().filter(|m| !m.is_empty()).map(str::to_owned))
        .or_else(|| flash_error(&resp.text()))
}

/// The path on the instance at `base` that a `Location` names, without its query; `None` for
/// one elsewhere. A server under a prefix puts the prefix in it, and a proxy may add the host.
fn on_instance<'a>(base: &str, to: &'a str) -> Option<&'a str> {
    let base = base.trim_end_matches('/');
    let origin = base.find("://").and_then(|at| {
        let host = at + "://".len();
        base[host..].find('/').map(|slash| host + slash)
    });
    let (origin, prefix) = base.split_at(origin.unwrap_or(base.len()));
    let after = |text: &'a str, lead: &str| {
        let head = text.get(..lead.len())?;
        head.eq_ignore_ascii_case(lead).then(|| &text[lead.len()..])
    };
    let path = if to.starts_with('/') { to } else { after(to, origin)? };
    let path = after(path, prefix)?.strip_prefix('/')?;
    // `//elsewhere/x` names a host.
    (!path.starts_with('/')).then(|| path.split(['?', '#']).next().unwrap_or(path))
}

/// The rename behind a redirect from `path` to the same route under another owner or name.
fn moved(path: &str, to: &str, by_url: bool) -> Option<WebAnswer> {
    let split = |p: &str| {
        let mut parts = p.trim_matches('/').splitn(3, '/').map(str::to_owned);
        Some((parts.next()?, parts.next()?, parts.next()?))
    };
    let ((owner, name, route), (new_owner, new_name, landed)) = (split(path)?, split(to)?);
    if route != landed || (&owner, &name) == (&new_owner, &new_name) {
        return None;
    }
    // `{owner}/-/projects` is the owner's own page.
    Some(if name == "-" {
        WebAnswer::Moved { from: owner, to: new_owner, by_url }
    } else {
        let (from, to) = (format!("{owner}/{name}"), format!("{new_owner}/{new_name}"));
        WebAnswer::Moved { from, to, by_url }
    })
}

/// Whether a response is worth one retry with a fresh session.
///
/// `session::is_lapsed` covers the signal Forgejo gives for a *public* resource: a `303` to
/// `/user/login`. A **private** one is different and the difference is easy to miss — Forgejo
/// answers an unauthenticated request with `404`, deliberately, so that the existence of a
/// private repository is not disclosed by its error code. A dead session on a private repo is
/// therefore indistinguishable from a genuinely missing page, and treating only the `303` as
/// "lapsed" means the renewal never fires for exactly the repositories people most want this
/// for.
///
/// So a `404` earns one retry too. The cost is a single extra request on a genuinely missing
/// page, paid only by someone who already holds a session; the alternative is a feature that
/// silently stops working on private repositories the moment a session expires. The retry is
/// still bounded at one by the caller, so a real 404 fails as a 404.
fn worth_renewing(resp: &WebResponse) -> bool {
    session::is_lapsed(resp) || resp.status.as_u16() == 404
}

/// Mint a session and write it down *before* it is used. One that cannot be written down is still
/// used: the command was not run to save it, and the next one signs in again.
async fn renew(rt: &mut Runtime, client: &WebClient, cred: WebCredential) -> Result<WebCredential> {
    let fresh = session::renew(client, cred).await?;
    if let Err(e) = rt.store_web_credential(&fresh) {
        crate::exit::warn(&e, crate::exit::color());
    }
    Ok(fresh)
}

async fn send(
    client: &WebClient,
    method: Method,
    path: &str,
    body: WebBody,
    cred: &WebCredential,
) -> Result<WebResponse> {
    let cookies = match &cred.session {
        Some(s) => vec![Cookie::new(SESSION_COOKIE, s.clone())],
        None => Vec::new(),
    };
    let about = sent(&method, path, client.web_base());
    client.send(method, path, body, &cookies).await.map_err(|e| match e.kind() {
        // A path that was refused was not sent.
        ErrorKind::Usage(_) => e,
        _ => e.with_ctx(about),
    })
}

/// One line, once, when the only unrecoverable failure is approaching.
fn warn_if_expiring(cred: &WebCredential, host: &str) {
    if cred.is_expiring(EXPIRY_WARNING, jiff::Timestamp::now()) {
        crate::cmd::support::warn(&format!(
            "warning: the web session for {} lapses on {}; renew it with `{}`",
            cred.user,
            cred.remember_expires_at.strftime("%Y-%m-%d"),
            Command::new("auth login --with-password").with_host(host).with_login(&cred.user)
        ));
    }
}

/// The method and path this invocation sends, the path as it was typed: what the request is built with, and what decides whether a
/// dry run treats it as a read ([`crate::cmd::policy::Effect::of`]).
pub fn method_and_path(args: &WebArgs) -> Result<(String, String)> {
    let (positional, path) = args.split()?;
    let any_field = !args.raw_field.is_empty() || !args.field.is_empty();
    Ok((method_for(args, positional, any_field)?, path))
}

fn method_for(args: &WebArgs, positional: Option<String>, any_field: bool) -> Result<String> {
    match (&args.method, positional) {
        // Both given and disagreeing is a typo worth stopping for, not a precedence puzzle.
        (Some(flag), Some(pos)) if flag.to_ascii_uppercase() != pos => Err(usage(format!(
            "the method is given twice and they disagree: `{pos}` and `-X {flag}`"
        ))),
        (Some(m), _) => Ok(m.to_ascii_uppercase()),
        (None, Some(pos)) => Ok(pos),
        (None, None) if any_field || args.input.is_some() => Ok("POST".to_owned()),
        (None, None) => Ok("GET".to_owned()),
    }
}

fn body_for(args: &WebArgs, parsed: &[fields::Field], method: &str) -> Result<WebBody> {
    if let Some(source) = &args.input {
        let bytes = read_input(source, &mut std::io::stdin())?;
        return Ok(WebBody::Json(bytes));
    }
    if parsed.is_empty() || method == "GET" {
        return Ok(WebBody::None);
    }
    // Forgejo's web routes are HTML forms except where its own JavaScript posts JSON, and a
    // form body is what `-f`/`-F` most nearly mean. `--input` is the way to send JSON.
    Ok(WebBody::Form(fields::to_query(parsed)))
}

fn read_input(source: &str, stdin: &mut dyn std::io::Read) -> Result<Vec<u8>> {
    if source == "-" {
        return crate::cmd::support::read_stdin_bytes("", stdin);
    }
    std::fs::read(source).map_err(|e| usage(format!("could not read {source}: {e}")))
}

/// `{owner}` and `{repo}` from the resolved repository, as `fjo api` does.
fn substitute(path: &str, rt: &Runtime, globals: &GlobalOpts) -> Result<String> {
    if !path.contains('{') {
        return Ok(path.to_owned());
    }
    let repo = rt.repo(globals)?;
    Ok(path.replace("{owner}", &repo.slug.owner).replace("{repo}", &repo.slug.name))
}

fn write_response(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &WebArgs,
    triad: &crate::cmd::support::machine::Triad,
    resp: &WebResponse,
) -> Result<()> {
    let looks_json = resp
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.contains("json"));

    // Whether the answer is HTML is known only once it has come back; the request has been
    // sent by then, and the message says so rather than reading as a refusal to send it.
    if globals.wants_machine_output() && !looks_json {
        return Err(usage(format!(
            "the request was sent ({}), but this route answered HTML, which {} cannot \
             work on. Drop it, or use -i to see the response as it came.",
            resp.status,
            globals.machine_flag()
        )));
    }

    let dest = crate::output::dest_for(globals.output.as_deref());
    let term = dest.drawn_for(rt.term());
    crate::output::write_rendered(&dest, |out| {
        if args.include {
            write_head(resp, out)?;
        }
        if looks_json {
            let value: serde_json::Value = serde_json::from_slice(&resp.body)
                .map_err(|e| usage(format!("the response is not valid JSON: {e}")))?;
            return triad.render(value, &term, out);
        }
        // As it came: a page need not be UTF-8.
        crate::output::server_text(Box::new(out), &term).write_all(&resp.body)?;
        Ok(())
    })
}

/// The status line and headers for `-i`, with a session the server just issued masked as
/// `fjo api -i` masks it: the output is made to be pasted into a bug report.
fn write_head(resp: &WebResponse, out: &mut impl Write) -> Result<()> {
    writeln!(out, "HTTP/1.1 {}", resp.status)?;
    for (name, value) in forgejo_core::http::redact::header_map(&resp.headers) {
        writeln!(out, "{name}: {value}")?;
    }
    Ok(writeln!(out)?)
}

/// Turn a non-success status into a failure, the way `fjo api` does. A redirect is what the
/// route answered, and is shown as such: what it means is the caller's to know.
///
/// Without this `fjo web` exits 0 on a 404 or a 403, so a script cannot tell a refused write
/// from a successful one — and neither could this command's own integration tests, which is how
/// it was found.
fn classify(rt: &Runtime, method: &Method, path: &str, resp: &WebResponse) -> Result<()> {
    if resp.status.is_success() || resp.status.is_redirection() {
        return Ok(());
    }
    Err(refused(rt, method, path, resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a page of a repository taken from the active host in a checkout that is
    /// on another; or the user's own settings refused there, which are nobody's repository.
    #[test]
    fn a_web_path_names_a_repository_unless_its_first_word_is_nobodys() {
        for (path, names) in [
            ("/o/r", true),
            ("o/r/projects/3/12/move?x=1", true),
            ("/o%2Fr/settings", true),
            ("//o//r", true),
            ("/api/v1/repos/o/r/issues", true),
            ("/api/v1/repos/issues/search", false),
            ("/o", false),
            ("/o/-/projects/3", false),
            ("/user/settings/keys", false),
            ("/Org/acme/teams", false),
            ("/api/packages/o/npm", false),
            ("/", false),
        ] {
            assert_eq!(names_a_repository("GET", path), names, "{path}");
        }
    }

    /// Bug this prevents: `fjo web -i` printing the session cookie a page just issued into a
    /// terminal, a log or a bug report.
    #[test]
    fn a_session_in_the_response_head_is_masked() {
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: Default::default(),
        };
        for cookie in ["session=s3cret; Path=/; HttpOnly", "persistent=s3cret"] {
            resp.headers.append("set-cookie", cookie.parse().unwrap());
        }
        resp.headers.insert("content-type", "text/html".parse().unwrap());
        let mut out = Vec::new();
        write_head(&resp, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("s3cret"), "{out}");
        assert_eq!(out.matches("set-cookie: ").count(), 2, "{out}");
        assert!(out.contains("content-type: text/html\n"), "{out}");
    }

    fn args(target: &[&str]) -> WebArgs {
        WebArgs {
            target: target.iter().map(|s| (*s).to_owned()).collect(),
            method: None,
            raw_field: Vec::new(),
            field: Vec::new(),
            input: None,
            header: Vec::new(),
            include: false,
        }
    }

    #[test]
    fn a_leading_http_method_is_recognised_and_a_path_is_not() {
        let (m, p) = args(&["POST", "o/r/projects/3/12/move"]).split().expect("splits");
        assert_eq!(m.as_deref(), Some("POST"));
        assert_eq!(p, "o/r/projects/3/12/move");

        let (m, p) = args(&["o/r/projects/3"]).split().expect("splits");
        assert_eq!(m, None);
        assert_eq!(p, "o/r/projects/3");
    }

    /// Bug this prevents: a repository or owner whose name happens to read like a verb being
    /// swallowed as the method, leaving the real path missing.
    #[test]
    fn only_an_exact_http_method_leads() {
        let err = args(&["getting", "o/r/x"]).split().expect_err("refuses");
        assert!(err.to_string().contains("not an HTTP method"), "{err}");
        // And a single path that merely starts with those letters is a path.
        let (m, p) = args(&["getty/repo/projects/1"]).split().expect("splits");
        assert_eq!(m, None);
        assert_eq!(p, "getty/repo/projects/1");
    }

    /// A method with no path is a truncated command line, and guessing a path would be worse
    /// than saying so.
    #[test]
    fn a_method_alone_is_refused_with_the_shape_to_use() {
        let err = args(&["POST"]).split().expect_err("refuses");
        assert!(err.to_string().contains("fjo web POST"), "{err}");
    }

    #[test]
    fn the_method_given_twice_and_disagreeing_is_an_error_not_a_precedence_puzzle() {
        let mut a = args(&["POST", "o/r/x"]);
        a.method = Some("delete".to_owned());
        let err = method_for(&a, Some("POST".to_owned()), false).expect_err("refuses");
        assert!(err.to_string().contains("disagree"), "{err}");

        // Agreeing in different cases is fine.
        let mut a = args(&["POST", "o/r/x"]);
        a.method = Some("post".to_owned());
        assert_eq!(method_for(&a, Some("POST".to_owned()), false).expect("agrees"), "POST");
    }

    #[test]
    fn the_method_is_inferred_the_way_fjo_api_infers_it() {
        assert_eq!(method_for(&args(&["o/r/x"]), None, false).expect("get"), "GET");
        assert_eq!(method_for(&args(&["o/r/x"]), None, true).expect("post"), "POST");
        let mut a = args(&["o/r/x"]);
        a.input = Some("-".to_owned());
        assert_eq!(method_for(&a, None, false).expect("post"), "POST");
    }

    /// Bug this prevents: a `Location` compared as text, so an instance under a prefix, or one
    /// behind a proxy that adds the host, never had a form's landing page recognised.
    #[test]
    fn a_location_is_read_as_a_path_on_the_instance() {
        for (base, to, path) in [
            ("https://h.test", "/o/r/projects", Some("o/r/projects")),
            ("https://h.test/", "/o/r/projects?a=/b#c", Some("o/r/projects")),
            ("https://h.test/f1", "/f1/o/r", Some("o/r")),
            ("https://h.test/f1", "https://H.test/f1/o/r", Some("o/r")),
            ("https://h.test:3000", "https://h.test:3000/o/r", Some("o/r")),
            // Another application on the host, and other hosts.
            ("https://h.test/f1", "/f10/o/r", None),
            ("https://h.test/f1", "/o/r", None),
            ("https://h.test", "https://h.test.evil.example/o/r", None),
            ("https://h.test", "//evil.example/o/r", None),
            ("https://h.test", "\u{e9}/o/r", None),
        ] {
            assert_eq!(on_instance(base, to), path, "{to} on {base}");
        }
    }

    #[test]
    fn a_rename_is_the_same_route_under_another_name() {
        let named = |from: &str, to: &str| {
            Some(WebAnswer::Moved { from: from.to_owned(), to: to.to_owned(), by_url: false })
        };
        for (from, to, answer) in [
            ("o/r/actions/disable", "n/m/actions/disable", named("o/r", "n/m")),
            ("o/r/projects/3", "o/m/projects/3", named("o/r", "o/m")),
            ("o/-/projects/new", "n/-/projects/new", named("o", "n")),
            // The same place, another route, and no route at all.
            ("o/r/projects/3", "o/r/projects/3", None),
            ("o/r/projects/3", "user/settings/change_password", None),
            ("o/r/projects", "user/login", None),
        ] {
            assert_eq!(moved(from, to, false), answer, "{from} -> {to}");
        }
    }
}
