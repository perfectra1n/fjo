//! HTTP status + body → [`ErrorKind`].
//!
//! # Never swallow a server message
//!
//! Forgejo's error bodies come in at least four shapes, and which one you get depends on the
//! handler rather than on the status code:
//!
//! ```text
//! {"message": "…", "url": "…"}                   the APIError shape, most common
//! {"errors": ["…", "…"]}                          bulk validation
//! {"title": ["can't be blank"], "body": [ … ]}    a field map
//! <html>…</html>                                  the route does not exist at all
//! ```
//!
//! [`parse_body`] tries all of them, and when none matches it keeps the raw bytes so the
//! renderer can print them verbatim under `server says:`. That fallback is not a nicety. `tea`'s
//! single worst UX bug is printing `failed to merge PR, is it still open?` for *every* merge
//! refusal while discarding the server's actual reason — which might have been "the base branch
//! has protected-branch checks pending" or "you are not a reviewer". A message we do not
//! understand is still the only person in the conversation who knows what went wrong.
//!
//! The shapes **mix**, which is the part that is easy to get wrong. `PUT /repos/{o}/{r}/topics`
//! answers a bad topic name with
//!
//! ```text
//! {"invalidTopics": ["Bad Topic"], "message": "Topic names are invalid"}
//! ```
//!
//! — an envelope *and* a field map in one object. Recognising `message` and stopping there
//! leaves the user with "the server rejected the values in this request" and no idea which
//! value, which is the same bug as `tea`'s wearing a better hat. So the field-map pass runs in
//! two modes: on its own when the body has no envelope keys at all, and **alongside** an
//! envelope, harvesting only the keys the envelope does not claim. `invalidTopics` survives
//! either way.
//!
//! # 405 is a refusal at least as often as it is a missing route
//!
//! `405 Method Not Allowed` reads like "this instance has a different API shape", and sometimes
//! it is. But Forgejo also answers a *refused operation* with it: `PUT /pulls/{n}/merge` on a
//! closed, draft, behind-its-base, or check-blocked pull request is a 405 whose body says
//! exactly which. Mapping every 405 to [`ErrorKind::RouteNotFound`] throws that body away by
//! construction — the variant has nowhere to put it. So a 405 that carries a readable message
//! becomes [`ErrorKind::StateConflict`], which prints it; only an HTML or empty-bodied 405 is
//! read as a missing route, the same test `classify_404` already applies.
//!
//! # The 404 problem
//!
//! A `404` from this API is genuinely ambiguous, and the three explanations have nothing in
//! common: the inner resource is missing, the repository is missing (or private, or on another
//! host), or the *endpoint* does not exist on this instance. Guessing wrong sends the user to
//! debug the wrong thing. So classification takes a [`RepoProbe`] result: the client fires one
//! cheap `GET /repos/{owner}/{repo}` before classifying, which collapses the first two cases
//! into a definite answer, and an HTML body or an unrecognised route root identifies the third.
//!
//! There is a **fourth** case, and it looks like the first until you notice the path. A 404 on a
//! *collection* — `POST /repos/{o}/{r}/pulls` — names no object, so no object in it can be the
//! one that is missing: what 404'd is something the request *referred to*, which for a
//! `pr create` is the head branch. `resource_of` returns an empty identifier there, and reading
//! that as an object is what produced "that pull request does not exist … the identifier is what
//! is wrong" for a user who was creating one, alongside an invitation to go and list the pull
//! requests. The identifier stays empty and the renderer reports the collection.
//!
//! Which is also where the rule at the top of this module bit hardest for longest. Forgejo
//! answers exactly that request with
//!
//! ```text
//! ["could not find 'no-such-branch' to be a commit, branch or tag…"]
//! ```
//!
//! — a bare array, the third body shape, and the only thing in the whole response that knows what
//! went wrong. It was discarded **by construction**: neither [`ErrorKind::ResourceNotFound`] nor
//! [`ErrorKind::RepoNotFound`] had a field to put it in. Both do now, filled by
//! `not_found_message`, which drops a body only when it restates the status code — so
//! `server says: Not Found` never takes up a line and `could not find 'no-such-branch'…` always
//! does.

use std::borrow::Cow;

use http::HeaderMap;

use super::{BasicRefusal, ErrorKind, FieldError, Resource};
use crate::http::redact;
use crate::types::RepoSlug;
use crate::types::scope::{Access, Scope};

/// How much of an unparseable body to keep. Enough to recognise a Go panic or an nginx error
/// page; not enough to fill a terminal with a minified HTML document.
const EXCERPT: usize = 400;

/// The outcome of the one cheap `GET /repos/{owner}/{repo}` probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoProbe {
    /// Not asked — probing was disabled, or the probe itself failed. Classification then has to
    /// fall back to the honest, ambiguous message, and — this is the part that is easy to lose —
    /// it must say the repository was *not checked* rather than that it was not found. That is
    /// what [`ErrorKind::RepoNotFound::probed`] carries; collapsing this into
    /// [`RepoProbe::Missing`] made the two produce identical wording, so a never-checked 404
    /// claimed knowledge nobody had.
    #[default]
    NotAttempted,
    /// The repository is there, so only the inner resource is missing.
    Exists,
    /// The repository 404s too.
    Missing,
}

/// What a request presented to say who it is from, as a `401` to it is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Presented {
    /// Nothing: a `401` asks to log in.
    #[default]
    Nothing,
    /// A token, or an OAuth session: a `401` rejects it.
    Token,
    /// The signature of an SSH key. Forgejo treats one it does not accept as nothing, so a `401`
    /// is all that says so.
    Signature,
    /// A login and password, with a two-factor code or without. A `401` is about them, never
    /// about a token.
    Password { with_otp: bool },
}

/// What Forgejo's 401 to a login and password is about, by its message
/// (`services/auth/method/basic.go`). One 401 can join the refusals of several methods, so the
/// words are looked for anywhere in it.
fn password_refused(msg: &str, with_otp: bool, host: String) -> ErrorKind {
    let m = msg.to_ascii_lowercase();
    let reason = if m.contains("basic authorization is not allowed while") {
        BasicRefusal::SecurityKeyEnrolled
    } else if m.contains("invalid provided otp") {
        if !with_otp {
            return ErrorKind::TwoFactorRequired { host };
        }
        BasicRefusal::InvalidOtp
    } else if m.contains("basic authentication by username & password is disabled") {
        BasicRefusal::Disabled
    } else {
        BasicRefusal::NotAccepted
    };
    ErrorKind::BasicAuthRefused { host, reason, server_message: non_empty(msg) }
}

/// Everything classification needs that is not in the response itself.
#[derive(Debug, Clone, Default)]
pub struct ClassifyCtx {
    pub host: String,
    pub method: String,
    /// The request's route under the API root, `/repos/o/r/pulls/5`: without `/api/v1` and the
    /// path an instance may be served under, which only the client can tell from the rest. A
    /// repository or a file may be called `api/v1` too.
    pub path: String,
    /// What the request presented. Decides what a `401` is: `NotAuthenticated`, `TokenRejected`
    /// or `SignatureNotAccepted`, which have completely different remedies.
    pub presented: Presented,
    pub login: Option<String>,
    /// The scope the operation is documented to need — `OpMeta::scope` from the generated
    /// client, which codegen derives from the spec's `tags[0]` plus the HTTP method. Set it with
    /// [`ClassifyCtx::with_op_scope`]; when it is empty, [`infer_scope`] re-derives the same rule
    /// from the method and path, which agrees with codegen for every ordinary route and guesses
    /// for the odd ones.
    ///
    /// This names the scope in an `InsufficientScope` message. It deliberately does **not**
    /// decide whether a 403 *is* a scope problem — see the 403 arm of [`classify`].
    pub needed_scope: Vec<String>,
    /// The token's actual scopes, if they are somehow known. Forgejo does not report them, so
    /// this is almost always `None` and the renderer says so instead of guessing.
    pub have_scopes: Option<Vec<String>>,
    /// Where to create a token. `{web_base}/user/settings/applications`.
    pub settings_url: String,
    /// From `/nodeinfo`, for a `RouteNotFound` message. Display only.
    pub instance: Option<String>,
    pub repo_probe: RepoProbe,
    /// What was being uploaded, for a `413`.
    pub uploading: Option<String>,
    /// The answer can hold a credential: see [`crate::http::Request::answers_secret`]. A refusal
    /// then says what its known fields say, and any other body stays unquoted.
    pub answers_secret: bool,
}

impl ClassifyCtx {
    /// Record the scope codegen says this operation needs.
    ///
    /// Takes `Option<&str>` because that is exactly the shape of `OpMeta::scope` in the generated
    /// client (`Option<&'static str>`), so the call site is `cctx.with_op_scope(meta.scope)` with
    /// no massaging and no `unwrap_or_default`. `None` and `Some("")` both leave the field empty,
    /// which falls back to [`infer_scope`].
    #[must_use]
    pub fn with_op_scope(mut self, scope: Option<&str>) -> Self {
        self.needed_scope = scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default();
        self
    }

    /// The scope to *name* in a message: what was recorded, or the inference when nothing was.
    ///
    /// Never empty for a route this client knows how to call, so the `needs:` line in an
    /// `InsufficientScope` rendering is never blank.
    pub fn scope_to_name(&self) -> Vec<String> {
        if !self.needed_scope.is_empty() {
            return self.needed_scope.clone();
        }
        infer_scope(&self.method, &self.path).into_iter().map(|s| s.to_string()).collect()
    }
}

/// A Forgejo error body, in whatever shape it arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBody {
    pub message: Option<String>,
    pub errors: Vec<String>,
    pub fields: Vec<FieldError>,
    /// The body as text, clipped. Always populated, because this is the fallback that keeps the
    /// promise in the module comment.
    pub raw: String,
    pub is_html: bool,
}

