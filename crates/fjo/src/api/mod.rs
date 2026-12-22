//! Layer 1: `fjo api <endpoint>`, modelled on `gh api`.
//!
//! The escape hatch. Every endpoint on the instance is reachable here whether or not the
//! specification this build was generated from mentions it, which is what makes `fjo` useful
//! against a Forgejo newer than the pinned spec — and what makes it possible to answer "does
//! this instance support X?" without waiting for a release.
//!
//! Deliberate choices, in the order they bite:
//!
//! * **The endpoint is a REST path, and `/api/v1` is optional.** `user`, `/user`, and
//!   `api/v1/user` are the same request. People paste all three out of documentation, and
//!   turning the third into `/api/v1/api/v1/user` would 404 with no hint why.
//! * **`{owner}`, `{repo}`, and `{branch}` are substituted from resolved context**, so
//!   `fjo api 'repos/{owner}/{repo}/pulls'` works inside a clone. Context is resolved only
//!   when a placeholder actually needs it — shelling out to `git` for `fjo api version` would
//!   be pure cost.
//! * **The method is inferred: `GET`, or `POST` once any field is supplied.** That is `gh`'s
//!   rule and it is right far more often than it is wrong; `-X` overrides it.
//! * **Errors go through the runtime's classifier, not through the body.** A 404 becomes the
//!   three-part diagnostic with its remedy, and `-i` is how you see the raw body anyway.

pub mod fields;
pub mod paginate;

use std::borrow::Cow;
use std::io::Write;

use clap::{ArgMatches, Args};
use forgejo_client::{meta, meta_types};
use forgejo_core::error::{Error, ErrorKind, Result, usage};
use forgejo_core::http::{
    Accept, Body, Client, Mime, RawResponse, Redirects, Request, encode, redact,
};
use serde_json::Value;

use crate::cmd::support::{self, machine::Triad};
use crate::global::GlobalOpts;
use crate::output::{self, Pipeline};
use crate::runtime::Runtime;

use fields::Typing;

/// Argument ids, spelled out so the interleaving read in [`ordered_fields`] cannot silently
/// stop matching the derive's generated names.
const ID_RAW_FIELD: &str = "raw-field";
const ID_FIELD: &str = "field";

#[derive(Debug, Clone, Args)]
pub struct ApiArgs {
    /// The endpoint path, e.g. `user`, `repos/{owner}/{repo}/pulls`, `/version`.
    #[arg(value_name = "ENDPOINT")]
    pub endpoint: String,

    /// HTTP method. Inferred as GET, or POST when any field is supplied.
    #[arg(short = 'X', long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Add a string field: `-f title=hi`. Always a JSON string, never a number or a boolean.
    #[arg(short = 'f', long = "raw-field", id = ID_RAW_FIELD, value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,

    /// Add a typed field: `-F draft=true`, `-F milestone=3`, `-F body=@notes.md`, `-F body=@-`.
    #[arg(short = 'F', long = "field", id = ID_FIELD, value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Read the whole request body from a file; `-` reads stdin. Field flags then become query
    /// parameters.
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,

    /// Add a request header: `-H 'Accept: text/plain'`.
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub header: Vec<String>,

    /// Print the response status line and headers before the body.
    #[arg(short = 'i', long)]
    pub include: bool,

    /// With --paginate, return every page wrapped in one JSON array.
    #[arg(long)]
    pub slurp: bool,

    /// Do not print the response body.
    #[arg(long)]
    pub silent: bool,

    /// Print the request and the response status and headers to stderr.
    #[arg(long)]
    pub verbose: bool,
}

/// Entry point from `main`.
///
/// `matches` is the `api` subcommand's own matches, needed for one thing the derive cannot
/// give: the *interleaved* order of `-f` and `-F`, which `labels[]=a labels[]=b` depends on.
pub fn run(globals: &GlobalOpts, args: &ApiArgs, matches: &ArgMatches) -> Result<()> {
    // Everything that can be decided from the command line alone is decided **before** the
    // runtime is built, so a mistyped `--jq`, a field written without an `=`, or a bare `--json`
    // is a usage error rather than `no Forgejo host is set up yet`. Reporting a configuration
    // problem for a typo sends the user to fix the wrong thing.
    let mut stdin = std::io::stdin();
    let parsed = fields::parse(&ordered_fields(args, matches), &mut stdin)?;
    let method = method(args, globals)?;
    let parts = compile_output(globals)?;

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        execute(&rt, globals, args, &parsed, &method, &parts).await
    })
}

/// `-f` and `-F` values in the order they appeared on the command line.
///
/// clap hands each flag back as its own `Vec`, which loses the interleaving. `indices_of` is the
/// only way to recover it, and it matters: `-f 'labels[]' -F 'labels[]=4'` and the reverse mean
/// different things.
fn ordered_fields(args: &ApiArgs, matches: &ArgMatches) -> Vec<(Typing, String)> {
    let mut indexed: Vec<(usize, Typing, String)> = Vec::new();
    for (id, typing, values) in
        [(ID_RAW_FIELD, Typing::Raw, &args.raw_field), (ID_FIELD, Typing::Typed, &args.field)]
    {
        match matches.indices_of(id) {
            Some(idx) => {
                for (i, v) in idx.zip(values) {
                    indexed.push((i, typing, v.clone()));
                }
            }
            // No indices means the argument is absent; fall back to the declared order so this
            // still works if the function is called with hand-built matches.
            None => indexed.extend(values.iter().map(|v| (usize::MAX, typing, v.clone()))),
        }
    }
    indexed.sort_by_key(|(i, _, _)| *i);
    indexed.into_iter().map(|(_, t, v)| (t, v)).collect()
}

async fn execute(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    parsed: &[fields::Field],
    method: &str,
    parts: &Triad,
) -> Result<()> {
    // Fields cannot be a body when the method has no body, and cannot be a body when `--input`
    // already is one. Both cases send them as query parameters — which is what `gh` does, and
    // is the only reading that does not silently discard them.
    let fields_to_query = args.input.is_some() || method == "GET" || method == "HEAD";

    let (path, endpoint_query) = endpoint_path(&args.endpoint, rt, globals)?;
    let mut req = Request::get(path).accept(Accept::Json);
    set_method(&mut req, method)?;
    // An endpoint fjo does not know may be a file, which an instance may keep somewhere else.
    req.redirects = Redirects::Announced(warn_elsewhere);
    req.answers_secret = meta_types::answers_secret(meta::OPS, method, &req.path);

    // Before the `-f`/`-F` fields, so the order on the wire matches the order the user typed.
    for (key, value) in endpoint_query {
        req = req.query(key, value);
    }

    if fields_to_query {
        for (key, value) in fields::to_query(parsed) {
            req = req.query(key, value);
        }
    }

    req.body = match (&args.input, parsed.is_empty(), fields_to_query) {
        (Some(source), _, _) => Body::Json(read_input(source, &mut std::io::stdin())?),
        (None, false, false) => {
            let body = fields::to_body(parsed)?;
            serde_json::to_vec(&body)
                .map(Body::Json)
                .map_err(|e| usage(format!("could not serialise the request body: {e}")))?
        }
        _ => Body::None,
    };

    for h in &args.header {
        let (name, value) = split_header(h)?;
        req = req.header(name, value);
    }

    rt.trace(&format!("{} {}", req.method, redact::url(&request_line(rt.client(), &req))));
    if args.verbose {
        trace_request(rt.client(), &req, &args.header);
    }

    let pipeline = parts.pipeline();

    if globals.paginate {
        return paginated(rt, globals, args, &req, &pipeline).await;
    }
    single(rt, globals, args, req, &pipeline).await
}

/// Said once, however many pages come from there.
fn warn_elsewhere(to: &str) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        crate::cmd::support::warn(&format!(
            "warning: the instance redirected this to {to}; what is printed comes from there, not \
             from the instance (no credential goes with it)"
        ));
    });
}

/// The `--json`/`--jq`/`--template`/`--csv` pipeline for an arbitrary endpoint.
///
/// Layer 1 talks to endpoints this build may know nothing about, so there is no field table to
/// list — and inventing one from the first response would answer a different question than
/// "what can I select?". So a bare `--json` is refused here rather than meaning "everything".
fn compile_output(globals: &GlobalOpts) -> Result<Triad> {
    if globals.json.as_deref() == Some("") {
        // One line, because the renderer restates a `Usage` message as both the headline and
        // the `problem:` fact; a paragraph here would be printed twice.
        let flag = globals.fields_flag();
        return Err(usage(format!(
            "fjo api cannot list fields for arbitrary endpoints. Specify {flag} id,name, inspect with --jq keys, or list fields with `fjo raw GROUP OP {flag}`."
        )));
    }
    Triad::untabled(globals)
}

// ------------------------------------------------------------------------------ one request