impl ServerBody {
    /// The best single sentence available, preferring the most structured source.
    ///
    /// Returns the raw excerpt rather than an empty string when nothing parsed. The renderer
    /// prints this under `server says:` and an empty line there means we threw information away.
    pub fn best_message(&self) -> String {
        if let Some(m) = self.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            return m.to_owned();
        }
        if !self.errors.is_empty() {
            return self.errors.join("; ");
        }
        if !self.fields.is_empty() {
            return self
                .fields
                .iter()
                .map(|f| match &f.field {
                    Some(name) => format!("{name}: {}", f.message),
                    None => f.message.clone(),
                })
                .collect::<Vec<_>>()
                .join("; ");
        }
        // Last resort: whatever bytes arrived. An HTML page is not worth quoting at a user.
        if self.is_html { String::new() } else { self.raw.clone() }
    }

    pub fn is_empty(&self) -> bool {
        self.message.is_none() && self.errors.is_empty() && self.fields.is_empty()
    }
}

/// Parse an error body, trying every shape Forgejo uses.
///
/// Every text in it comes back with the credentials of its URLs masked: a server quotes the
/// address of a mirror or a webhook it could not reach, password and all.
pub fn parse_body(headers: &HeaderMap, body: &[u8]) -> ServerBody {
    let mut said = read_body(headers, body);
    let fields = said.fields.iter_mut().map(|f| &mut f.message);
    for text in said.message.iter_mut().chain(&mut said.errors).chain(fields) {
        if let Cow::Owned(masked) = redact::urls_in_text(text) {
            *text = masked;
        }
    }
    said
}

fn read_body(headers: &HeaderMap, body: &[u8]) -> ServerBody {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_html = content_type.contains("text/html")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html");

    let mut out = ServerBody { raw: excerpt(trimmed), is_html, ..ServerBody::default() };

    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return out;
    };
    let serde_json::Value::Object(map) = v else {
        // A bare JSON string or array. `["a","b"]` does occur.
        if let serde_json::Value::Array(items) = v {
            out.errors = items.iter().filter_map(as_message).collect();
        } else if let serde_json::Value::String(s) = v {
            out.message = Some(s);
        }
        return out;
    };

    // Shape 1: {"message": "…"}.
    if let Some(m) = map.get("message").and_then(as_message) {
        out.message = Some(m);
    }
    // Forgejo occasionally uses `error` or `error_description` (the OAuth handlers do).
    if out.message.is_none() {
        out.message =
            map.get("error_description").or_else(|| map.get("error")).and_then(as_message);
    }

    // Shape 2: {"errors": […]}. Items may be strings, or objects with `message`/`field`.
    if let Some(serde_json::Value::Array(items)) = map.get("errors") {
        for item in items {
            match item {
                serde_json::Value::Object(o) => {
                    let message =
                        o.get("message").and_then(as_message).unwrap_or_else(|| item.to_string());
                    let field = o.get("field").or_else(|| o.get("resource")).and_then(as_message);
                    match field {
                        Some(f) => out.fields.push(FieldError { field: Some(f), message }),
                        None => out.errors.push(message),
                    }
                }
                other => {
                    if let Some(m) = as_message(other) {
                        out.errors.push(m);
                    }
                }
            }
        }
    }

    // Shape 3: a field map. Two modes, because the shapes mix.
    //
    // *Strict*, when nothing envelope-shaped was found: every key must be a field, so a single
    // unusable value disqualifies the whole reading. Being conservative here is what stops
    // `{"message": "..."}` being reported as a complaint about a field called `message`.
    //
    // *Supplementary*, when an envelope was found: the envelope keys are skipped rather than
    // treated as disqualifying, and whatever else is there is harvested. This is the case that
    // `PUT /repos/{o}/{r}/topics` needs — `{"invalidTopics": [...], "message": "..."}` is both
    // shapes at once, and stopping at `message` loses the only part that names the bad value.
    let strict = out.is_empty();
    let mut fields = Vec::new();
    let mut plausible = !map.is_empty();
    for (k, v) in &map {
        if ENVELOPE.contains(&k.as_str()) {
            if strict {
                plausible = false;
                break;
            }
            continue;
        }
        match v {
            serde_json::Value::String(s) if !s.trim().is_empty() => {
                fields.push(FieldError { field: Some(k.clone()), message: s.trim().to_owned() })
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(m) = as_message(item) {
                        fields.push(FieldError { field: Some(k.clone()), message: m });
                    }
                }
            }
            // A nested object, a bool, a number, a null. In strict mode that means this is not a
            // field map at all; alongside an envelope it just means this one key is not a
            // complaint, and the rest still are.
            _ => {
                if strict {
                    plausible = false;
                    break;
                }
            }
        }
    }
    if plausible && !fields.is_empty() {
        out.fields = fields;
    }

    out
}

/// Keys that belong to the error *envelope* rather than to the request, and so are never read as
/// field complaints. `url` and `documentation_url` are pointers back at the API docs; the rest
/// carry the message itself.
const ENVELOPE: &[&str] =
    &["message", "errors", "url", "error", "error_description", "documentation_url"];

fn as_message(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// What an error says for the body of an answer that can hold a credential.
pub const WITHHELD: &str = "(not shown: this answer can hold a credential)";

/// The whole answer of a router that has no such route: Go's own words.
const NO_ROUTE: &str = "404 page not found";

/// The start of a body, for an error that quotes it. Its URLs lose their credentials, and its
/// fields named for a secret their values, before it is cut: in half a userinfo nothing says that
/// it is one.
pub fn excerpt(body: &str) -> String {
    let s = redact::urls_in_text(body.trim());
    let s = &*redact::secrets_in_json(&s);
    if s.chars().count() <= EXCERPT {
        return s.to_owned();
    }
    let head: String = s.chars().take(EXCERPT).collect();
    format!("{head}…")
}

/// Classify a non-2xx response.
pub fn classify(status: u16, headers: &HeaderMap, body: &[u8], ctx: &ClassifyCtx) -> ErrorKind {
    let mut sb = parse_body(headers, body);
    if ctx.answers_secret && !sb.raw.is_empty() && sb.raw != NO_ROUTE {
        sb.raw = WITHHELD.to_owned();
    }
    let msg = sb.best_message();
    let path = route_of(&ctx.path);

    match status {
        // 400: the server could not make sense of the request. Reported as `Validation`
        // because that is the shape of the remedy — fix a value and try again — even though the
        // complaint is about the request rather than a named field.
        400 => ErrorKind::Validation {
            status,
            fields: sb.fields.clone(),
            server_message: validation_message(&sb, &msg),
        },

        401 => {
            if let Presented::Password { with_otp } = ctx.presented {
                return password_refused(&msg, with_otp, ctx.host.clone());
            }
            // `reqBasicAuth`: said to a token however good it is.
            if ctx.presented != Presented::Nothing
                && msg.eq_ignore_ascii_case("auth method not allowed")
            {
                return ErrorKind::PasswordRequired { host: ctx.host.clone() };
            }
            // A 2FA-enabled account using basic auth gets a 401 that says so. Treating it as a
            // rejected token would send the user to regenerate a perfectly good credential.
            if mentions_two_factor(&msg) {
                return ErrorKind::TwoFactorRequired { host: ctx.host.clone() };
            }
            let host = ctx.host.clone();
            match ctx.presented {
                Presented::Nothing => ErrorKind::NotAuthenticated { host },
                Presented::Token | Presented::Password { .. } => ErrorKind::TokenRejected {
                    host,
                    login: ctx.login.clone(),
                    settings_url: ctx.settings_url.clone(),
                },
                Presented::Signature => {
                    ErrorKind::SignatureNotAccepted { host, login: ctx.login.clone() }
                }
            }
        }

        403 => {
            // Prefer scopes the server named — Forgejo's own message often spells them out as
            // `required scope(s): [write:issue]`, which beats any inference we could make.
            let named = scopes_in_message(&msg);

            // **The message decides whether this is a scope problem; `needed_scope` only decides
            // what to call it.** Every operation needs some scope, so once `needed_scope` is
            // populated — which is the whole point of wiring `OpMeta::scope` through — treating a
            // known scope as evidence would report "user is not a collaborator on this
            // repository" as a missing scope and send the user to mint a token that changes
            // nothing.
            if named.is_empty() && !looks_like_scope_problem(&msg) {
                // A 403 that is not about scopes: not a collaborator, org membership required,
                // the instance forbids the action outright. The server message is the whole
                // value here, which is why it is carried verbatim.
                return ErrorKind::Forbidden { server_message: msg };
            }

            // Naming, best source first: what the server said, then the scope codegen recorded
            // for this operation, then inference from the method and path. The last is a guess
            // and the first two are not, which is why it is last.
            let needed = if named.is_empty() { ctx.scope_to_name() } else { named };

            ErrorKind::InsufficientScope {
                host: ctx.host.clone(),
                needed,
                have: ctx.have_scopes.clone(),
                settings_url: ctx.settings_url.clone(),
            }
        }

        404 => classify_404(&sb, path, ctx),

        // 405 reads like "this path exists but not with this method", and sometimes that is what
        // it is. But Forgejo answers a refused *operation* with it too — merging a closed or
        // un-mergeable pull request is a 405 whose body says which — and `RouteNotFound` has
        // nowhere to put a message, so reading every 405 that way discards the only useful part
        // of the response. The body decides: words mean a refusal, an HTML page or silence means
        // the route really is absent.
        405 => {
            if sb.is_html || msg.trim().is_empty() {
                ErrorKind::RouteNotFound {
                    method: ctx.method.clone(),
                    path: redact::url(path).into_owned(),
                    instance: ctx.instance.clone(),
                }
            } else {
                let (kind, id) = named_resource(path);
                ErrorKind::StateConflict {
                    resource: (!id.is_empty()).then(|| format!("{kind} {id}")),
                    // A 405 never states the state; the message does, in prose.
                    state: None,
                    server_message: msg,
                }
            }
        }

        409 => ErrorKind::Conflict { server_message: msg },

        // 413 is Forgejo's quota response. Quotas count LFS objects, packages, and release
        // assets together, so "the repository is small" is not a contradiction.
        413 => ErrorKind::QuotaExceeded { server_message: msg, uploading: ctx.uploading.clone() },

        422 => ErrorKind::Validation {
            status,
            fields: sb.fields.clone(),
            server_message: validation_message(&sb, &msg),
        },

        423 => ErrorKind::Archived {
            slug: repo_slug_of(path).unwrap_or_default(),
            host: ctx.host.clone(),
        },

        429 => ErrorKind::RateLimited {
            host: ctx.host.clone(),
            retry_after: headers
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(crate::http::retry::retry_after),
        },

        500..=599 => ErrorKind::ServerError { status, server_message: msg },

        _ => ErrorKind::UnexpectedStatus {
            status,
            // No complaint is read out of the fields of an answer that is no refusal: they are
            // the answer, a token's `sha1` among them.
            body_excerpt: match &sb.message {
                None if status < 400 || ctx.answers_secret => sb.raw.clone(),
                Some(_) if status < 400 && ctx.answers_secret => sb.raw.clone(),
                _ if msg.is_empty() => sb.raw.clone(),
                _ => msg,
            },
        },
    }
}

fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_owned())
}