async fn single(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    req: Request,
    pipeline: &Pipeline<'_>,
) -> Result<()> {
    // `raw` rather than `value`: it does not turn a non-2xx into an `Err`, which is what lets
    // `-i` print the body the user asked for *and* still exit with a classified code. It is
    // also the only exit that can tell us the content type, and layer 1 does not know in
    // advance whether an endpoint answers with JSON, plain text, or a zip file.
    let resp = rt.client().raw(req.clone()).await?;
    if args.verbose {
        trace_response(&resp);
    }
    let failure = rt.client().classify_raw(&req, &resp).await;

    // On a plain failure the diagnostic already carries the server's message, and printing the
    // body as well would double it. `-i` is the explicit request to see it regardless. Nor is the
    // body of a 404 that means the deletion was done an answer to print.
    if args.include || (failure.is_none() && !resp.gone) {
        let written = write_response(rt, globals, args, pipeline, &req, &resp);
        let answered = || serde_json::from_slice(&resp.body).ok();
        match failure {
            None => return crate::cmd::support::emit::printed(written, answered),
            Some(_) => written?,
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn write_response(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    pipeline: &Pipeline<'_>,
    req: &Request,
    resp: &RawResponse,
) -> Result<()> {
    let dest = output::dest_for(globals.output.as_deref());
    // Everything but a binary body is assembled before the destination is opened: a `--jq` that
    // fails on this document must leave `--output`'s file as it was.
    let mut text = Vec::new();
    if args.include {
        writeln!(text, "HTTP/1.1 {}", resp.status)?;
        for (name, value) in &resp.headers {
            // A response cannot carry our credential, but it can carry a `set-cookie` session
            // token, and `redact` already knows the list.
            writeln!(text, "{name}: {}", redact::header_value(name, value))?;
        }
        writeln!(text)?;
    }

    // A 204, or a HEAD, has nothing to print, and an empty JSON parse would be a confusing
    // "expected value at line 1 column 1".
    let body: &[u8] = if args.silent { &[] } else { &resp.body };
    let mime = Mime::new(resp.header("content-type").unwrap_or_default());
    if body.is_empty() {
        return write_text(&dest, &text, None);
    }

    if mime.is_json() || looks_like_json(body) {
        let value: Value = serde_json::from_slice(body).map_err(|e| {
            Error::new(ErrorKind::Decode {
                pointer: "/".to_owned(),
                expected: e.to_string(),
                body_excerpt: req.quote(body),
            })
        })?;
        pipeline.render(value, &dest.drawn_for(rt.term()), &mut text)?;
        return write_text(&dest, &text, None);
    }

    if pipeline.is_explicit() {
        return Err(usage(format!(
            "response is {mime}, not JSON. Remove {} to print the body.",
            globals.machine_flag()
        )));
    }

    if mime.is_text() {
        // Verbatim, with no trailing newline added: `fjo api repos/o/r/raw/README` is how you
        // fetch a file, and "helpfully" appending a byte corrupts it.
        return write_text(&dest, &text, Some((body, rt.term())));
    }

    // On a terminal the head is shown even when the body is then refused; in a file the two are
    // one write.
    if dest == output::Dest::Stdout {
        write_text(&dest, &std::mem::take(&mut text), None)?;
    }
    let mut out = output::open_body(mime.as_str(), &dest, rt.term(), globals.force)?;
    out.write_all(&text)?;
    out.write_all(body)?;
    Ok(out.finish()?)
}

/// `head`, then `body` as server text, on `dest`.
fn write_text(
    dest: &output::Dest,
    head: &[u8],
    body: Option<(&[u8], &output::Term)>,
) -> Result<()> {
    let mut out = output::open_dest(dest)?;
    out.write_all(head)?;
    if let Some((body, term)) = body {
        out = output::server_text(out, term);
        out.write_all(body)?;
    }
    Ok(out.flush()?)
}

// -------------------------------------------------------------------------------- pagination

async fn paginated(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    req: &Request,
    pipeline: &Pipeline<'_>,
) -> Result<()> {
    if args.include {
        return Err(usage(
            "--include shows one response's status and headers, and --paginate makes several \
             requests; use one or the other"
                .to_owned(),
        ));
    }

    let walked = paginate::walk(rt.client(), req, globals.limit).await?;
    rt.trace(&format!(
        "paginate: {} item(s) over {} page(s); stopped because {}",
        walked.items,
        walked.pages.len(),
        walked.stopped
    ));

    let dest = output::dest_for(globals.output.as_deref());
    output::write_rendered(&dest, |out| {
        let term = dest.drawn_for(rt.term());
        if args.silent {
            return Ok(());
        }
        // CSV is one table, so every page's items go under one header — with or without
        // `--slurp`, whose array-of-pages shape has no CSV form.
        if pipeline.encoding == output::Encoding::Csv {
            return pipeline.render(paginate::flatten(walked.pages), &term, out);
        }
        if args.slurp {
            // One document: an array whose elements are the pages. `gh --slurp` does the same,
            // and it is the shape that survives `--jq 'add'`.
            return pipeline.render(Value::Array(walked.pages), &term, out);
        }
        // One document per page, matching `gh --paginate`. The pipeline is reused, not rebuilt,
        // so a `--jq` expression is compiled once for a hundred pages.
        walked.pages.into_iter().try_for_each(|page| pipeline.render(page, &term, out))
    })
}

// ------------------------------------------------------------------------ request assembly

/// The method this invocation sends: what the request is built with, and what decides whether a
/// dry run treats it as a read ([`crate::cmd::policy::Effect::of`]).
pub fn method(args: &ApiArgs, globals: &GlobalOpts) -> Result<String> {
    let any_field = !args.raw_field.is_empty() || !args.field.is_empty();
    method_for(args, any_field && !globals.paginate)
}

/// GET, or POST once any field was supplied; `-X` wins over both.
///
/// One deliberate departure from `gh`: `any_field` is passed as `false` when `--paginate` is set,
/// so `fjo api repos/o/r/issues -f state=open --paginate` stays a GET with `state` in the query
/// string. `gh` would infer POST there and send the *same write* once per page. Nothing that
/// works under `gh` behaves differently here; only a command that would have been a surprising
/// write becomes the read the user meant. An explicit `-X POST --paginate` is still honoured.
///
/// Returned as a `String` rather than an `http::Method` because that type is not nameable from
/// this crate — see [`set_method`].
fn method_for(args: &ApiArgs, any_field: bool) -> Result<String> {
    if let Some(m) = &args.method {
        let upper = m.trim().to_ascii_uppercase();
        // Validate here, so `-X 'not a method'` is a usage error rather than a request nobody
        // can explain. `set_method` re-parses; the cost is one 6-byte comparison.
        set_method(&mut Request::get("/"), &upper)?;
        return Ok(upper);
    }
    // `--input` is a body, and a body on a GET is a request most servers ignore silently.
    if any_field || args.input.is_some() {
        return Ok("POST".to_owned());
    }
    Ok("GET".to_owned())
}

/// Set a request's method by name.
///
/// `http::Method` is not a direct dependency of `fjo`, so the type cannot be *named* here — but
/// it can be inferred from the field being assigned, and its `FromStr` accepts any valid HTTP
/// token. That keeps every method reachable (including `HEAD` and any extension a proxy wants)
/// without `fjo` taking a dependency purely to spell one type.
pub(crate) fn set_method(req: &mut Request, name: &str) -> Result<()> {
    req.method = name.parse().map_err(|_| usage(format!("{name:?} is not an HTTP method")))?;
    Ok(())
}

/// The endpoint as a path relative to `/api/v1`, with placeholders filled in, plus any query
/// the endpoint carried.
///
/// # A typed query has to leave the path
///
/// `repos/o/r/issues?limit=100` used to become [`Request::path`] whole, `?` and all. Nothing
/// downstream looks inside `path` for a query: [`Request::has_query`] inspects only the
/// structured list, so `paginate::walk`'s opt-out saw no `limit`, sent its own, and `url_for`
/// pushed a second `?` onto a URL that already had one —
/// `/api/v1/repos/o/r/issues?limit=100?limit=50&page=2`. Neither limit survives that.
///
/// Splitting here — after [`substitute`], whose values go through [`encode::seg`] and so cannot
/// contribute a `?` of their own — puts the pairs where `set_query`, `has_query`, and
/// [`encode::query_string`] all read the same one list.
fn endpoint_path(
    endpoint: &str,
    rt: &Runtime,
    globals: &GlobalOpts,
) -> Result<(String, Vec<(String, String)>)> {
    refuse_a_url(endpoint)?;
    let substituted = substitute(endpoint, rt, globals)?;
    let trimmed = substituted.trim();
    if trimmed.is_empty() {
        return Err(usage("the endpoint is empty; try `fjo api version`".to_owned()));
    }
    let (path, query) = match trimmed.split_once('?') {
        Some((path, qs)) => (path, split_query(qs)?),
        None => (trimmed, Vec::new()),
    };
    let path = strip_api_prefix(path);
    // A repository written out is on the checkout's host as well as one filled in.
    if path.trim_start_matches('/').starts_with("repos/") {
        rt.repository_host()?;
    }
    Ok((path, query))
}

/// A usage error for an endpoint written as a URL (`https://host/api/v1/user`, `//host/…`).
///
/// The endpoint is a path on the instance `--host` picks, so a URL would be sent as a path under
/// `/api/v1`, its host and any credentials in it quoted back in the failure. It is refused
/// before anything is sent, and quoted with its credentials masked.
fn refuse_a_url(endpoint: &str) -> Result<()> {
    let path = endpoint.split_once('?').map_or(endpoint, |(path, _)| path);
    if !forgejo_core::types::written_as_url(path) {
        return Ok(());
    }
    Err(usage(format!(
        "{:?} is a URL, and `fjo api` takes a path on the instance, such as `fjo api user` or \
         `fjo api repos/{{owner}}/{{repo}}`; pick the instance with --host",
        redact::typed(endpoint)
    )))
}

/// The `k=v&k=v` half of a typed endpoint, decoded.
///
/// Decoded, not copied verbatim, because the pairs are re-encoded by [`encode::query_string`] on
/// the way out: handing it the raw `a%20b` would emit `a%2520b`, a search for the six characters
/// the user escaped rather than the two they meant. See [`encode::decode_query`] for what that
/// round trip does and does not preserve.
///
/// A bare `k` with no `=` is a present-but-empty parameter (`?draft&state=open`), which is how
/// every server reads it — dropping it would silently discard a flag the user typed.
fn split_query(qs: &str) -> Result<Vec<(String, String)>> {
    let decode = |s: &str| {
        encode::decode_query(s).map(Cow::into_owned).ok_or_else(|| {
            usage(format!(
                "{s:?} in the endpoint's query is not valid UTF-8 once its %-escapes are decoded"
            ))
        })
    };
    qs.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode(k)?, decode(v)?))
        })
        .collect()
}

/// A leading `/` is optional and a leading `/api/v1` is redundant.
///
/// The client always prefixes `/api/v1`, so a path that already carries one must lose it here or
/// become `/api/v1/api/v1/…` — which 404s every request pasted out of API documentation, with
/// nothing in the message to say why.
fn strip_api_prefix(endpoint: &str) -> String {
    let rest = endpoint.trim().trim_start_matches('/');
    let rest = match rest.strip_prefix("api/v1/") {
        Some(after) => after,
        None if rest == "api/v1" => "",
        None => rest,
    };
    format!("/{rest}")
}

/// Replace `{owner}`, `{repo}`, and `{branch}`.
///
/// Values are percent-encoded as path segments on the way in: an owner is a single segment, and
/// a repository whose name contains a `/` (rejected by Forgejo, but reachable through `-R`)
/// would otherwise silently address a different route.
fn substitute(endpoint: &str, rt: &Runtime, globals: &GlobalOpts) -> Result<String> {
    use support::resolve::{current_branch, current_branch_of};
    let unclosed = || usage(format!("{endpoint:?} has an unclosed '{{'"));
    encode::fill_placeholders(endpoint, unclosed, |name| {
        let value = match name {
            "owner" => rt.repo(globals)?.slug.owner.clone(),
            "repo" => rt.repo(globals)?.slug.name.clone(),
            "branch" => {
                let instead = "the branch in the path instead of {branch}";
                // A path that spells its repository out does not ask which one this is.
                if endpoint.contains("{owner}") || endpoint.contains("{repo}") {
                    current_branch_of(rt.git(), rt.repo(globals)?, instead)?
                } else {
                    current_branch(rt.git(), instead)?
                }
            }
            other => {
                return Err(usage(format!(
                    "{{{other}}} is not a placeholder fjo substitutes; \
                     it knows {{owner}}, {{repo}}, and {{branch}}"
                )));
            }
        };
        Ok(encode::seg(&value)?.into_owned())
    })
}