/// The `server says:` line for a validation failure, or `None` when it would only repeat the
/// per-field facts printed directly above it.
///
/// This is the one place it is safe to drop part of a server message, and only because every
/// word of it is already on screen: [`ServerBody::best_message`] falls back to joining the field
/// map, so a pure shape-3 body would otherwise print `title: can't be blank` as a fact and then
/// `server says: title: can't be blank` underneath. Anything the fields do *not* already say —
/// a `message`, an `errors` array, an unparseable body — still goes through verbatim.
fn validation_message(sb: &ServerBody, msg: &str) -> Option<String> {
    if sb.message.is_none() && sb.errors.is_empty() && !sb.fields.is_empty() {
        return None;
    }
    non_empty(msg)
}

/// `(Resource::PullRequest, "4212")` for `/repos/o/r/pulls/4212/merge`.
///
/// The same walk [`classify_404`] uses to name a missing object, reused to name the object an
/// operation was refused on. Returns an empty id when the path names no identifiable thing.
fn named_resource(path: &str) -> (Resource, String) {
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["repos", _, _, tail @ ..] => resource_of(REPO_ROUTES, tail),
        _ => resource_of(ROOT_ROUTES, &segs),
    }
}

/// The `server says:` line for a 404, or `None` when the body only restated the status.
///
/// The counterpart of [`validation_message`], and it exists for the same narrow reason: a
/// message is dropped only when printing it would add a line that says "404" a second time.
/// Forgejo's generic miss is `{"message": "The target couldn't be found."}`, which is the status
/// code in a sentence; its *specific* misses are the whole diagnosis —
/// `["could not find 'no-such-branch' to be a commit, branch or tag …"]` names the branch that a
/// `pr create` was missing, and nothing else in the response does.
///
/// The test is an exact match on the whole flattened message, never a substring: "could not
/// find …" contains "not found"'s words and must survive.
///
/// Forgejo's `APIContext.NotFound` puts what is missing in `errors` beside a message that is that
/// sentence or the name of a function: `{"message": "GetUserByName", "errors": ["user does not
/// exist [uid: 0, name: ghost]"]}`. Both are read.
fn not_found_message(sb: &ServerBody) -> Option<String> {
    let msg = sb.best_message();
    let besides = sb.message.as_ref().map_or(&[][..], |_| &sb.errors[..]);
    let said: Vec<&str> = std::iter::once(msg.as_str())
        .chain(besides.iter().map(String::as_str))
        .map(str::trim)
        .filter(|s| !restates_the_status(s))
        .collect();
    (!said.is_empty()).then(|| said.join("; "))
}

/// Whether `msg` says only that something was not found, or nothing at all.
fn restates_the_status(msg: &str) -> bool {
    let flat: String = msg
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace())
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    // Nothing but punctuation survived, so the "message" was an empty envelope — `{}` or `[]`,
    // which `best_message` hands back verbatim as the last-resort raw excerpt.
    if flat.is_empty() {
        return true;
    }
    const RESTATES_THE_STATUS: &[&str] = &[
        "null",
        "not found",
        "notfound",
        "404",
        "404 not found",
        "page not found",
        "the target couldnt be found",
        "the target could not be found",
        "object does not exist",
        "resource not found",
    ];
    RESTATES_THE_STATUS.contains(&flat.as_str())
}

fn classify_404(sb: &ServerBody, path: &str, ctx: &ClassifyCtx) -> ErrorKind {
    // An HTML body means we hit the web router, not the API router: this instance has no such
    // endpoint. That is an *older Forgejo*, not a missing object, and the remedy is completely
    // different — which is why it must not be reported as a missing resource. The API router says
    // the same of a route it does not have, an optional feature's among them, in Go's own words
    // and in plain text; Forgejo's handlers answer in JSON, or with nothing.
    if sb.is_html || sb.raw == NO_ROUTE {
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: redact::url(path).into_owned(),
            instance: ctx.instance.clone(),
        };
    }

    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let server_message = not_found_message(sb);

    if segs.first() == Some(&"repos") && segs.len() >= 3 {
        let slug = format!("{}/{}", segs[1], segs[2]);
        // `/repos/{owner}/{repo}` itself: nothing inner to blame. No probe was fired for this
        // path — probing would only repeat the request that just failed — but the request *is*
        // the probe, and it 404'd, so the repository's absence is established rather than
        // assumed.
        if segs.len() == 3 {
            return ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: true,
                server_message,
            };
        }
        return match ctx.repo_probe {
            // The probe settled it: the repository is there, so only the inner thing is gone.
            //
            // *Unless the path never named one.* `resource_of` returns an empty id,
            // because `POST /repos/{o}/{r}/pulls` ends on the collection — there is no
            // identifier in it to be wrong about. Carrying that empty id through as though it
            // were an object is what told a user creating a pull request that "that pull request
            // does not exist … the identifier is what is wrong", and sent them to
            // `fjo pr list --state all` to look for the thing they were trying to make. The id
            // is left empty on purpose and the renderer reports the collection; `RouteNotFound`
            // would be wrong in the other direction, since both the repository and the endpoint
            // demonstrably exist.
            RepoProbe::Exists => {
                let (kind, id) = resource_of(REPO_ROUTES, &segs[3..]);
                ErrorKind::ResourceNotFound {
                    kind,
                    id,
                    slug: Some(RepoSlug::new(segs[1], segs[2])),
                    org: None,
                    server_message,
                }
            }
            // The probe 404'd too: the repository really is unreachable, ambiguously between
            // missing, private, and wrong host, and the message names all three.
            RepoProbe::Missing => ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: true,
                server_message,
            },
            // Nobody asked. These used to be the same variant *and* the same wording, so a 404
            // whose repository was never checked still announced "could not find the repository
            // perf3ct/fjo" — an assertion on no evidence, which `server_message` then made
            // visibly wrong by printing the server's contradicting sentence underneath it. The
            // variant is the same; `probed: false` is what stops the renderer claiming the
            // check happened.
            RepoProbe::NotAttempted => ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: false,
                server_message,
            },
        };
    }

    // `POST /orgs/acme/teams` ends on a collection, and what is not there is `acme`.
    let Some((kind, id)) = identified(ROOT_ROUTES, &segs) else {
        // Nothing was named, so nothing can be missing: the endpoint must be. That is a route
        // with no identifier in it (`/notifications`) and any path this client would not have
        // sent. (The repository branch above cannot use this reading: there the probe has just
        // proved the repository is served, so the route under it exists too.)
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: redact::url(path).into_owned(),
            instance: ctx.instance.clone(),
        };
    };
    ErrorKind::ResourceNotFound { kind, id, slug: None, org: None, server_message }
}