fn read_input(source: &str, stdin: &mut dyn std::io::Read) -> Result<Vec<u8>> {
    if source == "-" {
        return support::read_stdin_bytes("--input -", stdin);
    }
    std::fs::read(source).map_err(|e| usage(format!("--input {source}: {e}")))
}

fn split_header(spec: &str) -> Result<(String, String)> {
    let Some((name, value)) = spec.split_once(':') else {
        return Err(usage(format!("{spec:?} is not a header; write it as 'Name: value'")));
    };
    let name = name.trim();
    if name.is_empty() {
        return Err(usage(format!("{spec:?} has no header name before the ':'")));
    }
    Ok((name.to_owned(), value.trim().to_owned()))
}

// ---------------------------------------------------------------------------------- tracing

/// The absolute URL, for a trace line. Assembled here rather than read off the request because
/// [`Client`] builds it privately and only exposes the base.
fn request_line(client: &Client, req: &Request) -> String {
    let mut url = format!("{}{}", client.api_base(), req.path);
    let qs = encode::query_string(req.query.iter().map(|(k, v)| (k.as_ref(), v.as_str())));
    if !qs.is_empty() {
        url.push('?');
        url.push_str(&qs);
    }
    url
}

/// `--verbose`'s request half.
///
/// Only the headers *we* were asked to add are shown, and they go through
/// [`redact::header_value`]. The credential headers — `Authorization`, `Sudo`,
/// `X-FORGEJO-OTP` — are attached inside the client and are not visible here at all, which is
/// the strongest form of "the token cannot leak into `--verbose` output": there is nothing to
/// redact because there is nothing to see.
fn trace_request(client: &Client, req: &Request, headers: &[String]) {
    support::warn(&format!("> {} {}", req.method, redact::url(&request_line(client, req))));
    for h in headers {
        if let Some((name, value)) = h.split_once(':') {
            let value = redact::header_value(name.trim(), value.trim());
            support::warn(&format!("> {}: {value}", name.trim()));
        }
    }
    support::warn(">");
}

fn trace_response(resp: &RawResponse) {
    support::warn(&format!("< HTTP/1.1 {}", resp.status));
    for (name, value) in &resp.headers {
        support::warn(&format!("< {name}: {}", redact::header_value(name, value)));
    }
    support::warn("<");
}

/// A body whose first non-space byte is `{` or `[` is JSON whatever the header said.
///
/// Forgejo answers a few endpoints with `text/plain` and a JSON body, and one with no
/// `Content-Type` at all. Sniffing here means `--jq` works on them instead of failing with
/// "the response is text/plain, not JSON".
fn looks_like_json(body: &[u8]) -> bool {
    matches!(body.iter().find(|b| !b.is_ascii_whitespace()), Some(b'{' | b'['))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches, Parser};

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        api: ApiArgs,
    }

    fn parse(words: &[&str]) -> (ApiArgs, ArgMatches) {
        let m = Harness::command().try_get_matches_from(words).unwrap_or_else(|e| panic!("{e}"));
        let h = Harness::from_arg_matches(&m).unwrap();
        (h.api, m)
    }

    /// Bug this prevents: `fjo api https://user:pass@host/api/v1/user` sent as the path
    /// `/api/v1/https://user:pass@host/…` to the configured host, and the password printed back
    /// in the connection failure. A URL is refused before anything is sent, quoted masked.
    #[test]
    fn an_endpoint_written_as_a_url_is_refused_masked() {
        for url in [
            "https://user:pass@h/api/v1/user",
            "//user:pass@h/api/v1/user",
            " //user:pass@h/user?x=1",
        ] {
            let e = refuse_a_url(url).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{url}: {e}");
            assert!(!e.to_string().contains("pass@"), "{url}: {e}");
            assert!(e.to_string().contains("--host"), "{url}: {e}");
        }
        // A query may carry a URL as a value; the path is what must not be one.
        for path in ["user", "/user", "repos/o/r/issues?next=https://h/x"] {
            refuse_a_url(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    /// A placeholder filled with a dot segment would climb out of the route the user wrote:
    /// `repos/{owner}/{repo}` with a repository spelled `%2e%2e` is `repos/o/..` to a server or
    /// proxy that decodes it, which is `repos`. It is refused before anything is sent, as a
    /// usage error.
    #[test]
    fn a_placeholder_filled_with_a_dot_segment_sends_nothing() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for repo in ["o/%2e%2e", "o/%2E.", "%2e/r", "o/%252e%252e", "o/..;"] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(204, "")));
            let argv = ["api", "-X", "DELETE", "repos/{owner}/{repo}", "-R", repo];
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout)
                .expect_err("a dot segment");
            assert_eq!(e.exit_code(), 2, "{repo}: {e}");
            assert!(e.to_string().contains("request path"), "{repo}: {e}");
            assert!(fake.calls().is_empty(), "{repo}: {:?}", fake.calls());
        }
    }

    /// Bug this prevents: a new token quoted by the error about an answer to `fjo api` that could
    /// not be read, which the commands and `fjo raw` never do.
    #[test]
    fn an_answer_with_a_new_token_is_not_quoted() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for (status, body) in [(201, r#"{"sha1":"s3cret""#), (418, "made s3cret")] {
            for path in ["users/ada/tokens", "/api/v1//users/ada/%74okens/", "users/ada/tokens?a=b"]
            {
                let answer = Canned::json(status, body);
                let fake = Arc::new(FakeTransport::new().fallback(answer));
                let argv = ["api", "-X", "POST", path, "-f", "name=ci"];
                let e = testing::run_argv(&argv, fake, testing::checkout).expect_err("unreadable");
                let said = format!("{e:?}");
                assert!(!said.contains("s3cret"), "{path}: {said}");
                assert!(said.contains("can hold a credential"), "{path}: {said}");
            }
        }
        let fake = FakeTransport::new().fallback(Canned::json(418, "no such thing"));
        let e = testing::run_argv(&["api", "version"], Arc::new(fake), testing::checkout);
        assert!(format!("{e:?}").contains("no such thing"), "{e:?}");
    }

    #[test]
    fn the_api_v1_prefix_is_optional_and_never_doubled() {
        // A path pasted out of API documentation already carries `/api/v1`; appending a second
        // one 404s every such request with no clue why.
        for input in ["user", "/user", "api/v1/user", "/api/v1/user", " user "] {
            assert_eq!(strip_api_prefix(input), "/user", "for {input}");
        }
        assert_eq!(strip_api_prefix("api/v1"), "/");
        // A path that merely *starts* with those letters is not the prefix.
        assert_eq!(strip_api_prefix("api/v1beta/x"), "/api/v1beta/x");
    }

    fn client() -> Client {
        use forgejo_core::http::transport::{Canned, FakeTransport};
        forgejo_core::http::Client::builder(
            "https://git.example.org",
            forgejo_core::http::Auth::None,
        )
        .transport(std::sync::Arc::new(FakeTransport::new().fallback(Canned::json(200, "[]"))))
        .build()
        .unwrap()
    }

    /// Build the request the way [`execute`] does, minus everything that needs a runtime.
    fn request_for(endpoint: &str) -> Request {
        let (path, query) = match endpoint.split_once('?') {
            Some((p, qs)) => (strip_api_prefix(p), split_query(qs).unwrap()),
            None => (strip_api_prefix(endpoint), Vec::new()),
        };
        let mut req = Request::get(path);
        for (k, v) in query {
            req = req.query(k, v);
        }
        req
    }

    /// Bug this prevents: a query typed into the endpoint became part of `Request::path`
    /// wholesale, `?` and all. `has_query` only ever inspects the structured list, so
    /// `paginate::walk`'s `if base.has_query("limit")` opt-out read false, the paginator added
    /// its own paging, and `url_for` pushed a second `?` onto a URL that already had one:
    ///
    ///     /api/v1/repos/o/r/issues?limit=100?limit=50&page=2
    ///
    /// Two `?` means everything after the first is one opaque parameter value, so neither limit
    /// is honoured. The walk still terminated on the `Link` header, which is why this survived a
    /// passing integration test.
    #[test]
    fn a_query_typed_into_the_endpoint_does_not_collide_with_the_paginators() {
        let req = request_for("repos/o/r/issues?limit=100&state=open");
        assert_eq!(req.path, "/repos/o/r/issues", "the query must leave the path");
        assert!(req.has_query("limit"), "the paginator's opt-out reads this, and read false");
        assert!(req.has_query("state"));

        let url = request_line(&client(), &req);
        assert_eq!(url.matches('?').count(), 1, "malformed URL: {url}");
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?limit=100&state=open");

        // And `set_query` now *replaces* rather than appending a rival, which is the property
        // that makes the paginator's own `limit`/`page` unambiguous.
        let mut paged = req;
        paged.set_query("limit", 50);
        paged.set_query("page", 2);
        let url = request_line(&client(), &paged);
        assert_eq!(url.matches('?').count(), 1, "malformed URL: {url}");
        assert_eq!(url.matches("limit=").count(), 1, "two limits: {url}");
    }

    /// A user's `%`-escape must not be re-escaped on its way back out: `?q=a%20b` is a search
    /// for `a b`, and `q=a%2520b` searches for the six characters they typed to avoid it.
    #[test]
    fn a_percent_escape_in_the_endpoint_is_not_double_encoded() {
        let url = request_line(&client(), &request_for("repos/o/r/issues?q=a%20b&t=c%2B%2B"));
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?q=a%20b&t=c%2B%2B");

        // A bare key is a present-but-empty parameter, which is how a server reads it; dropping
        // it would silently discard a flag the user typed.
        let url = request_line(&client(), &request_for("repos/o/r/issues?draft&state=open"));
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?draft=&state=open");

        // An escape that is not UTF-8 has no `String` form, so it is a usage error rather than
        // a silently mangled search term.
        assert!(split_query("q=%FF").is_err());
    }

    #[test]
    fn the_method_is_get_until_a_field_appears() {
        let (args, _) = parse(&["fjo", "user"]);
        assert_eq!(method_for(&args, false).unwrap(), "GET");
        // A field means the user is sending something, and sending something means POST.
        assert_eq!(method_for(&args, true).unwrap(), "POST");

        let (args, _) = parse(&["fjo", "user", "-X", "delete"]);
        assert_eq!(method_for(&args, true).unwrap(), "DELETE");

        let (args, _) = parse(&["fjo", "user", "--input", "-"]);
        assert_eq!(method_for(&args, false).unwrap(), "POST");

        let (args, _) = parse(&["fjo", "user", "-X", "SLURP"]);
        assert!(method_for(&args, false).is_ok(), "an extension method is not our business");
        let (args, _) = parse(&["fjo", "user", "-X", "not a method"]);
        assert_eq!(method_for(&args, false).unwrap_err().exit_code(), 2);
    }

    /// Bug this prevents: reading `-f` and `-F` as two separate lists, so
    /// `-F 'labels[]=1' -f 'labels[]'` clears the list the user just built.
    #[test]
    fn interleaved_field_flags_keep_their_command_line_order() {
        let (args, m) = parse(&["fjo", "x", "-F", "a=1", "-f", "b=2", "-F", "c=3"]);
        let specs = ordered_fields(&args, &m);
        assert_eq!(
            specs,
            vec![
                (Typing::Typed, "a=1".to_owned()),
                (Typing::Raw, "b=2".to_owned()),
                (Typing::Typed, "c=3".to_owned()),
            ]
        );
    }

    #[test]
    fn headers_are_split_on_the_first_colon_only() {
        assert_eq!(
            split_header("Accept: application/vnd.x; q=1").unwrap(),
            ("Accept".to_owned(), "application/vnd.x; q=1".to_owned())
        );
        assert!(split_header("Accept").is_err());
        assert!(split_header(": nope").is_err());
    }

    #[test]
    fn a_json_body_is_sniffed_when_the_header_lies() {
        assert!(looks_like_json(b"  {\"a\":1}"));
        assert!(looks_like_json(b"[1]"));
        assert!(!looks_like_json(b"# heading"));
        assert!(!looks_like_json(b""));
    }

    /// Bare `--json` cannot list fields for an arbitrary endpoint, and the message has to say
    /// what to do instead rather than just refusing.
    #[test]
    fn bare_json_on_layer_one_explains_the_alternatives() {
        let globals = GlobalOpts { json: Some(String::new()), ..GlobalOpts::default() };
        let e = compile_output(&globals).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("--jq"), "{msg}");
        assert!(msg.contains("fjo raw"), "{msg}");
        assert_eq!(e.exit_code(), 2);
    }

    /// Bug this prevents: `fjo api … --paginate --csv` writing a header row per page, and
    /// `--slurp --csv` failing on its array of arrays.
    #[test]
    fn paginated_csv_is_one_table_under_one_header() {
        let pages = vec![
            serde_json::json!([{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]),
            serde_json::json!([{"id": 3, "name": "c"}]),
        ];
        let fields = vec!["id".to_owned(), "name".to_owned()];
        let mut buf = Vec::new();
        Pipeline::new()
            .fields(Some(&fields))
            .encoding(output::Encoding::Csv)
            .render(paginate::flatten(pages), &output::Term::piped(), &mut buf)
            .unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "id,name\n1,a\n2,b\n3,c\n");
    }

    #[test]
    fn a_json_field_list_is_split_and_trimmed() {
        let globals = GlobalOpts { json: Some(" id , name ,".to_owned()), ..GlobalOpts::default() };
        let parts = compile_output(&globals).unwrap();
        assert_eq!(parts.pipeline().fields, Some(&["id".to_owned(), "name".to_owned()][..]));
    }
}