/// The start of a route, down to the identifier of the object it names, and what that object is.
///
/// `*` is one path segment and `**` is all that are left; the last of them is the identifier. The
/// distinction is not ours to invent: [`crate::http::encode`] draws exactly this line on the way
/// *out*, because a `/` inside a path parameter is either structural or changes which route
/// matches. A route with no `*` names nothing, for a word that stands where an identifier would
/// (`runners/jobs`).
///
/// Written out per route rather than guessed from the words in a path: `wiki/page/Home` is not a
/// wiki page `page`, an attachment of an issue is not a release's, and a label may be called
/// `comments`. A test holds these against every route in the API's specification.
type Route = (&'static str, Resource);

/// The routes below `/repos/{owner}/{repo}/`.
const REPO_ROUTES: &[Route] = &[
    ("actions/artifacts/*", Resource::Other("workflow artifact")),
    ("actions/jobs/*", Resource::Job),
    ("actions/runners/*", Resource::Runner),
    ("actions/runners/jobs", UNNAMED),
    ("actions/runners/registration-token", UNNAMED),
    ("actions/runs/*", Resource::WorkflowRun),
    ("actions/secrets/*", Resource::Secret),
    ("actions/variables/*", Resource::Variable),
    ("actions/workflows/*", Resource::Workflow),
    ("archive/**", Resource::Other("archive")),
    ("branch_protections/*", Resource::BranchProtection),
    ("branches/*", Resource::Branch),
    ("collaborators/*", Resource::Collaborator),
    // Not all that is left: `/commits/{ref}/status` goes on after its `ref`.
    ("commits/*", Resource::Commit),
    ("compare/**", Resource::Other("comparison")),
    ("contents/**", Resource::File),
    ("editorconfig/**", Resource::File),
    ("flags/*", Resource::Other("flag")),
    ("git/blobs/*", Resource::Other("blob")),
    ("git/commits/*", Resource::Commit),
    ("git/notes/*", Resource::Other("note on commit")),
    // `refs/heads/main` is three segments, one ref.
    ("git/refs/**", Resource::Ref),
    ("git/tags/*", Resource::Tag),
    ("git/trees/*", Resource::Other("tree")),
    ("hooks/*", Resource::Webhook),
    ("hooks/git", UNNAMED),
    ("hooks/git/*", Resource::Other("Git hook")),
    ("issues/*", Resource::Issue),
    ("issues/*/assets/*", Resource::Attachment),
    ("issues/*/comments/*", Resource::Comment),
    ("issues/*/labels/*", Resource::Label),
    ("issues/*/subscriptions/*", Resource::User),
    ("issues/*/subscriptions/check", UNNAMED),
    ("issues/*/times/*", Resource::TrackedTime),
    ("issues/comments", UNNAMED),
    ("issues/comments/*", Resource::Comment),
    ("issues/comments/*/assets/*", Resource::Attachment),
    ("issues/pinned", UNNAMED),
    ("keys/*", Resource::Key),
    ("labels/*", Resource::Label),
    ("media/**", Resource::File),
    ("milestones/*", Resource::Milestone),
    ("pulls/*", Resource::PullRequest),
    ("pulls/*/reviews/*", Resource::Review),
    ("pulls/*/reviews/*/comments/*", Resource::ReviewComment),
    ("pulls/pinned", UNNAMED),
    ("push_mirrors/*", Resource::PushMirror),
    ("raw/**", Resource::File),
    ("releases/*", Resource::Release),
    ("releases/*/assets/*", Resource::Asset),
    ("releases/tags/*", Resource::Tag),
    ("statuses/*", Resource::Commit),
    ("sync_fork/*", Resource::Branch),
    ("tag_protections/*", Resource::TagProtection),
    ("tags/*", Resource::Tag),
    ("teams/*", Resource::Team),
    ("times/*", Resource::User),
    ("topics/*", Resource::Topic),
    ("wiki/page/*", Resource::WikiPage),
    ("wiki/revisions/*", Resource::WikiPage),
];

/// Every other route.
const ROOT_ROUTES: &[Route] = &[
    ("activitypub/repository-id/*", REPOSITORY),
    ("activitypub/user-id/*", Resource::User),
    ("activitypub/user-id/*/activities/*", Resource::Other("activity")),
    ("admin/actions/runners/*", Resource::Runner),
    ("admin/actions/runners/jobs", UNNAMED),
    ("admin/actions/runners/registration-token", UNNAMED),
    ("admin/cron/*", Resource::Other("cron task")),
    ("admin/hooks/*", Resource::Webhook),
    ("admin/quota/groups/*", Resource::Other("quota group")),
    ("admin/quota/groups/*/rules/*", Resource::Other("quota rule")),
    ("admin/quota/groups/*/users/*", Resource::User),
    ("admin/quota/rules/*", Resource::Other("quota rule")),
    ("admin/unadopted/**", Resource::Other("unadopted repository")),
    ("admin/users/*", Resource::User),
    ("admin/users/*/keys/*", Resource::Key),
    ("admin/users/*/tokens/*", Resource::Token),
    // The package registry, on the web root beside `/api/v1`: it looks up the owner first.
    ("api/packages/*", Resource::Other("user or organization")),
    ("gitignore/templates/*", Resource::Other("gitignore template")),
    ("label/templates/*", Resource::Other("label template")),
    ("licenses/*", Resource::Other("license")),
    ("notifications/threads/*", Resource::Other("notification")),
    ("org/*", Resource::Org),
    ("orgs/*", Resource::Org),
    ("orgs/*/actions/runners/*", Resource::Runner),
    ("orgs/*/actions/runners/jobs", UNNAMED),
    ("orgs/*/actions/runners/registration-token", UNNAMED),
    ("orgs/*/actions/secrets/*", Resource::Secret),
    ("orgs/*/actions/variables/*", Resource::Variable),
    ("orgs/*/block/*", Resource::User),
    ("orgs/*/hooks/*", Resource::Webhook),
    ("orgs/*/labels/*", Resource::Label),
    ("orgs/*/members/*", Resource::Member),
    ("orgs/*/public_members/*", Resource::Member),
    ("orgs/*/unblock/*", Resource::User),
    ("packages/*", Resource::Other("user or organization")),
    ("packages/*/*/*", Resource::Package),
    ("repositories/*", REPOSITORY),
    ("teams/*", Resource::Team),
    ("teams/*/members/*", Resource::Member),
    ("teams/*/repos/**", REPOSITORY),
    ("user/actions/runners/*", Resource::Runner),
    ("user/actions/runners/jobs", UNNAMED),
    ("user/actions/runners/registration-token", UNNAMED),
    ("user/actions/secrets/*", Resource::Secret),
    ("user/actions/variables/*", Resource::Variable),
    ("user/applications/oauth2/*", Resource::Other("OAuth2 application")),
    ("user/block/*", Resource::User),
    ("user/following/*", Resource::User),
    ("user/gpg_keys/*", Resource::GpgKey),
    ("user/hooks/*", Resource::Webhook),
    ("user/keys/*", Resource::Key),
    ("user/starred/**", REPOSITORY),
    ("user/unblock/*", Resource::User),
    ("users/*", Resource::User),
    ("users/*/following/*", Resource::User),
    ("users/*/orgs/*", Resource::Org),
    ("users/*/tokens/*", Resource::Token),
    ("users/search", UNNAMED),
];

const REPOSITORY: Resource = Resource::Other("repository");

/// What a path names when it names nothing.
const UNNAMED: Resource = Resource::Other("resource");

/// The object a path names, with its identifier decoded and the credentials of a URL in it masked: the longest of `routes` the path starts
/// with, a word before a `*`. `None` when that one names nothing, or none matches.
///
/// The longest, because paths nest from general to specific: `/issues/5/comments/91` is a missing
/// comment, not a missing issue.
fn identified(routes: &[Route], segs: &[&str]) -> Option<(Resource, String)> {
    let starts = |route: &str| {
        let mut left = segs.iter();
        route
            .split('/')
            .all(|part| left.next().is_some_and(|seg| matches!(part, "*" | "**") || part == *seg))
    };
    let (route, kind) = routes
        .iter()
        .filter(|(route, _)| starts(route))
        .max_by_key(|(route, _)| (route.split('/').count(), !route.ends_with('*')))?;
    let at = route.split('/').count() - 1;
    let id = match route.split('/').next_back()? {
        "*" => (*segs.get(at)?).to_owned(),
        "**" => segs.get(at..)?.join("/"),
        // The word stands in an identifier's place, and what is around it may still name one:
        // `orgs/acme/actions/runners/jobs`.
        _ => return identified(routes, segs.get(..at)?),
    };
    let id = crate::http::encode::path_as_routed(&id);
    Some((*kind, redact::name(&id).into_owned()))
}

/// Name the most specific object in a repository's path, or the collection it ends on: then the
/// identifier is empty, and the caller decides what that means.
fn resource_of(routes: &[Route], segs: &[&str]) -> (Resource, String) {
    let ends_on = |route: &str| {
        let mut parts = route.split('/');
        let id = parts.next_back();
        matches!(id, Some("*" | "**"))
            && parts.clone().count() == segs.len()
            && parts.zip(segs).all(|(part, seg)| part == "*" || part == *seg)
    };
    match routes.iter().find(|(route, _)| ends_on(route)) {
        Some((_, kind)) => (*kind, String::new()),
        None => identified(routes, segs).unwrap_or((UNNAMED, String::new())),
    }
}

/// `owner/name` from a repository's route, or `None` when the path is not repository-scoped.
///
/// Used both for classification and to populate [`super::RequestCtx::repo`], so that every error
/// message can name the repository the request was about without the caller having to plumb it
/// through.
pub fn repo_slug_of(path: &str) -> Option<String> {
    let p = route_of(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').collect();
    match segs.as_slice() {
        ["repos", owner, repo, ..] if !owner.is_empty() && !repo.is_empty() => {
            Some(format!("{owner}/{repo}"))
        }
        _ => None,
    }
}

/// Whether `body` is a 404 that Forgejo's API wrote itself, rather than a proxy in front of it or a
/// web page: the message with the address of the API's documentation beside it (`APINotFound` and
/// `APIError` in `services/context/api.go`), or `null`, which the attachment routes answer.
pub fn is_forgejos_404(body: &[u8]) -> bool {
    match serde_json::from_slice(body) {
        Ok(serde_json::Value::Null) => true,
        Ok(serde_json::Value::Object(said)) => {
            ["message", "url"].iter().all(|key| said.get(*key).is_some_and(|v| v.is_string()))
        }
        _ => false,
    }
}

/// Whether a 404 on this path warrants the one cheap `GET /repos/{owner}/{repo}` probe.
///
/// Only for paths *under* a repository — probing `/repos/{o}/{r}` itself would just repeat the
/// request that already failed.
pub fn probe_target(status: u16, path: &str) -> Option<(String, String)> {
    if status != 404 {
        return None;
    }
    let p = route_of(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["repos", owner, repo, _rest, ..] => Some(((*owner).to_owned(), (*repo).to_owned())),
        _ => None,
    }
}

/// `path`, a route under the API root, without its query.
fn route_of(path: &str) -> &str {
    let p = path.split(['?', '#']).next().unwrap_or(path);
    if p.is_empty() { "/" } else { p }
}

/// Derive the scope an operation probably needs, from its method and its path under the API root.
///
/// Mirrors the codegen rule — `read:` for GET/HEAD and `write:` otherwise, over the route group
/// from the spec's `tags[0]` — so an inferred scope and a generated one agree. It is a *guess*
/// and the renderer presents it as one; the server's own message is always preferred when it
/// names scopes.
pub fn infer_scope(method: &str, path: &str) -> Option<Scope> {
    let p = route_of(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let root = segs.first()?;
    let area = match *root {
        // Issue-shaped routes live under /repos/... but are tagged `issue` in the spec, and the
        // scope follows the tag, not the URL prefix. A user told to create `write:repository`
        // when they need `write:issue` gets a second 403 and stops trusting the tool.
        "repos" | "repositories"
            if segs.iter().any(|s| {
                matches!(
                    *s,
                    "issues" | "pulls" | "milestones" | "labels" | "times" | "issue_templates"
                )
            }) =>
        {
            "issue"
        }
        "repos" | "repositories" => "repository",
        "issues" => "issue",
        "user" | "users" => "user",
        "org" | "orgs" | "teams" => "organization",
        "admin" => "admin",
        "notifications" => "notification",
        "packages" => "package",
        "activitypub" => "activitypub",
        _ => "misc",
    };
    Some(Scope::new(Access::for_method(method), area))
}

/// Pull scope names out of a server message like
/// `token does not have at least one of required scope(s): [write:issue]`.
///
/// Worth the twenty lines: when the server tells us the answer, inference is strictly worse.
fn scopes_in_message(msg: &str) -> Vec<String> {
    let lower = msg.to_ascii_lowercase();
    if !lower.contains("scope") {
        return Vec::new();
    }
    let Some(open) = msg.find('[') else { return Vec::new() };
    let Some(close) = msg[open..].find(']').map(|i| open + i) else { return Vec::new() };
    msg[open + 1..close]
        .split([',', ' ', '\t'])
        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
        .filter(|s| s.contains(':'))
        .map(str::to_owned)
        .collect()
}

fn looks_like_scope_problem(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("scope")
        || (m.contains("token") && (m.contains("permission") || m.contains("not allowed")))
}

fn mentions_two_factor(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("otp") || m.contains("two-factor") || m.contains("two factor") || m.contains("2fa")
}

/// Paths under the API root, and what a 404 to each says is missing.
#[cfg(test)]
pub(crate) const MISSING: &[(&str, &str)] = &[
    ("repos/o/r/wiki/page/Release-Process", "there is no wiki page Release-Process"),
    ("repos/o/r/push_mirrors/remote_mirror_a", "there is no push mirror remote_mirror_a"),
    ("repos/o/r/issues/5/assets/3", "there is no attachment 3"),
    ("repos/o/r/issues/5/labels/comments", "there is no label comments"),
    ("repos/o/r/times/bob", "there is no user bob"),
    ("repos/o/r/branches/feat%2Fx", "there is no branch feat/x"),
    ("repos/o/r/wiki/pages", "referenced resource not found in o/r"),
    ("packages/acme", "there is no user or organization acme"),
    ("packages/acme/cargo/crate/1.0.0", "there is no package crate"),
    ("users/bob", "there is no user bob"),
    ("users/bob/tokens", "there is no user bob"),
    ("users/bob/tokens/ci", "there is no token ci"),
    ("orgs/acme/members", "there is no organization acme"),
    ("orgs/acme/actions/runners/jobs", "there is no organization acme"),
    ("teams/3", "there is no team 3"),
    ("teams/3/repos/o/r", "there is no repository o/r"),
    ("admin/users/bob/orgs", "there is no user bob"),
    ("admin/quota/groups/g/rules/small", "there is no quota rule small"),
    ("notifications/threads/9", "there is no notification 9"),
    ("repos/o/r/contents/api/v1/x.rs", "there is no file api/v1/x.rs"),
    ("user/times", "API endpoint not found"),
    ("user/actions/runners/jobs", "API endpoint not found"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::render::headline;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn json() -> HeaderMap {
        headers(&[("content-type", "application/json")])
    }

    fn ctx() -> ClassifyCtx {
        ClassifyCtx {
            host: "git.example.org".into(),
            method: "GET".into(),
            path: "/repos/perf3ct/fjo/pulls/4212".into(),
            presented: Presented::Token,
            settings_url: "https://git.example.org/user/settings/applications".into(),
            ..ClassifyCtx::default()
        }
    }

    /// The full user-visible diagnostic for a response, so a snapshot shows what actually
    /// reaches the terminal rather than which variant was chosen. The point of this module is
    /// what the user reads; asserting on the enum alone would let the message be lost one layer
    /// later and never notice.
    fn rendered(status: u16, headers: &HeaderMap, body: &[u8], c: &ClassifyCtx) -> String {
        let kind = classify(status, headers, body, c);
        let err = crate::error::Error {
            kind: Box::new(kind),
            ctx: Box::new(crate::error::RequestCtx {
                host: Some(c.host.clone()),
                method: Some(c.method.clone()),
                path: Some(format!("/api/v1{}", c.path)),
                repo: repo_slug_of(&c.path),
                status: Some(status),
                ..crate::error::RequestCtx::default()
            }),
        };
        crate::error::render::render(&err, crate::error::render::Color::Never)
    }

    // ------------------------------------------------------------------- body shapes

    /// Shape 1: the APIError envelope. The most common, and the one whose message must never be
    /// discarded.
    #[test]
    fn parses_the_message_envelope() {
        let b = parse_body(&json(), br#"{"message":"branch already exists","url":"https://x"}"#);
        assert_eq!(b.message.as_deref(), Some("branch already exists"));
        assert_eq!(b.best_message(), "branch already exists");
    }

    #[test]
    fn parses_the_errors_array() {
        let b = parse_body(&json(), br#"{"errors":["title is empty","body too long"]}"#);
        assert_eq!(b.errors, vec!["title is empty", "body too long"]);
        assert_eq!(b.best_message(), "title is empty; body too long");
    }

    #[test]
    fn parses_a_field_map() {
        let b = parse_body(&json(), br#"{"title":["can't be blank"],"body":"too long"}"#);
        // `serde_json` is built with `preserve_order`, so field order matches the body — which
        // is what we want in a message: complaints appear in the order the server listed them.
        assert_eq!(
            b.fields,
            vec![
                FieldError { field: Some("title".into()), message: "can't be blank".into() },
                FieldError { field: Some("body".into()), message: "too long".into() },
            ]
        );
    }

    /// A field map must not swallow the envelope shape: reading `{"message": …}` as a field
    /// called `message` would produce "message: branch already exists".
    #[test]
    fn the_envelope_is_never_mistaken_for_a_field_map() {
        let b = parse_body(&json(), br#"{"message":"nope","url":"https://x"}"#);
        assert!(b.fields.is_empty());
        assert_eq!(b.best_message(), "nope");
    }

    /// THE promise of this module: an unrecognised body is still reported verbatim. `tea` prints
    /// a canned string here and throws the server's reason away.
    #[test]
    fn an_unparseable_body_is_kept_verbatim() {
        let b = parse_body(&headers(&[]), b"pq: duplicate key value violates unique constraint");
        assert!(b.is_empty(), "nothing structured parsed");
        assert_eq!(b.best_message(), "pq: duplicate key value violates unique constraint");
    }

    #[test]
    fn an_html_body_is_recognised_and_not_quoted_at_the_user() {
        let b = parse_body(&headers(&[("content-type", "text/html")]), b"<html>404 page</html>");
        assert!(b.is_html);
        assert_eq!(b.best_message(), "", "an HTML page is not a message");
    }

    /// Bug this prevents: an HTTP 400 headlined `(HTTP 422)`, and a 405 `(HTTP 404)`, because
    /// two statuses share one kind. A headline that names a status names the one that came back.
    #[test]
    fn a_headline_names_the_status_that_came_back() {
        for status in 400..=599_u16 {
            for body in ["", r#"{"message":"no"}"#] {
                let kind = classify(status, &HeaderMap::new(), body.as_bytes(), &ctx());
                let err = crate::error::Error::new(kind).with_ctx(crate::error::RequestCtx {
                    status: Some(status),
                    ..Default::default()
                });
                let text = err.to_string();
                if let Some((_, named)) = text.split_once("(HTTP ") {
                    assert_eq!(named.trim_end_matches(')'), status.to_string(), "{text}");
                }
            }
        }
    }

    /// Bug this prevents: a server that quotes the address it could not reach (a mirror's, a
    /// webhook's) having its password printed, for every status but the two whose text was masked.
    #[test]
    fn a_password_in_the_servers_text_is_masked_for_every_status() {
        let said = "cannot reach https://bob:hunter2@h.test/o/r";
        // Cut in the middle of the password: nothing left in the excerpt says that it is one.
        let cut = format!(
            "{} https://bob:hunter2{}@h.test/o/r",
            "x".repeat(EXCERPT - 25),
            "y".repeat(30)
        );
        for status in 400..=599_u16 {
            for body in [
                said.to_owned(),
                format!(r#"{{"message":"{said}"}}"#),
                format!(r#"{{"error":"{said}"}}"#),
                format!(r#"{{"errors":["{said}"]}}"#),
                format!(r#"{{"errors":[{{"field":"url","message":"{said}"}}]}}"#),
                format!(r#"{{"clone_addr":["{said}"]}}"#),
                format!(r#"["{said}"]"#),
                format!(r#"{{"nested":{{"why":"{said}"}}}}"#),
                cut.clone(),
            ] {
                let kind = classify(status, &HeaderMap::new(), body.as_bytes(), &ctx());
                assert!(!format!("{kind:?}").contains("hunter2"), "{status} {body}: {kind:?}");
            }
        }
    }

    #[test]
    fn a_huge_body_is_clipped() {
        let big = "x".repeat(5000);
        let b = parse_body(&headers(&[]), big.as_bytes());
        assert!(b.raw.chars().count() <= EXCERPT + 1, "{}", b.raw.chars().count());
    }

    // ---------------------------------------------------------------------- statuses

    /// The distinction that decides whether the user is told to log in or told their existing
    /// credential was refused.
    #[test]
    fn a_401_distinguishes_no_credential_from_a_rejected_one() {
        let mut c = ctx();
        c.presented = Presented::Token;
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::TokenRejected { .. }
        ));
        c.presented = Presented::Nothing;
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::NotAuthenticated { .. }
        ));
        // There is no token to make anew.
        c.presented = Presented::Signature;
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::SignatureNotAccepted { .. }
        ));
    }

    /// A 2FA prompt reported as a rejected token sends the user to regenerate a credential that
    /// was never the problem.
    #[test]
    fn a_401_mentioning_otp_is_a_two_factor_prompt() {
        let body = br#"{"message":"missing otp code, two-factor is enabled"}"#;
        assert!(matches!(
            classify(401, &json(), body, &ctx()),
            ErrorKind::TwoFactorRequired { .. }
        ));
    }

    /// Bug this prevents: a password that is refused reported as a rejected token, whose advice
    /// (make a new one) is no way out; a code being asked for reported as one refused, or the
    /// other way round, since Forgejo says the same of both; and a login that holds "otp"
    /// (`hotpink`) told that it needs a code.
    #[test]
    fn a_refused_password_says_what_was_refused() {
        use BasicRefusal::*;
        let refused = |with_otp, message: &str| {
            let c = ClassifyCtx { presented: Presented::Password { with_otp }, ..ctx() };
            let body = serde_json::json!({ "message": message }).to_string();
            classify(401, &json(), body.as_bytes(), &c)
        };
        for (message, want) in [
            (
                "Basic authorization is not allowed while having security keys enrolled",
                SecurityKeyEnrolled,
            ),
            ("invalid provided OTP", InvalidOtp),
            ("basic authentication by username & password is disabled", Disabled),
            ("user's password is invalid [uid: 3, name: hotpink]", NotAccepted),
            // Several methods' refusals joined, each on its line.
            ("access token does not exist\ninvalid provided OTP", InvalidOtp),
        ] {
            let kind = refused(true, message);
            let ErrorKind::BasicAuthRefused { reason, server_message, .. } = kind else {
                panic!("{message}: {kind:?}")
            };
            assert_eq!(reason, want, "{message}");
            assert_eq!(server_message.as_deref(), Some(message));
        }
        let asked = refused(false, "invalid provided OTP");
        assert!(matches!(asked, ErrorKind::TwoFactorRequired { .. }), "{asked:?}");
    }

    /// Bug this prevents: a good token called rejected because the route (`/users/{u}/tokens`)
    /// takes a password alone. `reqBasicAuth` answers it 401, like a token that is wrong.
    #[test]
    fn a_route_that_takes_a_password_does_not_reject_the_token() {
        for presented in [Presented::Token, Presented::Signature] {
            let c = ClassifyCtx { presented, ..ctx() };
            let kind = classify(401, &json(), br#"{"message":"auth method not allowed"}"#, &c);
            assert!(matches!(kind, ErrorKind::PasswordRequired { .. }), "{kind:?}");
        }
    }

    /// When the server names the scope, use its answer rather than our inference.
    #[test]
    fn a_403_prefers_the_scopes_the_server_named() {
        let body =
            br#"{"message":"token does not have at least one of required scope(s): [write:issue]"}"#;
        let ErrorKind::InsufficientScope { needed, have, .. } =
            classify(403, &json(), body, &ctx())
        else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);
        assert_eq!(have, None, "Forgejo does not report a token's scopes");
    }

    /// Bug this prevents: what Forgejo says when it merged a pull request and may not delete the
    /// branch, told as a token without a scope, so that the user makes another token.
    #[test]
    fn an_insufficient_permission_is_not_a_missing_scope() {
        let body = br#"{"message":"insufficient permission to delete head branch"}"#;
        let kind = classify(403, &json(), body, &ctx());
        assert!(
            matches!(&kind, ErrorKind::Forbidden { server_message } if server_message.starts_with("insuff")),
            "{kind:?}"
        );
    }

    #[test]
    fn a_403_with_no_scope_signal_is_plain_forbidden_and_keeps_the_message() {
        let body = br#"{"message":"user is not a collaborator on this repository"}"#;
        let ErrorKind::Forbidden { server_message } = classify(403, &json(), body, &ctx()) else {
            panic!("expected Forbidden");
        };
        assert_eq!(server_message, "user is not a collaborator on this repository");
    }

    #[test]
    fn scope_inference_follows_the_tag_not_the_url_prefix() {
        // Tagged `issue` in the spec despite living under /repos/.
        assert_eq!(
            infer_scope("POST", "/repos/o/r/issues").map(|s| s.to_string()),
            Some("write:issue".to_owned())
        );
        assert_eq!(
            infer_scope("GET", "/repos/o/r/branches").map(|s| s.to_string()),
            Some("read:repository".to_owned())
        );
        assert_eq!(
            infer_scope("DELETE", "/admin/users/x").map(|s| s.to_string()),
            Some("write:admin".to_owned())
        );
    }

    // ------------------------------------------------------------------------ 404s

    /// The probe said the repository is there, so only the pull request is missing — and the
    /// message can say so with confidence.
    #[test]
    fn a_404_under_an_existing_repo_names_the_inner_resource() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        let ErrorKind::ResourceNotFound { kind, id, slug, org: None, server_message } =
            classify(404, &json(), br#"{"message":"not found"}"#, &c)
        else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!((kind, id.as_str()), (Resource::PullRequest, "4212"));
        assert_eq!(slug.map(|s| s.to_string()).as_deref(), Some("perf3ct/fjo"));
        assert_eq!(server_message, None, "a bare `not found` only restates the status code");
    }

    // ------------------------------------------------- a 404 on a collection, and its body
    //
    // Both defects that the live Forgejo 16.0.4 run turned up, as tests. `fjo pr create --head
    // no-such-branch` is a `POST /repos/{o}/{r}/pulls`: the repository exists, the endpoint
    // exists, and the only thing that does not is a branch named in the request body.

    fn create_pull_ctx() -> ClassifyCtx {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/repos/perf3ct/fjo/pulls".into();
        c.repo_probe = RepoProbe::Exists;
        c
    }

    /// **Defect 1.** The path ends on the collection, so `resource_of` hands back an empty id.
    /// Reporting that as an object left the user hunting for a pull request they were trying to
    /// create; the id stays empty and the renderer reports the collection.
    #[test]
    fn a_404_on_a_collection_does_not_invent_an_identifier() {
        let body = br#"["could not find 'no-such-branch' to be a commit, branch or tag"]"#;
        let ErrorKind::ResourceNotFound { kind, id, slug, .. } =
            classify(404, &json(), body, &create_pull_ctx())
        else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!(kind, Resource::PullRequest);
        assert!(id.is_empty(), "the path named no pull request, so nothing in it can be wrong");
        assert_eq!(slug.map(|s| s.to_string()).as_deref(), Some("perf3ct/fjo"));
    }

    /// **Defect 2.** The body is the entire diagnosis, and the variant had nowhere to put it.
    /// All three body shapes carry it, because Forgejo picks between them per handler.
    #[test]
    fn a_404_keeps_whatever_the_server_said() {
        let want = "could not find 'no-such-branch' to be a commit, branch or tag";
        for body in [
            br#"["could not find 'no-such-branch' to be a commit, branch or tag"]"#.as_slice(),
            br#"{"errors":["could not find 'no-such-branch' to be a commit, branch or tag"]}"#,
            br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag"}"#,
            // What `APIContext.NotFound(err)` sends.
            br#"{"message":"The target couldn't be found.","url":"https://h/api/swagger","errors":["could not find 'no-such-branch' to be a commit, branch or tag"]}"#,
        ] {
            let ErrorKind::ResourceNotFound { server_message, .. } =
                classify(404, &json(), body, &create_pull_ctx())
            else {
                panic!("expected ResourceNotFound for {}", String::from_utf8_lossy(body));
            };
            assert_eq!(server_message.as_deref(), Some(want));
        }
        let body = br#"{"message":"GetOrgByName","errors":["no such organization"]}"#;
        let ErrorKind::ResourceNotFound { server_message, .. } =
            classify(404, &json(), body, &create_pull_ctx())
        else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!(server_message.as_deref(), Some("GetOrgByName; no such organization"));
    }

    /// A body that only restates the status is dropped, so `server says: Not Found` never takes
    /// up a line. This is the only thing `not_found_message` is allowed to discard.
    #[test]
    fn a_404_that_only_restates_the_status_says_nothing_extra() {
        for body in [
            br#"{"message":"Not Found"}"#.as_slice(),
            br#"{"message":"The target couldn't be found."}"#,
            br#"{"errors":["404 Not Found"]}"#,
            br#"{"message":"The target couldn't be found.","errors":["object does not exist"]}"#,
            br#"{"message":"The target couldn't be found.","errors":[]}"#,
            b"{}",
        ] {
            let ErrorKind::ResourceNotFound { server_message, .. } =
                classify(404, &json(), body, &create_pull_ctx())
            else {
                panic!("expected ResourceNotFound for {}", String::from_utf8_lossy(body));
            };
            assert_eq!(server_message, None, "{}", String::from_utf8_lossy(body));
        }
    }

    /// The probe is what decides *which* 404 variant this is, and the fix must not have moved
    /// that line. With the probe off, the same request is ambiguous again — and the server's
    /// sentence has to survive the trip through the other variant too.
    #[test]
    fn the_probe_still_decides_which_404_this_is() {
        let body = br#"["could not find 'no-such-branch' to be a commit, branch or tag"]"#;
        let mut c = create_pull_ctx();
        c.repo_probe = RepoProbe::NotAttempted;
        let ErrorKind::RepoNotFound { slug, server_message, .. } = classify(404, &json(), body, &c)
        else {
            panic!("expected RepoNotFound when the probe never ran");
        };
        assert_eq!(slug, "perf3ct/fjo");
        assert_eq!(
            server_message.as_deref(),
            Some("could not find 'no-such-branch' to be a commit, branch or tag")
        );

        c.repo_probe = RepoProbe::Missing;
        assert!(matches!(classify(404, &json(), body, &c), ErrorKind::RepoNotFound { .. }));

        // ...and the probe is still asked for, which is the half of the mechanism that lives in
        // the transport.
        assert_eq!(
            probe_target(404, &c.path),
            Some(("perf3ct".to_owned(), "fjo".to_owned())),
            "the disambiguation probe must still fire for a collection path"
        );
    }

    /// The end-to-end rendering of the real response from Forgejo 16.0.4. Before this change it
    /// read "that pull request does not exist … the identifier is what is wrong" and pointed at
    /// `fjo pr list --state all`, for a create.
    #[test]
    fn snapshot_404_post_to_a_collection_names_the_real_reason() {
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"["could not find 'no-such-branch' to be a commit, branch or tag, or the branch does not exist"]"#,
            &create_pull_ctx()
        ));
    }

    /// The same failure when the probe did not run: a different variant, the same sentence.
    #[test]
    fn snapshot_404_post_to_a_collection_without_the_probe() {
        let mut c = create_pull_ctx();
        c.repo_probe = RepoProbe::NotAttempted;
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"["could not find 'no-such-branch' to be a commit, branch or tag, or the branch does not exist"]"#,
            &c
        ));
    }

    /// A 404 that *does* name an object keeps both: the identifier it named and the server's
    /// reason for rejecting it.
    #[test]
    fn snapshot_404_on_an_object_keeps_the_message_as_well() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"{"message":"pull request 4212 has been deleted"}"#,
            &c
        ));
    }

    /// The probe 404'd too. This really is ambiguous — missing, private, or wrong host — and the
    /// renderer must be allowed to say all three.
    #[test]
    fn a_404_with_a_missing_repo_is_reported_as_ambiguous() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Missing;
        assert!(matches!(
            classify(404, &json(), br#"{"message":"not found"}"#, &c),
            ErrorKind::RepoNotFound { .. }
        ));
    }

    /// An HTML body means we reached the web router: the API endpoint does not exist on this
    /// instance. Reporting a missing object here sends the user hunting for a pull request that
    /// was never the problem.
    #[test]
    fn a_404_with_an_html_body_is_a_missing_endpoint() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        c.instance = Some("forgejo 7.0.0".into());
        let ErrorKind::RouteNotFound { instance, .. } = classify(
            404,
            &headers(&[("content-type", "text/html")]),
            b"<!DOCTYPE html><html>Not Found</html>",
            &c,
        ) else {
            panic!("expected RouteNotFound");
        };
        assert_eq!(instance.as_deref(), Some("forgejo 7.0.0"));
    }

    /// Bug this prevents: "that pull request does not exist" for a route a disabled feature left
    /// out, which Go's router answers itself.
    #[test]
    fn a_404_from_the_router_is_a_missing_endpoint() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        let plain = headers(&[("content-type", "text/plain; charset=utf-8")]);
        for answers_secret in [false, true] {
            c.answers_secret = answers_secret;
            let kind = classify(404, &plain, b"404 page not found\n", &c);
            assert!(matches!(kind, ErrorKind::RouteNotFound { .. }), "{kind:?}");
        }
    }

    /// Bug this prevents: only `{"message":…}` read as Forgejo's 404. It also answers with the
    /// reasons alone, `null`, an `error` where the message belongs, or nothing at all, and each
    /// says as much that the object is not there.
    #[test]
    fn every_form_of_forgejos_own_404_is_about_the_object() {
        use crate::error::{Error, NotFound};
        for (body, said) in [
            (
                r#"{"message":"The target couldn't be found.","url":"/api/swagger","errors":[]}"#,
                None,
            ),
            (r#"{"errors":["user is blocked by me"]}"#, Some("user is blocked by me")),
            (
                r#"{"message":"","url":"/api/swagger","errors":["no such pull"]}"#,
                Some("no such pull"),
            ),
            (r#"{"error":"request owner `x` does not exist"}"#, Some("request owner `x`")),
            ("null", None),
            ("", None),
        ] {
            for (probe, path, means) in [
                (RepoProbe::Exists, "/repos/o/r/pulls/5", NotFound::Object),
                (RepoProbe::NotAttempted, "/repos/o/r/pulls/5", NotFound::Unprobed),
                (RepoProbe::NotAttempted, "/users/ada", NotFound::Object),
            ] {
                let mut c = ctx();
                (c.repo_probe, c.path) = (probe, path.into());
                let kind = classify(404, &json(), body.as_bytes(), &c);
                let (ErrorKind::ResourceNotFound { server_message, .. }
                | ErrorKind::RepoNotFound { server_message, .. }) = &kind
                else {
                    panic!("{body} on {path}: {kind:?}")
                };
                match said {
                    Some(said) => {
                        assert!(server_message.as_ref().unwrap().contains(said), "{body}")
                    }
                    None => assert_eq!(*server_message, None, "{body}"),
                }
                assert_eq!(Error::new(kind).not_found(), Some(means), "{body} on {path}");
            }
        }
    }

    #[test]
    fn a_404_on_an_unknown_root_is_a_missing_endpoint() {
        let mut c = ctx();
        c.path = "/quota/attachments".into();
        assert!(matches!(
            classify(404, &json(), br#"{"message":"Not Found"}"#, &c),
            ErrorKind::RouteNotFound { .. }
        ));
    }

    #[test]
    fn a_404_on_the_repository_itself_needs_no_probe() {
        let mut c = ctx();
        c.path = "/repos/perf3ct/nope".into();
        let ErrorKind::RepoNotFound { slug, .. } = classify(404, &json(), b"{}", &c) else {
            panic!("expected RepoNotFound");
        };
        assert_eq!(slug, "perf3ct/nope");
        assert_eq!(probe_target(404, &c.path), None, "probing would repeat the failed request");
    }

    #[test]
    fn probe_target_names_the_repo_for_inner_paths_only() {
        assert_eq!(probe_target(404, "/repos/o/r/pulls/1"), Some(("o".to_owned(), "r".to_owned())));
        assert_eq!(probe_target(404, "/repos/o/r"), None);
        assert_eq!(probe_target(200, "/repos/o/r/pulls/1"), None);
        assert_eq!(probe_target(404, "/user"), None);
    }

    /// Paths nest general → specific, so the *last* pair is the thing that is missing:
    /// `/issues/5/comments/91` is a missing comment.
    #[test]
    fn the_most_specific_resource_in_the_path_is_named() {
        assert_eq!(
            resource_of(REPO_ROUTES, &["issues", "5", "comments", "91"]),
            (Resource::Comment, "91".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["pulls", "4212"]),
            (Resource::PullRequest, "4212".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["releases", "tags", "v1.0"]),
            (Resource::Tag, "v1.0".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["contents", "src/main.rs"]),
            (Resource::File, "src/main.rs".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["issues", "5", "comments"]),
            (Resource::Comment, String::new())
        );
    }

    /// Bug this prevents: `GET /repos/o/r/contents/src/main.rs` reported as `file: src`. A URL
    /// arrives here already split on `/`, so a path-like parameter is several elements of the
    /// tail and taking one of them names a directory that was never what 404'd.
    #[test]
    fn a_path_like_identifier_keeps_every_segment_of_itself() {
        assert_eq!(
            resource_of(REPO_ROUTES, &["contents", "src", "main.rs"]),
            (Resource::File, "src/main.rs".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["raw", "docs", "guide", "index.md"]),
            (Resource::File, "docs/guide/index.md".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["media", "img", "logo.png"]),
            (Resource::File, "img/logo.png".to_owned())
        );
        assert_eq!(
            resource_of(REPO_ROUTES, &["editorconfig", "src", "lib.rs"]),
            (Resource::File, "src/lib.rs".to_owned())
        );
        // `git/refs/{ref}`: `refs/heads/feature/x` is four segments and one ref.
        assert_eq!(
            resource_of(REPO_ROUTES, &["git", "refs", "refs", "heads", "feature", "x"]),
            (Resource::Ref, "refs/heads/feature/x".to_owned())
        );
        // Ending on the collection still yields no identifier, which the caller reads as "the
        // path named nothing".
        assert_eq!(resource_of(REPO_ROUTES, &["contents"]), (Resource::File, String::new()));

        // And the qualifier that keeps this safe: `commits` is *not* path-like, because its
        // path-like `{ref}` is followed by more route. Swallowing the tail there would report a
        // missing commit called `abc123/status`.
        assert_eq!(
            resource_of(REPO_ROUTES, &["commits", "abc123", "status"]),
            (Resource::Commit, "abc123".to_owned())
        );
    }

    /// Every route the API's specification has, asked for something that is not there. Bug this
    /// prevents: a route no one wrote down reported as `there is no resource X`, a word of the
    /// route (`page`, `pages`) named as what is missing, and a route with an identifier in it
    /// reported as one this instance does not support.
    #[test]
    fn a_404_on_every_route_names_what_the_route_identifies() {
        let spec = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/forgejo-v17.0.4.json");
        let spec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(spec).expect("the specification"))
                .expect("JSON");
        let paths = spec["paths"].as_object().expect("paths");
        assert!(paths.len() > 250, "only {} paths", paths.len());
        for template in paths.keys() {
            // `{pageName}` is asked for as `the-pageName`.
            let path = template.replace('{', "the-").replace('}', "");
            let mut c = ctx();
            c.path = path.clone();
            c.repo_probe = RepoProbe::Exists;
            let params: Vec<&str> = path.split('/').filter(|s| s.starts_with("the-")).collect();
            let inner = path.starts_with("/repos/the-");
            let named = if inner { &params[2..] } else { &params[..] };
            match classify(404, &json(), br#"{"message":"Not Found"}"#, &c) {
                ErrorKind::RepoNotFound { .. } => assert_eq!(named.len(), 0, "{template}"),
                ErrorKind::RouteNotFound { .. } => {
                    assert!(named.is_empty(), "{template} is not reported as a missing endpoint");
                }
                ErrorKind::ResourceNotFound { kind, id, .. } if id.is_empty() => {
                    // The path ends on a collection, whose kind the message names.
                    assert!(inner, "{template}: {kind}");
                    assert!(
                        named.is_empty() || !path.ends_with(named[named.len() - 1]),
                        "{template} ends on an identifier"
                    );
                }
                ErrorKind::ResourceNotFound { kind, id, .. } => {
                    assert_ne!(kind, UNNAMED, "{template}: {id}");
                    // `releases/latest` stands for a release: a repository without one has none.
                    let known = id.starts_with("the-") || id == "latest";
                    assert!(known, "{template}: {kind} {id}");
                }
                other => panic!("{template}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_404_names_the_object_and_not_a_word_of_the_route() {
        let missing = |path: &str| {
            let mut c = ctx();
            c.path = format!("/{path}");
            c.repo_probe = RepoProbe::Exists;
            headline(&classify(404, &json(), br#"{"message":"Not Found"}"#, &c))
        };
        for (path, want) in MISSING {
            assert_eq!(missing(path), format!("{want} (HTTP 404)"), "{path}");
        }
    }

    /// The same thing through the real entry point, since that is where the segments get split.
    #[test]
    fn a_404_on_a_nested_file_names_the_whole_path() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        c.path = "/repos/perf3ct/fjo/contents/src/main.rs".into();
        let ErrorKind::ResourceNotFound { kind, id, .. } =
            classify(404, &json(), br#"{"message":"Not Found"}"#, &c)
        else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!((kind, id.as_str()), (Resource::File, "src/main.rs"));
    }

    // -------------------------------------------------------------- the rest of the table

    #[test]
    fn the_remaining_statuses_map_as_specified() {
        let c = ctx();
        assert!(matches!(
            classify(409, &json(), br#"{"message":"already exists"}"#, &c),
            ErrorKind::Conflict { .. }
        ));
        assert!(matches!(
            classify(413, &json(), br#"{"message":"quota exceeded"}"#, &c),
            ErrorKind::QuotaExceeded { .. }
        ));
        assert!(matches!(
            classify(422, &json(), br#"{"errors":["title is empty"]}"#, &c),
            ErrorKind::Validation { .. }
        ));
        assert!(matches!(classify(423, &json(), b"{}", &c), ErrorKind::Archived { .. }));
        assert!(matches!(
            classify(500, &json(), b"{}", &c),
            ErrorKind::ServerError { status: 500, .. }
        ));
        assert!(matches!(
            classify(418, &json(), b"teapot", &c),
            ErrorKind::UnexpectedStatus { .. }
        ));
    }

    #[test]
    fn a_423_names_the_archived_repository() {
        let ErrorKind::Archived { slug, .. } = classify(423, &json(), b"{}", &ctx()) else {
            panic!("expected Archived");
        };
        assert_eq!(slug, "perf3ct/fjo");
    }

    #[test]
    fn a_429_honours_retry_after() {
        let h = headers(&[("content-type", "application/json"), ("retry-after", "42")]);
        let ErrorKind::RateLimited { retry_after, .. } = classify(429, &h, b"{}", &ctx()) else {
            panic!("expected RateLimited");
        };
        assert_eq!(retry_after, Some(std::time::Duration::from_secs(42)));
    }

    // ------------------------------------------------ the three 422 shapes, end to end
    //
    // One snapshot per shape, of the *rendered* diagnostic. Together they are the executable
    // form of the rule in the module comment: whichever shape Forgejo picks, its words reach the
    // user.

    fn topics_ctx() -> ClassifyCtx {
        let mut c = ctx();
        c.method = "PUT".into();
        c.path = "/repos/perf3ct/fjo/topics".into();
        c
    }

    #[test]
    fn snapshot_422_message_envelope() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"message":"user does not exist [name: nope]","url":"https://git.example.org/api/swagger"}"#,
            &ctx()
        ));
    }

    #[test]
    fn snapshot_422_errors_array() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"errors":["title is empty","body is longer than 65535 characters"]}"#,
            &ctx()
        ));
    }

    #[test]
    fn snapshot_422_field_map() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"title":["can't be blank"],"assignees":["user does not exist [name: nope]"]}"#,
            &ctx()
        ));
    }

    /// **The topics regression.** `PUT /repos/{o}/{r}/topics` answers a bad name with an envelope
    /// *and* a field map in one object. Recognising `message` and stopping there is what left the
    /// user with "the server rejected the values in this request" and no idea which value.
    #[test]
    fn snapshot_422_invalid_topics_names_the_bad_value() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"invalidTopics":["Bad Topic","another bad one"],"message":"Topic names are invalid"}"#,
            &topics_ctx()
        ));
    }

    #[test]
    fn invalid_topics_survives_alongside_the_message() {
        let b = parse_body(
            &json(),
            br#"{"invalidTopics":["Bad Topic"],"message":"Topic names are invalid"}"#,
        );
        assert_eq!(b.message.as_deref(), Some("Topic names are invalid"));
        assert_eq!(
            b.fields,
            vec![FieldError { field: Some("invalidTopics".into()), message: "Bad Topic".into() }],
            "the rejected value must survive the envelope"
        );

        let ErrorKind::Validation { fields, server_message, .. } = classify(
            422,
            &json(),
            br#"{"invalidTopics":["Bad Topic"],"message":"Topic names are invalid"}"#,
            &topics_ctx(),
        ) else {
            panic!("expected Validation");
        };
        assert_eq!(fields.len(), 1);
        assert_eq!(server_message.as_deref(), Some("Topic names are invalid"));
    }

    /// The supplementary pass must skip envelope keys rather than adopt them, and must not be
    /// derailed by a key whose value is not a complaint.
    #[test]
    fn the_supplementary_field_pass_ignores_envelope_and_non_string_keys() {
        let b = parse_body(
            &json(),
            br#"{"message":"nope","url":"https://x","documentation_url":"https://y","ok":false,"invalidTopics":["Bad"]}"#,
        );
        assert_eq!(
            b.fields,
            vec![FieldError { field: Some("invalidTopics".into()), message: "Bad".into() }]
        );
    }

    // ------------------------------------------------------------------------ 405

    /// The defect this module comment now documents: a 405 is Forgejo's answer to an un-mergeable
    /// pull request, and `RouteNotFound` has nowhere to put the reason.
    #[test]
    fn snapshot_405_merge_refusal_keeps_the_reason() {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/repos/perf3ct/fjo/pulls/4212/merge".into();
        insta::assert_snapshot!(rendered(
            405,
            &json(),
            br#"{"message":"Please try again later: the head branch is out of date with the base branch"}"#,
            &c
        ));
    }

    #[test]
    fn a_405_with_a_message_is_a_state_conflict_that_names_the_resource() {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/repos/perf3ct/fjo/pulls/4212/merge".into();
        let ErrorKind::StateConflict { resource, server_message, .. } =
            classify(405, &json(), br#"{"message":"the pull request is closed"}"#, &c)
        else {
            panic!("expected StateConflict");
        };
        assert_eq!(resource.as_deref(), Some("pull request 4212"));
        assert_eq!(server_message, "the pull request is closed");
    }

    /// A 405 with nothing to say, or an HTML page, really is a missing route — the same test
    /// `classify_404` applies, and the reason the 405 arm is not simply always a refusal.
    #[test]
    fn a_405_with_no_message_is_still_a_missing_route() {
        let mut c = ctx();
        c.method = "DELETE".into();
        c.path = "/repos/perf3ct/fjo/actions/runs/12".into();
        assert!(matches!(classify(405, &json(), b"", &c), ErrorKind::RouteNotFound { .. }));
        assert!(matches!(
            classify(
                405,
                &headers(&[("content-type", "text/html")]),
                b"<!DOCTYPE html><html>Method Not Allowed</html>",
                &c
            ),
            ErrorKind::RouteNotFound { .. }
        ));
    }

    // -------------------------------------------------------------- the scope wiring

    /// `OpMeta::scope` reaches the `needs:` line. `with_op_scope` takes exactly the shape the
    /// generated table holds, so the call site is one expression.
    #[test]
    fn the_operations_own_scope_names_the_needs_line() {
        let c = ctx().with_op_scope(Some("write:issue"));
        assert_eq!(c.needed_scope, vec!["write:issue".to_owned()]);

        let ErrorKind::InsufficientScope { needed, .. } =
            classify(403, &json(), br#"{"message":"token does not have required scope"}"#, &c)
        else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);

        let text =
            rendered(403, &json(), br#"{"message":"token does not have required scope"}"#, &c);
        let needs =
            text.lines().find(|l| l.trim_start().starts_with("needs:")).expect("a needs: line");
        assert_eq!(needs.split_whitespace().collect::<Vec<_>>(), ["needs:", "write:issue"]);
    }

    /// **The regression this restructuring exists to prevent.** Every operation needs *some*
    /// scope, so once `needed_scope` is populated it cannot be allowed to decide that a 403 is a
    /// scope problem — or "user is not a collaborator" turns into advice to mint a token that
    /// will not help.
    #[test]
    fn a_known_scope_does_not_turn_every_403_into_a_scope_problem() {
        let c = ctx().with_op_scope(Some("write:issue"));
        let ErrorKind::Forbidden { server_message } = classify(
            403,
            &json(),
            br#"{"message":"user is not a collaborator on this repository"}"#,
            &c,
        ) else {
            panic!("expected Forbidden even though the operation's scope is known");
        };
        assert_eq!(server_message, "user is not a collaborator on this repository");
    }

    /// Priority: what the server named beats what codegen recorded.
    #[test]
    fn the_servers_own_scope_list_outranks_the_recorded_one() {
        let c = ctx().with_op_scope(Some("write:repository"));
        let ErrorKind::InsufficientScope { needed, .. } = classify(
            403,
            &json(),
            br#"{"message":"token does not have at least one of required scope(s): [write:issue]"}"#,
            &c,
        ) else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);
    }

    #[test]
    fn with_op_scope_treats_none_and_empty_alike() {
        assert!(ctx().with_op_scope(None).needed_scope.is_empty());
        assert!(ctx().with_op_scope(Some("  ")).needed_scope.is_empty());
        // And the fallback still names something, so `needs:` is never blank.
        assert_eq!(ctx().with_op_scope(None).scope_to_name(), vec!["read:issue".to_owned()]);
    }

    /// A 5xx from a Go panic or a reverse proxy is not JSON, and its text is the only clue.
    #[test]
    fn a_500_keeps_a_non_json_body() {
        let ErrorKind::ServerError { server_message, .. } = classify(
            502,
            &headers(&[("content-type", "text/plain")]),
            b"upstream connect error",
            &ctx(),
        ) else {
            panic!("expected ServerError");
        };
        assert_eq!(server_message, "upstream connect error");
    }
}
