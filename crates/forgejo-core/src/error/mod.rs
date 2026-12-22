//! The error taxonomy, and the contract every other module codes against.
//!
//! Two rules govern this module, and both are load-bearing:
//!
//! 1. **Every variant must be renderable into advice.** [`render`] turns an [`ErrorKind`]
//!    into three parts: what happened, the relevant facts, and what to *do* about it. A
//!    test in that module asserts every variant produces a "what to do" section, so a new
//!    variant cannot ship without a remedy.
//! 2. **Never discard a server message.** Forgejo's error bodies are inconsistent, but even
//!    an ugly server message beats a generic one. [`classify`] always preserves it.

pub mod classify;
pub mod compat;
mod read_back;
pub mod remedy;
pub mod render;

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;

use crate::context::git::RedirectsOff;
use crate::types::{CommitSha, RepoRef, RepoSlug};
use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error, plus the request context needed to explain it.
///
/// **Both** fields are boxed, and that matters more than it looks. `Result<T, Error>` is the
/// return type of all 506 generated client functions, so `Error`'s size is paid on every one
/// of them. `ErrorKind` is large because it carries owned diagnostics, but so is `RequestCtx`
/// — seven `Option<String>`s. Boxing only the enum left `Error` at 168 bytes, over Clippy's
/// `result_large_err` threshold, and the lint then fired on every fallible function in the
/// crate. Boxing both brings it to 16 bytes; `Deref` on the accessors means no call site had
/// to change.
#[derive(Debug)]
pub struct Error {
    pub kind: Box<ErrorKind>,
    pub ctx: Box<RequestCtx>,
}

impl Error {
    pub fn new(kind: ErrorKind) -> Self {
        Self { kind: Box::new(kind), ctx: Box::new(RequestCtx::default()) }
    }

    /// Attach request context. Called by the transport as an error propagates outward.
    ///
    /// A hint, an instance or a withheld body already attached survives, unless the new context
    /// brings its own.
    pub fn with_ctx(mut self, ctx: RequestCtx) -> Self {
        let hint = ctx.hint.or_else(|| self.ctx.hint.take());
        let instance = ctx.instance.or_else(|| self.ctx.instance.take());
        let withheld_body = ctx.withheld_body.or_else(|| self.ctx.withheld_body.take());
        let batch = ctx.batch.or_else(|| self.ctx.batch.take());
        let unsent = ctx.unsent || self.ctx.unsent;
        let logging_in = ctx.logging_in || self.ctx.logging_in;
        let says_arrival = ctx.says_arrival || self.ctx.says_arrival;
        let advises = ctx.advises || self.ctx.advises;
        let retry_after = ctx.retry_after.or(self.ctx.retry_after);
        self.ctx = Box::new(RequestCtx {
            hint,
            instance,
            withheld_body,
            batch,
            unsent,
            logging_in,
            says_arrival,
            advises,
            retry_after,
            ..ctx
        });
        self
    }

    /// Record that this failure ended an `auth login`. The instance may not be saved yet, so a
    /// remedy that changes how it is reached is a flag on the login, not a stored setting.
    pub fn while_logging_in(mut self) -> Self {
        self.ctx.logging_in = true;
        self
    }

    /// Record that the connection never opened, so the request did not go out.
    pub fn unsent(mut self) -> Self {
        self.ctx.unsent = true;
        self
    }

    /// Whether the request certainly did not go out: no address for the host, or no connection
    /// to it. Any other failure may have come after the server had done what was asked.
    pub fn never_sent(&self) -> bool {
        self.ctx.unsent
            || matches!(
                *self.kind,
                ErrorKind::Dns { .. } | ErrorKind::Timeout { phase: Phase::Connect, .. }
            )
    }

    /// Whether this is about a write that the server may have carried out all the same: the
    /// connection was lost before the answer came, the answer could not be read, or the server
    /// failed (5xx) at a point it does not say.
    pub fn may_have_arrived(&self) -> bool {
        let writes = self.ctx.method.as_deref().is_some_and(|m| !matches!(m, "GET" | "HEAD"));
        writes
            && !self.never_sent()
            && match &*self.kind {
                ErrorKind::Connect { .. }
                | ErrorKind::Timeout { .. }
                | ErrorKind::SignatureClock { .. }
                | ErrorKind::BodyCut { .. }
                | ErrorKind::Decode { .. }
                | ErrorKind::RedirectNotFollowed { .. } => true,
                ErrorKind::ServerError { status, .. }
                | ErrorKind::UnexpectedStatus { status, .. }
                | ErrorKind::WebRefused { status, .. } => *status >= 500,
                _ => false,
            }
    }

    /// Record that this failure ended a command acting on several targets before it reached them
    /// all, and what became of each.
    pub fn ending(mut self, batch: Batch) -> Self {
        self.ctx.batch = Some(Box::new(batch));
        self
    }

    /// Attach the command's own explanation of this failure, without changing its kind.
    ///
    /// For a failure the command knows more about than the taxonomy does: an instance with time
    /// tracking switched off answers 404 exactly like a missing issue. Rewriting that into a
    /// different kind would change the exit code a script tests for and drop the request; a hint
    /// keeps both, and is rendered as a `note:` under "what to do". Like [`usage`]'s message it may
    /// quote what was typed, and is masked the same way.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.ctx.hint = Some(crate::http::redact::urls_in_text(&hint.into()).into_owned());
        self
    }

    /// For a change that was not made ([`not_made`]): the command that shows what it was to change,
    /// which is where to look before trying again.
    pub fn look_with(mut self, command: render::Command) -> Self {
        if let ErrorKind::NotMade { look, .. } = &mut *self.kind {
            *look = Some(command);
        }
        self
    }

    /// [`Error::with_hint`] for a write that may have been carried out though it failed
    /// ([`Error::may_have_arrived`]): `hint` says so, and what to look for and where, and stands in
    /// for the general advice to check.
    pub fn with_arrival(self, hint: impl Into<String>) -> Self {
        self.with_hint(hint).having_said_arrival()
    }

    /// For a caller that has told the user already that the write may have been carried out, and
    /// where to look: the error does not say it again.
    pub fn having_said_arrival(mut self) -> Self {
        self.ctx.says_arrival = true;
        self
    }

    /// [`Error::with_hint`] for a thing that is not there where the command knows why: `hint` says
    /// it, and stands in for the general advice to check the name against a list.
    pub fn with_advice(mut self, hint: impl Into<String>) -> Self {
        self.ctx.advises = true;
        self.with_hint(hint)
    }

    /// Record the saved name of the instance the command ran against, unless one is already
    /// recorded. Done once, as the error leaves the command, by whatever knows the host it chose.
    pub fn on_instance(mut self, instance: impl Into<String>) -> Self {
        if self.ctx.instance.is_none() {
            self.ctx.instance = Some(instance.into());
        }
        self
    }

    /// Re-point a 404 at the thing the user named, keeping the request and the server's words.
    ///
    /// The classifier only knows the path: it cannot know that `/releases/tags/v9` was a tag the
    /// user typed. A [`ErrorKind::ResourceNotFound`] or [`ErrorKind::RouteNotFound`] becomes a
    /// `ResourceNotFound` for `kind` and `id`, with its request context and any server message
    /// intact; every other error, a missing repository included, passes through unchanged.
    pub fn retarget_not_found(
        mut self,
        kind: Resource,
        id: impl fmt::Display,
        slug: Option<&RepoSlug>,
    ) -> Self {
        let server_message = match &mut *self.kind {
            ErrorKind::ResourceNotFound { server_message, .. } => server_message.take(),
            ErrorKind::RouteNotFound { .. } => None,
            _ => return self,
        };
        *self.kind = ErrorKind::ResourceNotFound {
            kind,
            id: crate::http::redact::name(&id.to_string()).into_owned(),
            slug: slug.cloned(),
            org: None,
            server_message,
        };
        self
    }

    /// What a 404 said is not there, or `None` for any other error: the one place a command
    /// reads "the server answered not found", matching on the [`NotFound`] cases it means.
    pub fn not_found(&self) -> Option<NotFound> {
        match *self.kind {
            ErrorKind::ResourceNotFound { .. } => Some(NotFound::Object),
            ErrorKind::RepoNotFound { probed: false, .. } => Some(NotFound::Unprobed),
            ErrorKind::RepoNotFound { probed: true, .. } => Some(NotFound::Repository),
            ErrorKind::RouteNotFound { .. } => Some(NotFound::Route),
            _ => None,
        }
    }

    /// Whether the server answered that the thing asked for, or its endpoint, is not there:
    /// [`NotFound::Object`] or [`NotFound::Route`].
    ///
    /// A missing *repository* is not included: an explanation written for a missing object
    /// would hide that the repository itself could not be reached.
    pub fn is_not_found(&self) -> bool {
        matches!(self.not_found(), Some(NotFound::Object | NotFound::Route))
    }

    /// Whether the server answered 404 for the thing asked about, in either shape
    /// [`classify`] gives one: [`NotFound::Object`], or [`NotFound::Unprobed`] when nothing
    /// checked the repository. Not a repository the probe found missing (nothing in it will be
    /// found either), nor a missing route (the server cannot answer the question, which is not
    /// the same as answering "none").
    pub fn answered_not_found(&self) -> bool {
        matches!(self.not_found(), Some(NotFound::Object | NotFound::Unprobed))
    }

    /// How long the server asked to wait before it is asked again: the `Retry-After` of a 429 or
    /// a 503, for a loop that asks later rather than retrying at once.
    pub fn retry_after(&self) -> Option<Duration> {
        match *self.kind {
            ErrorKind::RateLimited { retry_after: Some(after), .. } => Some(after),
            _ => self.ctx.retry_after,
        }
    }

    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    pub fn exit_code(&self) -> i32 {
        self.kind.exit_code()
    }

    /// Whether a command acting on several things in turn should stop at this error rather
    /// than go on to the next: see [`ErrorKind::stops_a_batch`].
    pub fn stops_a_batch(&self) -> bool {
        self.kind.stops_a_batch()
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self::new(kind)
    }
}

impl fmt::Display for Error {
    /// The single-line summary. For the full three-part diagnostic, use
    /// [`render::render`], which is what the binary prints.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&render::error_headline(self))
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        use ErrorKind::*;
        match &*self.kind {
            // The one variant that wraps another error rather than describing one.
            Io(e) => Some(e),
            // Every other variant carries its cause as text (a server message, git's stderr, a
            // decoder's complaint), already rendered into the advice; there is no error value
            // behind it to chain to. Listed, not wildcarded, so a variant that does gain one is
            // wired here when it is added.
            Dns { .. }
            | Connect { .. }
            | Tls { .. }
            | TlsElsewhere { .. }
            | Timeout { .. }
            | BodyCut { .. }
            | Proxy { .. }
            | NoHostConfigured
            | UnknownHost { .. }
            | NotAuthenticated { .. }
            | JobTokenElsewhere { .. }
            | UnknownLogin { .. }
            | WebSessionMissing { .. }
            | WebSessionExpired { .. }
            | WebRefused { .. }
            | WebLoginFailed { .. }
            | WebAuthnRequired { .. }
            | TokenRejected { .. }
            | InsufficientScope { .. }
            | TwoFactorRequired { .. }
            | SignatureNotAccepted { .. }
            | SshSigning { .. }
            | SignatureClock { .. }
            | BasicAuthRefused { .. }
            | PasswordRequired { .. }
            | KeyringUnavailable { .. }
            | ConfigNotSaved { .. }
            | CredFilePermissions { .. }
            | Warning { .. }
            | TlsVerificationDisabled { .. }
            | ConnectionSetting { .. }
            | InsecureRedirectRefused { .. }
            | RedirectNotFollowed { .. }
            | RedirectRefused { .. }
            | OauthNotSupported { .. }
            | OauthAuthorizationDenied { .. }
            | OauthStateMismatch { .. }
            | OauthCallbackUnavailable { .. }
            | OauthTokenExchangeFailed { .. }
            | OauthEntropyUnavailable { .. }
            | OauthRefreshFailed { .. }
            | NotAGitRepo
            | RepoNotResolved { .. }
            | AmbiguousRemote { .. }
            | RemoteOnSeveralHosts(_)
            | RemoteHostUnknown { .. }
            | RepoNotFound { .. }
            | ResourceNotFound { .. }
            | RouteNotFound { .. }
            | Conflict { .. }
            | Validation { .. }
            | QuotaExceeded { .. }
            | Archived { .. }
            | StateConflict { .. }
            | NotMade { .. }
            | ChecksPending { .. }
            | ChecksFailed { .. }
            | RunFailed { .. }
            | RunHeadMismatch { .. }
            | CiFailed { .. }
            | DoctorFailed { .. }
            | CiPending { .. }
            | CiNoRuns { .. }
            | StillPending { .. }
            | PaginationDidNotTerminate { .. }
            | RateLimited { .. }
            | Forbidden { .. }
            | ServerError { .. }
            | UnexpectedStatus { .. }
            | Decode { .. }
            | Usage(_)
            | UnknownJsonField { .. }
            | JqCompile { .. }
            | Template { .. }
            | GitFailed { .. }
            | AgitRefused { .. }
            | UpdateAvailable { .. }
            | AnsweredNo
            | Upgrade(_)
            | TargetsFailed { .. }
            | PartlyDone { .. }
            | Cancelled { .. }
            | DryRunWithheld { .. } => None,
        }
    }
}

/// What a 404 said is not there, as [`Error::not_found`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotFound {
    /// The object asked for: the repository was found, the thing in it was not
    /// ([`ErrorKind::ResourceNotFound`]).
    Object,
    /// A repository-scoped 404 nothing checked the repository for (`RepoNotFound { probed:
    /// false }`): most often the object, but the repository may be missing too.
    Unprobed,
    /// The repository itself, confirmed by the probe (`RepoNotFound { probed: true }`).
    Repository,
    /// The endpoint: this server has no such route ([`ErrorKind::RouteNotFound`]).
    Route,
}

/// What a set of status checks was asked about, as the user would type it back.
///
/// [`ErrorKind::ChecksPending`] and [`ErrorKind::ChecksFailed`] carry one, so their headline names
/// the right thing and their advice re-runs the command that found them: `fjo pr checks 42` for a
/// pull request, `fjo commit status main` for a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckSubject {
    /// `fjo pr checks <index>`.
    PullRequest {
        /// The pull request index as the user typed it, without the `#`.
        index: String,
    },
    /// `fjo commit status <rev>`.
    Commit {
        /// The revision as the user typed it, or the full SHA when they typed none.
        rev: String,
        /// The commit the revision resolved to: what `fjo ci` is pointed at, because for
        /// `fjo ci` a branch name means that branch's open pull request.
        sha: crate::types::CommitSha,
    },
}

impl CheckSubject {
    /// What to put after `fjo ci logs` or `fjo ci watch` so it looks at the same commit's runs:
    /// the pull request's index, or the commit's full id. Not a short one: an id with no letter
    /// reads as a pull request number, and a short id may match a second commit by the time the
    /// hint is pasted.
    pub fn ci_target(&self) -> &str {
        match self {
            Self::PullRequest { index } => index,
            Self::Commit { sha, .. } => sha.as_str(),
        }
    }

    /// The subject in prose: `pull request 42`, `commit main`.
    pub fn describe(&self) -> String {
        match self {
            Self::PullRequest { index } => format!("pull request {index}"),
            Self::Commit { rev, .. } => format!("commit {}", render::prose_name(rev)),
        }
    }

    /// The command that shows these checks again, after `fjo` and before the `--host`/`-R` that
    /// [`command_with`](crate::error::render::command_with) adds: its words and its operand. The
    /// operand is quoted there, where a shell would split or expand it: a ref name may hold
    /// `$`, `(` or `;`.
    pub fn recheck(&self) -> (&'static str, &str) {
        match self {
            Self::PullRequest { index } => ("pr checks", index),
            Self::Commit { rev, .. } => ("commit status", rev),
        }
    }
}

/// What [`ErrorKind::RemoteOnSeveralHosts`] is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedName {
    pub remote: String,
    /// The name in the remote's URL.
    pub name: String,
    /// The hosts that go by it.
    pub hosts: Vec<String>,
    /// By an `ssh_host` setting, rather than by having it as their hostname.
    pub aliased: bool,
    /// The commands any one of which tells them apart.
    pub settle: Vec<render::Command>,
}

/// Several saved hosts, each of which may be the one a checkout is on. Kept by a command that went
/// on without a repository, for when it turns out to need the host after all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tie {
    /// One remote, on a name they share.
    Name(SharedName),
    /// Remotes that rank the same, each on its own. `saved` is
    /// [`ErrorKind::AmbiguousRemote`]'s.
    Remotes { candidates: Vec<RemoteCandidate>, saved: Option<String> },
    /// Remotes on one instance that cannot be used as it is saved, for the reason here.
    Unusable(String),
}

impl Tie {
    /// The error it was, for the command that has to know.
    pub fn error(&self) -> Error {
        Error::new(match self {
            Self::Name(shared) => ErrorKind::RemoteOnSeveralHosts(shared.clone()),
            Self::Remotes { candidates, saved } => {
                ErrorKind::AmbiguousRemote { candidates: candidates.clone(), saved: saved.clone() }
            }
            Self::Unusable(why) => return usage(why.as_str()),
        })
    }
}

/// When a [`ErrorKind::TargetsFailed`] failed: before anything was changed, or after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetsPhase {
    /// Checking each target before any is changed: nothing was changed.
    Check,
    /// Acting on each checked target: the targets that did not fail are done.
    Act,
}

/// Why one step of a [`ErrorKind::PartlyDone`] failed: the reason, and what the error that
/// stopped it carried — the request it was answering, its hint, and its exit code — so a partial
/// report loses none of what the error alone would have said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFailure {
    /// One line: the error's message, with the last thing git said for a git command and the
    /// scopes a token is short of.
    pub reason: String,
    /// The server's own words, on one line, where it sent any: for most refusals the only
    /// place the cause is named.
    pub server_message: Option<String>,
    /// `PUT /api/packages/…`, when the step was a request.
    pub request: Option<String>,
    /// The HTTP status the server answered with, if it answered.
    pub status: Option<u16>,
    /// The command's own explanation, as [`Error::with_hint`] attached it.
    pub hint: Option<String>,
    /// What to do about it, from [`StepFailure::with_remedy`].
    pub remedy: render::Remedy,
    /// The commands that do the rest of a target that was partly done, in order: what is run
    /// instead of the command on that target again.
    pub finish: Vec<render::Carried>,
    /// Where the step may have been done all the same, that and how to find out
    /// ([`render::arrival`]).
    pub arrival: Option<String>,
    /// The error's exit code.
    pub exit: i32,
}

impl StepFailure {
    /// The failure `err` describes, with `reason` as its one line.
    pub fn new(reason: impl Into<String>, err: &Error) -> Self {
        let request = match (&err.ctx.method, &err.ctx.path) {
            (Some(method), Some(path)) => Some(format!("{method} {path}")),
            (None, _) | (_, None) => None,
        };
        Self {
            reason: reason.into(),
            server_message: err.kind.server_message(),
            request,
            status: err.ctx.status,
            hint: err.ctx.hint.clone(),
            remedy: render::Remedy::default(),
            finish: Vec::new(),
            arrival: render::arrival(err, None),
            exit: err.exit_code(),
        }
    }

    /// The failure `err` describes, and what `err` alone would have said to do about it.
    pub fn with_remedy(err: &Error) -> Self {
        Self { remedy: render::remedy(err), ..Self::from(err) }
    }
}

impl From<&Error> for StepFailure {
    fn from(err: &Error) -> Self {
        // What the full message says in a line of its own, and a one-line report would lose.
        let detail = match err.kind() {
            ErrorKind::GitFailed { stderr, .. } => {
                stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_owned)
            }
            ErrorKind::InsufficientScope { needed, .. } if !needed.is_empty() => {
                Some(format!("needs {}", needed.join(", ")))
            }
            ErrorKind::PartlyDone { failed, .. } => {
                let steps = failed.iter().map(|(step, why)| format!("{step}: {}", why.reason));
                Some(steps.collect::<Vec<_>>().join("; "))
            }
            _ => None,
        };
        let finish = match err.kind() {
            ErrorKind::PartlyDone { retry, .. } => retry.clone(),
            _ => Vec::new(),
        };
        let why = Self::new(detail.map_or_else(|| err.to_string(), |d| format!("{err}: {d}")), err);
        Self { finish, ..why }
    }
}

impl From<&str> for StepFailure {
    /// A reason with no error behind it: exit 1, nothing more to show.
    fn from(reason: &str) -> Self {
        Self {
            reason: reason.to_owned(),
            server_message: None,
            request: None,
            status: None,
            hint: None,
            remedy: render::Remedy::default(),
            finish: Vec::new(),
            arrival: None,
            exit: 1,
        }
    }
}

/// What we know about the request that failed. Every field is optional because errors can
/// originate before a request exists (config problems) or after it is gone (decode errors).
#[derive(Debug, Default, Clone)]
pub struct RequestCtx {
    pub host: Option<String>,
    /// The instance's web address, with the scheme and any subpath it is served under.
    pub web_root: Option<String>,
    pub login: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub repo: Option<String>,
    pub status: Option<u16>,
    /// Where the credential came from. Lets a 401 message say *which* token was rejected,
    /// which is the difference between an actionable error and a confusing one.
    pub token_source: Option<TokenSource>,
    /// What kind of credential it was. Decides whether a 401 advises creating a new token or
    /// logging in again.
    pub credential_kind: Option<CredentialKind>,
    /// The saved name of the instance the command ran against, from [`Error::on_instance`]. A
    /// remedy that names a repository with `-R` names this host with it, so the command reaches
    /// the same instance from wherever it is pasted.
    pub instance: Option<String>,
    /// The command's explanation of the failure, from [`Error::with_hint`]. Kept here rather
    /// than on [`Error`] so that `Error` stays two pointers wide.
    pub hint: Option<String>,
    /// The body of a write a dry run withheld, masked as the dry run shows it: what lets the
    /// remedy show the whole request as the report does. `None` for every other error.
    pub withheld_body: Option<crate::dry_run::WithheldBody>,
    /// The targets of a command this failure ended, from [`Error::ending`]. Said on stderr by
    /// the command, and in the JSON error report.
    pub batch: Option<Box<Batch>>,
    /// Whether the connection never opened, from [`Error::unsent`]. See [`Error::never_sent`].
    pub unsent: bool,
    /// Whether the command was `auth login`, from [`Error::while_logging_in`].
    pub logging_in: bool,
    /// Whether the hint says that the write may have been carried out and how to find out, from
    /// [`Error::with_arrival`], so that it is not said again in general words.
    pub says_arrival: bool,
    /// Whether the hint is all the advice there is to give, from [`Error::with_advice`].
    pub advises: bool,
    /// How long the server asked to be left alone (`Retry-After`), on any status. Read by
    /// [`Error::retry_after`].
    pub retry_after: Option<Duration>,
    /// Which root the request was sent under: what decides whether a remedy can name a
    /// `fjo api` command for it.
    pub route: Route,
}

/// What became of several targets when a failure every later one would meet
/// ([`Error::stops_a_batch`]) ended the command: that failure alone names none of them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Batch {
    /// Each target that failed, as the user named it, the one it ended at last.
    pub failed: Vec<(String, StepFailure)>,
    /// The targets after it, never tried.
    pub not_tried: Vec<String>,
}

/// The root a request is sent under.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The API root, `/api/v1`: what `fjo api` sends to. Every request built from a
    /// [`Request`](crate::http::Request) path, and the default for a context built by hand.
    #[default]
    Api,
    /// The web root: a release asset, a raw file, an OAuth or OpenID endpoint. `fjo api` cannot
    /// send it, whatever its path says.
    Web,
}

/// What kind of credential was presented, as distinct from [`TokenSource`]'s *where it came
/// from*.
///
/// Both are needed to explain a 401. "The token in your keyring was rejected" and "your OAuth
/// session expired" are the same status code from the same place, with different remedies: one
/// asks you to make a new token, the other to log in again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// A personal access token. Opaque, and does not expire.
    Pat,
    /// An OAuth2 access token. A JWT, and expires within the hour.
    Oauth2,
    /// No token at all: each API request is signed with an SSH key.
    SshSignature,
}

/// Why Forgejo did not accept a login and password (`services/auth/method/basic.go`). A code
/// refused when none was sent is one being asked for: [`ErrorKind::TwoFactorRequired`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasicRefusal {
    /// The account has a security key, and then no password signs in to the API.
    SecurityKeyEnrolled,
    /// The two-factor code.
    InvalidOtp,
    /// The instance takes no password on its API (`ENABLE_BASIC_AUTHENTICATION = false`).
    Disabled,
    /// The login, the password, or an account that may not sign in: Forgejo's message says which.
    NotAccepted,
}

/// Why a request could not be signed with an SSH key: a local problem, found before or while
/// signing, each with its own way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignFailure {
    /// `$SSH_AUTH_SOCK` is unset, or nothing answers on it.
    AgentUnavailable,
    /// ssh-agent signing needs a Unix socket, which this platform has not.
    AgentUnsupported,
    /// The agent answered, but not with what was asked.
    AgentRefused,
    /// The agent took the request and gave no answer in time: a key added with `ssh-add -c`
    /// whose confirmation nobody gave, or an agent that is wedged.
    AgentNoAnswer,
    /// Every signature came so long after it was asked for that Forgejo might not take it any more:
    /// a key whose use somebody confirms slowly each time.
    AgentTooSlow,
    /// The agent signed an RSA key with SHA-1 (`ssh-rsa`) rather than `rsa-sha2-512`: an
    /// OpenSSH older than 7.2, or an agent that ignores the flag asking for SHA-512.
    AgentNoRsaSha512,
    /// The agent holds no usable key, or not the one named.
    KeyNotInAgent,
    /// The agent holds several usable keys and none was named; their fingerprints.
    AgentKeyAmbiguous(Vec<String>),
    /// The key file is encrypted and nobody can be asked for its passphrase.
    EncryptedKeyNoPrompt,
    /// A key type Forgejo does not verify (ECDSA, DSA, a security key); its name.
    UnsupportedKeyType(String),
    /// An RSA key file: fjo signs RSA only through ssh-agent.
    RsaFile,
    /// The key file cannot be read or parsed, or its passphrase is wrong; why.
    Unreadable(String),
}

/// What a login authenticates with: a token, or an SSH key that signs its requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    Token,
    SshKey,
}

impl Proof {
    /// The credential, named in a sentence.
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::SshKey => "SSH key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    Keyring { entry: String },
    File { path: PathBuf },
    Env { var: String },
    Flag,
}

/// What a web route answered instead of doing what it was asked ([`ErrorKind::WebRefused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebAnswer {
    /// The server's own words.
    Said(String),
    /// A page or an empty body, with no words to pass on.
    Silent,
    /// A redirect to the same route under a new name: the repository, or its owner, was renamed
    /// or transferred. Nothing was done. A repository's names are `owner/name`, an owner's are
    /// the owner's alone. `by_url` is whether the command line named it with the URL of a page in
    /// it, which `-R` cannot contradict.
    Moved { from: String, to: String, by_url: bool },
    /// A redirect elsewhere, masked. `account` is whether it is to a page of the user's own
    /// (`/user/…`), which has to be dealt with first: a password change, or setting up two-factor
    /// authentication.
    Redirected { to: String, account: bool },
}

/// Why the OAuth redirect never arrived. Two shapes, one variant, because the facts differ
/// but the remedy converges on the same two commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackFailure {
    /// The loopback socket could not be bound at all.
    Bind(String),
    /// Bound fine, but nothing came back within this many seconds.
    Timeout(u64),
}

/// What went wrong in a TLS connection that never got as far as a request. Each has its own
/// remedy, and none goes differently on a second attempt, so none is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsProblem {
    /// The certificate is signed by a CA this machine does not trust: the corporate or
    /// self-hosted case, whose remedy is the trust store.
    UntrustedIssuer,
    /// Any other certificate failure: expired, or for another host name.
    Certificate,
    /// The server wants a client certificate (mutual TLS): its `CertificateRequired` or
    /// `BadCertificate` alert. The remedy is this end's certificate, the host's `client_cert`
    /// setting, not the server's.
    ClientCertificate,
    /// The server answered the handshake in plain HTTP: the port is right, and `https://` is
    /// what is wrong.
    Plaintext,
    /// The two ends could not agree on a handshake: no common protocol version or cipher, or a
    /// reply that is not TLS at all.
    Handshake,
}

/// Why a file of the configuration was not saved ([`ErrorKind::ConfigNotSaved`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotSaved {
    /// Another fjo, process `by`, was saving it for all of `waited`.
    Locked { by: Option<u32>, waited: Duration },
    /// It is a link to `target`, which fjo may not change: a secrets or dotfiles manager keeps it.
    Managed { target: PathBuf },
}

/// Why a redirect chain was not followed ([`ErrorKind::RedirectRefused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectRefusal {
    /// More than `limit` redirects in a row: a loop, most often.
    TooMany { limit: usize },
    /// A signed request that the instance, reached over `http`, sent on to its `https` address
    /// `root`, for which it would have to be signed again.
    SignedUpgrade { root: String },
    /// A redirect to a `scheme:` URL. fjo follows only `http` and `https`: another scheme could
    /// read a local file or hand the request to another program.
    NotHttp { scheme: String },
    /// A signed request sent somewhere the server chose. A signature is good on any instance that
    /// has the key, so only what fjo asked for itself is signed. `renamed` is the repository's new
    /// name, when that is all that differs.
    Signed { renamed: Option<RepoSlug> },
}

/// Which phase of a request timed out. Distinguishing these matters: a connect timeout is
/// a network problem, a body timeout usually is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connect,
    /// Sending the request's body.
    Send,
    Headers,
    Body,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyringCause {
    /// No credential backend at all — on Linux, typically no D-Bus session. This is the
    /// normal case over SSH, in containers, and in CI, so it must never be fatal.
    NoBackend,
    Locked,
    Denied,
    Timeout,
    Other(String),
}

/// What clears an [`ErrorKind::Warning`].
///
/// A warning carries its own remedy, rendered as its `what to do`, because the generic one
/// (`fjo --help`) clears none of them: a problem in a file is cleared by editing that file or by
/// the command that rewrites it, one in the environment by the shell that set it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningFix {
    /// A saved host name carries credentials: remove them from the name, shown `masked`, in the
    /// file at `path`. A token for `host`, the name as fjo uses it, is saved by `fjo auth login`.
    RemoveCredentials { masked: String, host: String, path: PathBuf },
    /// A saved host name does not read as a host: the `fjo auth logout` commands that remove
    /// the entry, one per login and the last taking the entry with it, or the one that removes
    /// an entry with no login.
    LogOut(Vec<String>),
    /// A saved host name carries credentials and is kept as written (without them it names an
    /// instance another entry is saved for, or it does not read as a host): remove them from the
    /// name, shown `masked`, in the file at `path`, or remove the entry with the `fjo auth logout`
    /// commands in `logout` (as [`WarningFix::LogOut`]'s). `logout` is empty when another entry is
    /// printed alike, so no command can select this one.
    RemoveCredentialsOrEntry { masked: String, path: PathBuf, logout: Vec<String> },
    /// An imported alias was skipped because one by that name exists: importing `file` again
    /// with `--clobber` replaces it. `file` is as given, `-` for stdin, which is read once and so
    /// is saved to a file before importing again.
    ReplaceAlias { file: String },
    /// An alias has the name of a command fjo now has, so the command runs and the alias never
    /// does: save its expansion under `to` (a name nothing has) and remove this one.
    RenameAlias { name: String, to: String, expansion: String },
    /// An imported alias was refused: correct `name` in `file`, then import it again.
    CorrectAlias { name: String, file: String },
    /// `fjo auth login --login asked` was given a credential (`with`) that authenticates as
    /// someone else: a login filed under `asked` is by a token `asked` created, or a key on
    /// `asked`'s account, logged in with on `host`.
    LogInAs { asked: String, host: String, with: Proof },
    /// Environment variables fjo reads that only the shell that set them can clear.
    Unset(Vec<String>),
    /// The environment variable `var` holds a value fjo does not read: set it to one of
    /// `values`, the ones it does.
    SetOneOf { var: String, values: Vec<String> },
    /// `config.toml` at `path` holds keys this build does not know: a newer fjo applies them,
    /// and deleting them from the file drops them.
    UpgradeOrDelete { path: PathBuf },
    /// The section of `config.toml` at `path` named `section` is about an address fjo does not
    /// use: the `fjo config set` commands that make its settings for the saved host it names.
    SetForHost { section: String, commands: Vec<String>, path: PathBuf },
    /// A configured header's value is `$var`, unset in this environment, so the header was not
    /// sent to `host`: export `var`, or drop `header` from the host's settings.
    SetOrDropHeader { var: String, header: String, host: String },
    /// An instance setting `hosts.toml` holds in a form fjo cannot use, left out: set
    /// `key` again for `host` if it is wanted.
    SetAgain { key: crate::config::InstanceKey, host: String },
    /// A preference `config.toml` holds in a form fjo cannot use: set `key` again, for `host` when
    /// it is a host's own, or unset it. `edit` is the file to correct where no command reaches the
    /// setting: a host's section whose name `--host` does not take.
    SetPref { key: crate::config::PrefKey, host: Option<String>, edit: Option<PathBuf> },
    /// A `client_key` with no `client_cert`, left out: a key is set after its
    /// certificate, so the way back is `client_cert` first, then `client_key`, for `host`.
    SetCertFirst { host: String },
    /// A header of `host`'s settings no request can carry, left out: remove it, or set it `again`
    /// when it is the value that is wrong rather than the name.
    RemoveHeader { header: String, host: String, again: bool },
}

/// A single field-level complaint from a 422 response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: Option<String>,
    pub message: String,
}

/// One step of repository resolution, recorded so a failure can show its work rather than
/// just saying "could not determine repository".
#[derive(Debug, Clone)]
pub struct Attempt {
    pub what: &'static str,
    pub outcome: String,
}

impl Attempt {
    pub fn new(what: &'static str, outcome: impl Into<String>) -> Self {
        Self { what, outcome: outcome.into() }
    }
}

/// One failed status check, exactly as the checks table showed it.
///
/// A status check is a name, a state and a URL, and that really is all the API offers. The URL
/// is the only pointer to the log that is correct for *both* Forgejo Actions and an external CI
/// system posting through the commit-status API, which is why it is carried rather than a run
/// id: a run id would be right only for the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCheck {
    /// The check's name — its `context`, which is what the CHECK column shows.
    pub name: String,
    /// The check's own `target_url`, when it published one.
    pub url: Option<String>,
}

impl FailedCheck {
    pub fn new(name: impl Into<String>, url: Option<String>) -> Self {
        Self { name: name.into(), url: url.filter(|u| !u.trim().is_empty()) }
    }
}

/// One failed Actions run, as `fjo ci` reports it inside [`ErrorKind::CiFailed`].
///
/// Unlike [`FailedCheck`], this *is* an Actions run, so it carries the run id: `fjo ci` found it
/// by listing Actions runs for a commit, never through the commit-status API, so there is no
/// external-CI case for the id to be wrong about. The workflow file is carried as well because a
/// push typically starts several workflows, and "run 6442 failed" means nothing to someone who
/// thinks of their CI as `ci.yml` and `release.yml`.
///
/// `#[non_exhaustive]` because this crate is published and a later need (an attempt number, a
/// duration) must not be a breaking change; build one with [`FailedRun::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FailedRun {
    /// The run's database id, which is what `fjo run view` and the API path take.
    pub id: crate::types::ids::RunId,
    /// The workflow file, `ci.yml` — the run's `workflow_id`, which Forgejo sets to the file name.
    pub workflow: String,
    /// How the run ended: `failure` or `cancelled`. Forgejo has no separate conclusion — a run's
    /// status *is* its outcome — so this is that status.
    pub conclusion: String,
    /// The names of the jobs that failed, when they were fetched. Empty means "not known", not
    /// "none": a run can be cancelled before any job ran.
    pub failed_jobs: Vec<String>,
    /// The run's web URL, when the API gave one.
    pub url: Option<String>,
}

impl FailedRun {
    /// A failed run. A blank `url` is stored as `None`, for the same reason as
    /// [`FailedCheck::new`]: the renderer decides whether to print a URL on exactly that.
    pub fn new(
        id: impl Into<crate::types::ids::RunId>,
        workflow: impl Into<String>,
        conclusion: impl Into<String>,
        failed_jobs: Vec<String>,
        url: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            workflow: workflow.into(),
            conclusion: conclusion.into(),
            failed_jobs,
            url: url.filter(|u| !u.trim().is_empty()),
        }
    }
}

/// What a refused AGit push leaves the user able to do.
///
/// AGit's entire protocol is `git push`, so the server's reason arrives as `remote:` lines on
/// git's stderr and nowhere else — there is no status code and no JSON body to classify. Three
/// of those reasons have a specific remedy; the fourth is the honest admission that this one is
/// not recognised, because inventing a cause for an unknown refusal is how a tool sends someone
/// after the wrong problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgitRemedy {
    /// The update was not a fast-forward. Pushing the same topic again is how an AGit pull
    /// request is updated, and an amended or rebased history needs `--force-push`.
    ForcePush,
    /// The instance does not accept git push options, which AGit needs to carry the title and
    /// description. Nothing on the client side changes that.
    PushOptionsDisabled,
    /// `refs/for/<base>` arrived without a topic, which Forgejo refuses.
    TopicRequired,
    /// Not a refusal this build recognises. git's stderr is the whole diagnosis.
    Unrecognised,
}

impl AgitRemedy {
    /// Classify git's stderr.
    ///
    /// The order of the tests is load-bearing: an instance without push options prints
    /// `rejected` alongside its own message, so the specific check has to run before the
    /// general one or every such refusal would be reported as an amended history.
    pub fn from_stderr(stderr: &str) -> Self {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("does not support push options") {
            Self::PushOptionsDisabled
        } else if lower.contains("non-fast-forward")
            || lower.contains("fetch first")
            || lower.contains("rejected")
        {
            Self::ForcePush
        } else if lower.contains("topic") {
            Self::TopicRequired
        } else {
            Self::Unrecognised
        }
    }
}

/// Why a fetch made by `fjo upgrade` failed, coarsely: the one distinction a script can act on.
///
/// It exists so that [`ErrorKind::exit_code`] can keep its promise for this command too — 6 is
/// "the network", 8 is "wait and retry" — without `fjo upgrade` handing back the transport's
/// own variants, whose advice is written for a Forgejo instance and would send someone to
/// `fjo auth status` over a failed download from github.com.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FetchFailure {
    /// DNS, connect, TLS, proxy or timeout: nothing was received.
    Network,
    /// The server said to slow down — for the release list, GitHub's unauthenticated limit of
    /// 60 requests an hour per address.
    RateLimited,
    /// Anything else: an unexpected status, a body that is not what was asked for.
    Other,
}

/// What stopped `fjo upgrade` from replacing the running binary.
///
/// One enum under one [`ErrorKind`] variant, in the manner of [`AgitRemedy`], because these
/// share a subject (this binary, on this machine) and differ only in the remedy. Every arm is
/// either a refusal made before anything was touched or a failure that left the installed
/// binary exactly as it was, and the renderer says so for the second kind.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpgradeProblem {
    /// The list of releases could not be fetched or read, so there is no newest version to
    /// compare against. Never reported as "up to date".
    ReleaseList { url: String, cause: String, failure: FetchFailure },
    /// The list was read and holds no release of fjo: nothing tagged `vX.Y.Z` that is neither
    /// a draft nor a prerelease.
    NoRelease { url: String, listed: usize },
    /// A release asset could not be downloaded, or arrived the wrong size.
    Download { url: String, cause: String, failure: FetchFailure },
    /// There is no published build for the platform this binary was compiled for.
    UnsupportedPlatform { os: String, arch: String },
    /// The release exists but was published before releases carried a bare binary, so there is
    /// nothing for `fjo upgrade` to download. `install_dir` is where the running binary lives,
    /// so the installer command in the advice replaces *this* copy.
    PredatesSelfUpdate { tag: String, target: String, install_dir: PathBuf },
    /// Neither the bare binary nor the archive exists under that tag for this target.
    NoSuchRelease { tag: String, target: String },
    /// The downloaded bytes do not hash to the published checksum.
    ChecksumMismatch { asset: String, expected: String, actual: String },
    /// The downloaded binary did not run, or reported a version other than the one asked for.
    Unusable { asset: String, expected_version: String, cause: String },
    /// The directory holding the binary cannot be written by this user.
    NotWritable { dir: PathBuf, cause: String },
    /// The binary lives in a Cargo bin directory, so `cargo install` owns it.
    CargoManaged { path: PathBuf },
    /// The binary is running inside the official container image.
    ContainerImage { path: PathBuf },
    /// Everything was verified and the final rename failed.
    Replace { path: PathBuf, cause: String },
}

/// What a [`ErrorKind::ResourceNotFound`] was about.
///
/// The renderer chooses its remedy from this — `fjo pr list` for a pull request, `fjo label list`
/// for a label — so it is an enum rather than the display string, which a typo would have turned
/// into the generic advice without a word of complaint.
///
/// `#[non_exhaustive]` for the same reason as [`ErrorKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resource {
    Asset,
    Attachment,
    Branch,
    BranchProtection,
    Collaborator,
    Comment,
    Commit,
    /// A path in the repository's tree.
    File,
    GpgKey,
    Issue,
    /// A job of a workflow run.
    Job,
    /// An SSH or deploy key.
    Key,
    Label,
    Member,
    Milestone,
    Org,
    Package,
    PullRequest,
    PushMirror,
    /// A git reference, `refs/heads/main`.
    Ref,
    Release,
    Review,
    ReviewComment,
    Runner,
    Secret,
    Tag,
    TagProtection,
    Team,
    /// An access token.
    Token,
    Topic,
    TrackedTime,
    User,
    Variable,
    Webhook,
    WikiPage,
    Workflow,
    WorkflowRun,
    /// Anything else, by the name the message should use.
    Other(&'static str),
}

impl Resource {
    /// The name a message uses: `pull request`, `release asset`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Asset => "release asset",
            Self::Attachment => "attachment",
            Self::Branch => "branch",
            Self::BranchProtection => "branch protection rule",
            Self::Collaborator => "collaborator",
            Self::Comment => "comment",
            Self::Commit => "commit",
            Self::File => "file",
            Self::GpgKey => "GPG key",
            Self::Issue => "issue",
            Self::Job => "workflow job",
            Self::Key => "key",
            Self::Label => "label",
            Self::Member => "member",
            Self::Milestone => "milestone",
            Self::Org => "organization",
            Self::Package => "package",
            Self::PullRequest => "pull request",
            Self::PushMirror => "push mirror",
            Self::Ref => "ref",
            Self::Release => "release",
            Self::Review => "review",
            Self::ReviewComment => "review comment",
            Self::Runner => "runner",
            Self::Secret => "secret",
            Self::Tag => "tag",
            Self::TagProtection => "tag protection rule",
            Self::Team => "team",
            Self::Token => "token",
            Self::Topic => "topic",
            Self::TrackedTime => "tracked time",
            Self::User => "user",
            Self::Variable => "variable",
            Self::Webhook => "webhook",
            Self::WikiPage => "wiki page",
            Self::Workflow => "workflow",
            Self::WorkflowRun => "workflow run",
            Self::Other(name) => name,
        }
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// `#[non_exhaustive]` because this crate is published: adding a variant on a spec bump
/// must not be a breaking change for downstream matches.
#[derive(Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    // ---------------------------------------------------------------- transport
    Dns {
        host: String,
    },
    Connect {
        host: String,
        port: u16,
        cause: String,
        /// The scheme the request actually used, so the remedy can repeat it instead of
        /// asserting one.
        ///
        /// Without this the advice hardcoded `https://`, which is wrong in the case that
        /// matters most: a plain-HTTP instance on a private address whose connection was
        /// refused would be told to try `https://<host>` and to re-login with a bare
        /// `<host>:3000`. A bare host makes `config::hosts::scheme_for` guess https for
        /// anything non-loopback, so following that advice lands the reader in
        /// [`TlsProblem::Plaintext`] — the renderer walking someone out of one failure and
        /// into another.
        scheme: String,
    },
    Tls {
        /// `host[:port]`, as the request named it.
        host: String,
        cause: String,
        /// Which TLS failure, for its remedy.
        problem: TlsProblem,
    },
    /// A TLS failure on a host that is not the instance: one it redirected to (object storage, a
    /// CDN), or one a command was given the URL of. fjo reaches such a host with the system's CAs
    /// alone and no client certificate, so the instance's `ca_file` and `client_cert` are no
    /// remedy: that host's own certificate, or the system's trust store, is.
    TlsElsewhere {
        /// `host[:port]` of that host.
        host: String,
        cause: String,
        problem: TlsProblem,
    },
    Timeout {
        host: String,
        /// How long it was; zero when only the transport knows.
        after: Duration,
        phase: Phase,
        /// The limit was the user's `http_timeout`, which is then `after`: nothing had moved for
        /// that long.
        stalled: bool,
    },
    /// The connection was lost while the body of an answer was arriving. The server had carried
    /// the request out by then; what is missing is the rest of what it said.
    BodyCut {
        /// `host[:port]`, as the request named it.
        host: String,
        cause: String,
    },
    Proxy {
        proxy: String,
        cause: String,
    },

    // ---------------------------------------------------------- config and auth
    NoHostConfigured,
    UnknownHost {
        given: String,
        known: Vec<String>,
    },
    NotAuthenticated {
        host: String,
    },
    /// A Forgejo Actions job named another instance than the one it runs on, and has only the
    /// token the runner made for the job, which is for that one.
    JobTokenElsewhere {
        host: String,
        instance: Option<String>,
    },
    /// `--login`, or the variable `var`, names a login the host has none of: a usage error, which
    /// says which logins the host does have and how to add the one named.
    UnknownLogin {
        host: String,
        login: String,
        var: Option<&'static str>,
        known: Vec<String>,
    },
    /// No web session is filed for this host, and one is required: the route being asked for is
    /// not in the API, so an API token cannot substitute.
    WebSessionMissing {
        host: String,
    },
    /// A web session existed but could not be renewed, because the long-lived remember token is
    /// gone: expired, revoked by "log out everywhere", or invalidated by a password change.
    ///
    /// Distinct from [`ErrorKind::WebSessionMissing`] because the remedy is the same command but
    /// the cause is not, and a user who just logged in deserves to be told that it lapsed rather
    /// than that it was never there.
    WebSessionExpired {
        host: String,
    },
    /// A web route did not do what it was asked. Those routes have no error format of their own:
    /// `answer` is what could be read of one, and the status decides the exit code.
    WebRefused {
        /// The path on the instance, without its query.
        path: String,
        status: u16,
        answer: WebAnswer,
    },
    /// Forgejo refused the password (or the second factor) at `/user/login`.
    ///
    /// `reason` is the server's own flash message where one could be read, because Forgejo
    /// distinguishes cases this tool should not try to re-derive — a wrong password, a disabled
    /// account, a login source that forbids password auth.
    WebLoginFailed {
        host: String,
        reason: Option<String>,
    },
    /// The account's second factor is WebAuthn, which has no headless completion.
    WebAuthnRequired {
        host: String,
    },
    TokenRejected {
        host: String,
        login: Option<String>,
        settings_url: String,
    },
    /// Forgejo token scopes are `read:<area>` / `write:<area>` and are fixed at creation —
    /// they cannot be added to an existing token. `have` is `None` when the API does not
    /// tell us, and the message says so rather than guessing.
    InsufficientScope {
        host: String,
        needed: Vec<String>,
        have: Option<Vec<String>>,
        settings_url: String,
    },
    TwoFactorRequired {
        host: String,
    },
    /// A login and password were not accepted for a request that takes nothing else.
    BasicAuthRefused {
        host: String,
        reason: BasicRefusal,
        server_message: Option<String>,
    },
    /// A request that takes a login and password was sent with a token or a signature, which may
    /// be as good as ever.
    PasswordRequired {
        host: String,
    },
    /// A request signed with the login's SSH key was answered as nobody's: Forgejo did not take
    /// the signature, which it says in no other way.
    SignatureNotAccepted {
        host: String,
        login: Option<String>,
    },
    /// A request could not be signed with the login's SSH key (`key` is its path, its
    /// fingerprint or `ssh-agent`), so it was not sent.
    SshSigning {
        host: String,
        key: String,
        failure: SignFailure,
    },
    /// The answer to a signed request shows that the server's clock and this machine's are too far
    /// apart for its signature to count: Forgejo takes one for about twenty seconds, and answers
    /// anything else as if there were no login. So the answer is not used.
    SignatureClock {
        host: String,
        /// How far the server's clock is ahead of this machine's; negative when it is behind.
        ahead_secs: i64,
    },
    /// A file of the configuration was not saved, for a reason that is not the disk's.
    ConfigNotSaved {
        /// As the user knows it: the link, not what it leads to.
        path: PathBuf,
        why: NotSaved,
    },
    KeyringUnavailable {
        cause: KeyringCause,
    },
    CredFilePermissions {
        path: PathBuf,
        mode: u32,
    },
    /// A warning, never a failure: something fjo worked around and carried on past, such as a
    /// name `hosts.toml` saves a host under that fjo can use only in part, or an alias an import
    /// skipped. `problem` is the headline; `fix` is what clears it.
    Warning {
        problem: String,
        fix: WarningFix,
    },
    /// A warning, never a failure: `--insecure-skip-tls-verify` or the host's `insecure` setting
    /// turned certificate verification off, so the token travels over a connection nothing
    /// authenticates. `source` says which, so the advice names what to undo.
    TlsVerificationDisabled {
        source: crate::http::InsecureSource,
    },
    /// An instance setting in `hosts.toml` cannot be used: a PEM file that will not read or
    /// parse, or a header the configuration may not carry. Raised before any request.
    ConnectionSetting {
        host: String,
        key: crate::config::InstanceKey,
        /// The header at fault, when `key` is `headers`.
        header: Option<String>,
        path: Option<PathBuf>,
        reason: String,
    },
    /// With certificate verification off, the server redirected to a different origin, and the
    /// redirect was not followed: the relaxation covers the instance, not wherever it points.
    InsecureRedirectRefused {
        from: String,
        to: String,
    },
    /// The server redirected a request somewhere fjo does not follow: outside the instance, unless
    /// it is one that may leave ([`crate::http::transport::Redirects`]), since an answer from
    /// elsewhere is not the instance's; or, for a write, to anything but the same request.
    RedirectNotFollowed {
        from: String,
        to: String,
        write: bool,
    },
    /// A redirect chain fjo would not follow to its end: it ran past the redirect limit, or
    /// pointed at a URL that is neither `http` nor `https`. The server answers the same way
    /// every time, so it is never retried.
    RedirectRefused {
        reason: RedirectRefusal,
        /// Where the redirect that was refused pointed, masked.
        location: String,
    },

    // ------------------------------------------------------------------- OAuth2
    /// The instance answers nothing at the OAuth2 endpoints. Usually an older Forgejo, or an
    /// administrator who emptied `[oauth2] DEFAULT_APPLICATIONS`.
    OauthNotSupported {
        host: String,
        tried: Vec<String>,
    },
    /// The browser came back with `error=`, most often `access_denied` — the Authorize button
    /// was not clicked.
    OauthAuthorizationDenied {
        host: String,
        error: String,
        description: Option<String>,
    },
    /// The `state` on the callback did not match the one we sent. No code was exchanged.
    OauthStateMismatch {
        host: String,
    },
    /// The loopback listener could not be bound, or nothing arrived before the deadline.
    OauthCallbackUnavailable {
        host: String,
        port: Option<u16>,
        reason: CallbackFailure,
    },
    /// The token endpoint refused the authorization code.
    OauthTokenExchangeFailed {
        host: String,
        error: String,
        description: Option<String>,
    },
    /// The operating system's random source refused. Effectively impossible on a working
    /// system, but a login cannot proceed without unguessable values, and silently continuing
    /// with predictable ones would defeat both PKCE and the state check.
    OauthEntropyUnavailable {
        cause: String,
    },
    /// The refresh token is spent or expired. Forgejo's default refresh lifetime is 730 hours,
    /// so this is what a month-old session looks like.
    OauthRefreshFailed {
        host: String,
        login: String,
        reason: Option<String>,
    },

    // -------------------------------------------------------- context resolution
    NotAGitRepo,
    RepoNotResolved {
        tried: Vec<Attempt>,
    },
    AmbiguousRemote {
        candidates: Vec<RemoteCandidate>,
        /// The `owner/name` this checkout has as its default without the host it is on, which is
        /// then what is open.
        saved: Option<String>,
    },
    /// An SSH remote on a name that several saved hosts go by. Not a guess to make: a pick would
    /// send a write to the wrong instance.
    RemoteOnSeveralHosts(SharedName),
    RemoteHostUnknown {
        remote: String,
        host: String,
        /// The configured host an SSH remote's `host` is most likely an alias of, for the advice.
        ssh_alias_for: Option<String>,
    },

    // ------------------------------------------------------------ API semantics
    /// A repository-scoped 404 that the disambiguation probe did not resolve to an inner object.
    ///
    /// [`probed`](ErrorKind::RepoNotFound::probed) is the difference between the two cases this
    /// carries, and it decides the headline. `true` means `GET /repos/{owner}/{repo}` was asked
    /// and 404'd too: the repository really is unreachable, ambiguously between "does not
    /// exist", "private and the token lacks scope", and "wrong host", so the message names all
    /// three. `false` means nobody asked — and the message must not then claim the repository
    /// was not found, because that is an assertion made on no evidence.
    RepoNotFound {
        slug: String,
        host: String,
        login: Option<String>,
        /// Whether `GET /repos/{owner}/{repo}` was actually run and came back 404.
        ///
        /// `false` when the probe was turned off (`Client::probe_404(false)`, which bulk loops
        /// do) or when the probe itself failed, so the repository's existence is simply unknown.
        /// Collapsing the two used to make a never-checked 404 report "could not find the
        /// repository perf3ct/fjo" on no evidence — and once `server_message` was added, that
        /// headline could sit directly above a server sentence contradicting it.
        probed: bool,
        /// What the server said, when it said anything beyond "not found".
        ///
        /// The same slot, and the same reason, as [`ErrorKind::ResourceNotFound::server_message`]
        /// below — and it is needed here for a reason that is easy to miss: with the
        /// disambiguation probe turned off or failing, *every* repository-scoped 404 lands here,
        /// including the ones whose body names exactly what was missing.
        server_message: Option<String>,
    },
    /// A 404 where the repository *was* found, so only the inner thing is missing.
    ///
    /// An **empty `id`** is not a missing object at all: it means the path ended on the
    /// collection (`POST /repos/{o}/{r}/pulls`), so there was never an identifier in it to be
    /// wrong. The renderer says so rather than reporting a nameless object, because advice to go
    /// and list pull requests is advice about the thing the user was trying to create.
    ResourceNotFound {
        kind: Resource,
        /// The identifier from the path, or empty when the path named only the collection.
        id: String,
        slug: Option<RepoSlug>,
        /// The organization it was looked for in, for a thing an organization holds (a team),
        /// so the way out lists that organization's. `None` for everything else.
        org: Option<String>,
        /// What the server said, when it said anything beyond "not found".
        ///
        /// Without this the message is discarded **by construction**, which is the rule the whole
        /// module exists to enforce — and 404 is where it bites hardest, because Forgejo answers
        /// a create whose head branch does not exist with a 404 whose body is
        /// `["could not find 'no-such-branch' to be a commit, branch or tag …"]`. That sentence
        /// is the entire diagnosis. `None` when the body only restated the status code, so that
        /// `server says: Not Found` never takes up a line.
        server_message: Option<String>,
    },
    /// A 404 that looks like the endpoint itself is absent — an older Forgejo.
    RouteNotFound {
        method: String,
        path: String,
        instance: Option<String>,
    },
    Conflict {
        server_message: String,
    },
    /// A 400 or a 422: a value in the request was refused.
    Validation {
        status: u16,
        fields: Vec<FieldError>,
        server_message: Option<String>,
    },
    /// HTTP 413. Forgejo-specific: quotas count LFS objects, packages, and release assets
    /// together, not just the git repository.
    QuotaExceeded {
        server_message: String,
        uploading: Option<String>,
    },
    /// HTTP 423.
    Archived {
        slug: String,
        host: String,
    },
    /// The thing exists and you may touch it — it is simply not in a state where this operation
    /// means anything: merging a closed pull request, re-running a run that is still going,
    /// deleting a release that was never published.
    ///
    /// Forgejo answers most of these with **405**, not 409, and the body is the only place the
    /// real reason appears — which is why `server_message` is carried verbatim and why
    /// [`classify`] no longer reads a 405 as a missing route. `state` is for the cases where the
    /// caller already knows (it fetched the pull request before trying to merge it) and can say
    /// so without a server message.
    StateConflict {
        /// What was refused, e.g. `pull request 4212`. Display only.
        resource: Option<String>,
        /// The state it is actually in — `closed`, `merged`, `draft`. Display only.
        state: Option<String>,
        server_message: String,
    },
    /// Forgejo answered a write with success, and its answer, or a look afterwards, shows that a
    /// change asked for was not made. The message says which, and why when that is known; it is
    /// the headline, so it has to say everything.
    ///
    /// Not [`ErrorKind::Usage`]: the command line was right, and a script that reads exit 2 as
    /// "fix the invocation" would be misled. Built by [`not_made`].
    NotMade {
        message: String,
        /// What shows how it is now: see [`Error::look_with`].
        look: Option<render::Command>,
    },
    /// A pull request's or a commit's status checks have not finished.
    ///
    /// Deliberately not a flavour of "checks failed": nothing has failed, and the remedy is to
    /// wait rather than to fix anything. See [`ErrorKind::exit_code`] for why this is the one
    /// variant that shares an exit code with another.
    ChecksPending {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// What the checks were asked about.
        subject: CheckSubject,
        /// The checks still running, when they are known. Names only.
        pending: Vec<String>,
    },
    /// A pull request's or a commit's status checks finished, and at least one of them failed.
    ///
    /// The counterpart to [`ErrorKind::ChecksPending`], and deliberately a separate variant from
    /// [`ErrorKind::RunFailed`]: a *status check* is not necessarily an Actions run. Anything
    /// holding a token can post one through the commit-status API, so advice pointing at
    /// `fjo run view <run>` is wrong for every check that came from external CI, and there is no
    /// run id to point at in the first place. What every check does have is its own URL, which is
    /// why [`FailedCheck`] carries that and nothing else.
    ///
    /// This variant adds no prose the checks table did not already print. Its job is that the
    /// exit code comes from [`ErrorKind::exit_code`] like every other status in the tool, rather
    /// than from a `std::process::exit` that no unit test can observe.
    ChecksFailed {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// What the checks were asked about.
        subject: CheckSubject,
        /// The checks that failed. Names, and their own URLs where they published one.
        failed: Vec<FailedCheck>,
    },
    /// An Actions run finished, unsuccessfully.
    RunFailed {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// The run id as the user would pass it back to `fjo run view`.
        run: String,
        /// The run's own word for how it ended: `failure`, `cancelled`, `timed_out`.
        conclusion: String,
        failed_jobs: Vec<String>,
        /// The web URL of the run, when the API gave one.
        url: Option<String>,
    },
    /// A run is not of the commit the caller expected (`fjo run watch --expect-head`): watching
    /// it would report on some other commit's CI, so the command refuses before it waits.
    RunHeadMismatch {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// The run id as the user would pass it back to `fjo run view`.
        run: String,
        /// The commit the run is of, as the server reported it; `unknown` when it reported none.
        run_sha: String,
        /// The commit the caller expected.
        expected: CommitSha,
    },
    /// Forgejo Actions, for one commit, finished and at least one workflow run failed.
    ///
    /// What `fjo ci` reports, and deliberately not [`ErrorKind::RunFailed`] repeated once per
    /// run: a push starts several workflows, the user asked about a *commit* (or the pull request
    /// or branch it is the head of), and the remedy is one command over all of them —
    /// `fjo ci logs` — not one `fjo run view` per run. Nor is it
    /// [`ErrorKind::ChecksFailed`]: these are Actions runs found by listing runs for the SHA, so
    /// every one has a run id and a log `fjo` can print.
    CiFailed {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// What the user asked about, as `fjo ci` would accept it back; `None` means "here",
        /// the branch of the current checkout, and the advice then omits the positional.
        target: Option<String>,
        /// The full commit SHA the runs were listed for.
        sha: CommitSha,
        /// The runs that failed, one entry per workflow.
        failed: Vec<FailedRun>,
        /// The `--workflow` filter the runs were selected with, repeated in the advice so it acts
        /// on the same runs: `fjo ci rerun` without it would rerun every failed workflow of the
        /// commit, not only the one the user was looking at.
        workflow: Option<String>,
    },
    /// `fjo doctor` found at least one check that failed. The report, with each check's fix, is
    /// already on stdout; this carries the exit code (1, as for failed status checks) and says
    /// how many.
    DoctorFailed {
        /// The checks that failed.
        failed: usize,
        /// The checks that ran, skipped ones included.
        total: usize,
        /// `fjo doctor` again, with the flags that chose the host and repository, to run once
        /// the failed checks are fixed.
        rerun: render::Command,
    },
    /// Forgejo Actions, for one commit, has not finished, and nothing has failed yet.
    ///
    /// The `fjo ci` counterpart to [`ErrorKind::ChecksPending`], and it exits 8 for the same
    /// reason — see [`ErrorKind::exit_code`].
    CiPending {
        /// The repository the advice names, as `--host <saved name> -R owner/name`
        /// ([`command`](crate::error::render::command)); `None` when it needs no `-R`.
        repo: Option<RepoRef>,
        /// What the user asked about, as `fjo ci` would accept it back; `None` means "here".
        target: Option<String>,
        /// The full commit SHA the runs were listed for.
        sha: CommitSha,
        /// The workflow files whose runs are still queued or in progress.
        pending: Vec<String>,
        /// The `--workflow` filter the runs were selected with, repeated in the advice so it acts
        /// on the same runs: `fjo ci rerun` without it would rerun every failed workflow of the
        /// commit, not only the one the user was looking at.
        workflow: Option<String>,
    },
    /// Forgejo Actions made no run for one commit in the time `fjo ci watch` waits for one.
    ///
    /// Not success, as the empty list is for `fjo ci status`: `fjo ci watch && fjo pr merge` must
    /// not merge a commit CI never looked at.
    CiNoRuns {
        /// As for [`ErrorKind::CiPending`].
        repo: Option<RepoRef>,
        /// What the user asked about, as `fjo ci` would accept it back; `None` means "here".
        target: Option<String>,
        /// The full commit SHA the runs were listed for.
        sha: CommitSha,
        /// The `--workflow` filter, when only its runs were waited for.
        workflow: Option<String>,
    },
    /// A wait gave up at its deadline before it learned what it waited for:
    /// `fjo notification watch --timeout` before any check answered. A loop with a
    /// verdict of its own ([`ErrorKind::ChecksPending`], [`ErrorKind::CiPending`]) keeps that.
    ///
    /// Exit 8, as those are: see [`ErrorKind::exit_code`].
    StillPending {
        /// What is pending, as a sentence's subject: `the first check`.
        what: String,
        /// How long the command waited before giving up.
        waited: Duration,
        /// Why the last look at it failed, in one line, when that is why nothing was learned.
        failed: Option<String>,
        /// The command that resumes the wait. The rendering adds `--host` for the instance the
        /// command ran against when it names none.
        resume: render::Command,
    },
    /// Pagination hit its own ceiling: every page came back full and the instance never once
    /// said the collection had ended.
    ///
    /// Rule (f) in `http::paginate`. Rules (a)-(e) all need the server to say *something* — a
    /// `Link` without a `next`, a short page, an `X-Total-Count`, an empty page — and an
    /// instance that ignores `?page`, or a reverse proxy that strips `Link` and `X-Total-Count`,
    /// says none of them. The walk errors rather than truncating, because quietly returning the
    /// first N pages would be the same silent data loss the pagination rules exist to prevent,
    /// just arriving from the other direction.
    PaginationDidNotTerminate {
        /// Pages actually consumed before the ceiling fired.
        pages: u32,
        /// Items accumulated across them.
        items: usize,
    },
    RateLimited {
        host: String,
        retry_after: Option<Duration>,
    },
    /// A 403 that is *not* a scope problem.
    Forbidden {
        server_message: String,
    },
    ServerError {
        status: u16,
        server_message: String,
    },
    UnexpectedStatus {
        status: u16,
        body_excerpt: String,
    },

    // -------------------------------------------------------------------- data
    /// A response did not match the generated model. `pointer` is a JSON pointer to the
    /// exact offending field, courtesy of `serde_path_to_error` — far more useful than a
    /// byte offset when the body is 40 KB of JSON.
    Decode {
        pointer: String,
        expected: String,
        body_excerpt: String,
    },

    // ------------------------------------------------------------------- local
    Usage(String),
    UnknownJsonField {
        given: String,
        available: Vec<String>,
        suggest: Option<String>,
    },
    JqCompile {
        expr: String,
        message: String,
        col: Option<usize>,
    },
    Template {
        message: String,
        line: usize,
    },
    /// A shelled-out `git` command failed.
    ///
    /// fjo runs the real `git` rather than linking libgit2, so that a user's `insteadOf`
    /// rewrites, `includeIf` blocks, and credential helpers all apply. The price is that git's
    /// diagnostics arrive as a subprocess's stderr, and the same rule that governs server
    /// bodies governs them: the subprocess is the only party that knows what went wrong, so
    /// both the command and its stderr are carried verbatim and printed.
    GitFailed {
        /// The command as run, e.g. `git push origin HEAD:refs/for/main/my-topic`.
        command: String,
        /// git's own stderr, unedited.
        stderr: String,
        /// The exit status, or `None` when the process was signalled rather than exiting.
        status: Option<i32>,
        /// The command contacts a remote and git was told to follow no redirect, for this reason;
        /// any host but the instance's was still verified, by git's own configuration.
        redirects_off: Option<RedirectsOff>,
    },
    /// The server refused an AGit push — `git push <remote> HEAD:refs/for/<base>/<topic>`.
    ///
    /// Distinct from [`ErrorKind::GitFailed`], which covers a git command that failed for git's
    /// own reasons. Here git worked perfectly and the *server* declined the pull request, and the
    /// three refusals that happen in practice each have a different answer — force the push, ask
    /// an admin, or give the ref a topic. `git push` being the entire AGit protocol is what puts
    /// a server refusal in a subprocess's stderr, so the stderr is carried verbatim under the
    /// same rule that forbids discarding a server's message body.
    ///
    /// Callers must scrub the stderr before it arrives here: a remote URL can carry an embedded
    /// credential and git repeats that URL in a push failure.
    AgitRefused {
        /// The refspec that was pushed, e.g. `HEAD:refs/for/main/fix-parser`.
        refspec: String,
        /// What can be done about it, classified from the stderr below.
        remedy: AgitRemedy,
        /// git's stderr, scrubbed but otherwise verbatim. Forgejo's whole reply is in here.
        stderr: String,
    },
    /// `fjo upgrade --check` found a release newer than the running binary.
    ///
    /// Nothing failed, in the same sense that nothing has failed for
    /// [`ErrorKind::ChecksPending`]: this is a state a script wants to branch on, carried as an
    /// error so that its exit code comes from [`ErrorKind::exit_code`] like every other status.
    /// Versions are bare (`0.3.5`), without the tag's `v`.
    UpdateAvailable {
        current: String,
        latest: String,
    },
    /// The answer to a question a command was asked (`fjo user star --check`) is no. The command
    /// has said so on stdout, so nothing is reported; an error, as [`ErrorKind::UpdateAvailable`]
    /// is, so that the exit code comes from [`ErrorKind::exit_code`].
    AnsweredNo,
    /// `fjo upgrade` could not, or would not, replace the running binary.
    Upgrade(UpgradeProblem),
    Io(std::io::Error),
    /// A command given several targets (`fjo issue close 3 4 5`) could not act on all of them.
    ///
    /// `phase` says when: every target is checked before any is changed, so after a failed
    /// [`TargetsPhase::Check`] nothing was changed and the whole command is run again, while a
    /// failure while acting ([`TargetsPhase::Act`]) leaves the other targets done and only the
    /// failed ones are run again. `failed` holds each target that failed, as the user named it,
    /// with why ([`StepFailure`]); `total` is how many distinct targets there were. `retry` is what
    /// runs it again, in order (the whole command after a failed check; after a failed act,
    /// the failed targets, or a command that redoes only what is still undone, as `fjo ci rerun`
    /// for the same commit does), when the caller can build it; without any the advice says
    /// which in words. With a single target the command returns that target's own error instead, so
    /// its exit code (5 for a not-found, 2 for a refusal) is what a script already branches on;
    /// with several, the exit code is the one their failures share (every target missing is still
    /// 5), or 1 when they differ.
    TargetsFailed {
        phase: TargetsPhase,
        failed: Vec<(String, StepFailure)>,
        total: usize,
        retry: Vec<render::Command>,
    },
    /// The command's main write happened (`what`, e.g. `acme/x was created`), and some of the
    /// steps after it did not. `done` names the steps that ran, `failed` each one that failed
    /// with why ([`StepFailure`]: its reason, the request and hint of the error that stopped it,
    /// and that error's exit code), and `retry` the commands, in order, that finish the job (the
    /// failed steps and those that needed them). The exit code is the first failed step's, so a
    /// missing scope still exits 4; never a usage error's 2, because what the command line asked
    /// for is partly in place, so that (and an unknown cause) is 1. The rendering adds `--host`
    /// for the instance the command ran against to each `fjo` retry that names none
    /// ([`render::Carried::Fjo`]); another program's ([`render::Carried::Other`]) prints as
    /// written, and those that each need the one before ([`render::Carried::Then`]) are one line.
    PartlyDone {
        what: String,
        done: Vec<String>,
        failed: Vec<(String, StepFailure)>,
        retry: Vec<render::Carried>,
    },
    /// The user answered no, left a prompt, or gave nothing to go on with. `after_write` says
    /// whether the command had sent a write by then: what it changed may be in place, which
    /// running it again would repeat.
    Cancelled {
        after_write: bool,
    },
    /// `--dry-run` withheld a write instead of performing it; `what` is the one-line form,
    /// `POST https://…` or `git push …`.
    ///
    /// Not a failure. It is an error only because stopping the command at its first write is
    /// what keeps a dry run honest (see [`crate::dry_run`]), and an error is how a command is
    /// stopped. Its exit code is 0.
    DryRunWithheld {
        what: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCandidate {
    pub remote: String,
    pub host: String,
    pub slug: String,
}

impl ErrorKind {
    /// The hosts this error leaves open: which one a repository is on is then not known.
    pub fn tie(&self) -> Option<Tie> {
        match self {
            Self::RemoteOnSeveralHosts(shared) => Some(Tie::Name(shared.clone())),
            Self::AmbiguousRemote { candidates, saved } => {
                let several = candidates.windows(2).any(|two| two[0].host != two[1].host);
                several
                    .then(|| Tie::Remotes { candidates: candidates.clone(), saved: saved.clone() })
            }
            _ => None,
        }
    }

    /// Exit codes follow `gh` where `gh` has a convention, so wrapper scripts written
    /// against `gh` keep working: 0 success, 1 generic, 2 usage, 4 auth. Beyond that:
    /// 3 update available, 5 not found, 6 network, 7 server, 8 rate limited, 130 interrupted.
    ///
    /// Several of these deserve their reasoning written down.
    ///
    /// [`ErrorKind::PaginationDidNotTerminate`] is **7, the server bucket**, even though the
    /// remedy on offer is `--limit N`. 7 and 2 answer different questions, and the one a script
    /// asks here is "was my invocation wrong?" — it was not. The request was valid and correctly
    /// formed; the far end ignored `?page` or a proxy ate the headers. `--limit` is a way to
    /// work *around* a misbehaving instance, not a correction of a mistake, in the same way that
    /// `Retry-After` does not make [`ErrorKind::RateLimited`] a usage error. Filing this under 2
    /// would tell a CI wrapper to go fix the script, which is the one thing that cannot help.
    /// It is not in [`ErrorKind::is_transient`]: a retry walks into the same wall.
    ///
    /// [`ErrorKind::AgitRefused`] is **1, not 2**, and the taxonomy's own history argues the other
    /// way: before it had a variant this was an [`ErrorKind::Usage`], which exits 2. That was
    /// wrong on the merits. 2 says the invocation was wrong, and nothing about the invocation was:
    /// the user typed a valid command and the *server* declined the push — because the history was
    /// amended, or because the instance was built without push options, which no command line
    /// could have avoided. Exit 2 tells a CI wrapper to go and fix the script, which is the one
    /// thing that cannot help. It belongs with the other settled refusals at 1, next to
    /// [`ErrorKind::GitFailed`], whose shape it shares.
    ///
    /// [`ErrorKind::ChecksFailed`] is **1, the code `gh pr checks` uses** and the code
    /// `fjo pr checks` already produced — by calling `std::process::exit` directly, the last such
    /// call in the tree, until this variant gave it somewhere to go. The number is not what is interesting here; where it comes from is. A
    /// hand-written exit is a second source of truth for the table this function *is*, and no unit
    /// test can observe it without spawning a process. It is deliberately not 8: 8 means "wait and
    /// try again", which is [`ErrorKind::ChecksPending`] below, and a check that has already failed
    /// will not pass by waiting.
    ///
    /// [`ErrorKind::ChecksPending`] is **8, which [`ErrorKind::RateLimited`] also uses**, and
    /// that is deliberate rather than an oversight. `gh pr checks` exits 8 for pending checks,
    /// and `case $? in 8) sleep 60;; esac` is the idiom the command exists to support; diverging
    /// would break every script ported from `gh`. The overlap is harmless because the two
    /// conditions call for the *same* action — wait and try again — so a script that branches on
    /// 8 does the right thing under either. Anything that must tell them apart has
    /// [`Error::kind`].
    /// [`ErrorKind::UpdateAvailable`] is **3, a code nothing else uses**. It is what
    /// `fjo upgrade --check` returns when a newer release exists, and the two existing candidates
    /// are both wrong for it. 8 means "wait and try again", and waiting does not make an update
    /// go away. 1 is shared with every unclassified failure — a release list that would not
    /// parse exits 1 — so a script reading 1 as "there is an update" would act on a broken check
    /// as though it were an answer. With its own code the three outcomes stay apart:
    /// `case $? in 0) current;; 3) fjo upgrade;; *) the check itself failed;; esac`. `gh` assigns
    /// no meaning to 3, so nothing ported from it is disturbed, and `cargo xtask spec-diff` in
    /// this repository already uses 3 for the same idea: "they differ", distinct from failure.
    ///
    /// [`ErrorKind::Upgrade`] takes its code from **why** it failed rather than having one of its
    /// own: 6 when a fetch never reached the server, 8 when the server said to slow down, and 1
    /// for everything else, refusals included. Those are the same meanings 6 and 8 have for a
    /// Forgejo request; the variant exists only because the *advice* differs.
    ///
    /// [`ErrorKind::CiFailed`] and [`ErrorKind::CiPending`] are **1 and 8**, the same pair as
    /// [`ErrorKind::ChecksFailed`] and [`ErrorKind::ChecksPending`], so a script written against
    /// `fjo pr checks` reads `fjo ci` the same way: 1 means look at a log, 8 means wait.
    /// [`ErrorKind::CiNoRuns`] is 8 too: there is no result yet, and the one cause that is no
    /// misconfiguration, a push Forgejo has not processed, is cured by waiting.
    /// [`ErrorKind::StillPending`] is 8 for the same reason: a wait reached its deadline with
    /// nothing failed, and the remedy is to wait longer.
    pub fn exit_code(&self) -> i32 {
        use ErrorKind::*;
        match self {
            Usage(_)
            | UnknownJsonField { .. }
            | JqCompile { .. }
            | Template { .. }
            | ConnectionSetting { .. }
            | UnknownLogin { .. } => 2,

            NotAuthenticated { .. }
            | JobTokenElsewhere { .. }
            | TokenRejected { .. }
            | InsufficientScope { .. }
            | TwoFactorRequired { .. }
            | SignatureNotAccepted { .. }
            | SshSigning { .. }
            | SignatureClock { .. }
            | BasicAuthRefused { .. }
            | PasswordRequired { .. }
            | NoHostConfigured
            | UnknownHost { .. }
            | OauthNotSupported { .. }
            | OauthAuthorizationDenied { .. }
            | OauthStateMismatch { .. }
            | OauthCallbackUnavailable { .. }
            | OauthTokenExchangeFailed { .. }
            | OauthRefreshFailed { .. }
            | OauthEntropyUnavailable { .. } => 4,

            RepoNotFound { .. } | ResourceNotFound { .. } | RouteNotFound { .. } => 5,

            Dns { .. }
            | Connect { .. }
            | Tls { .. }
            | TlsElsewhere { .. }
            | Timeout { .. }
            | BodyCut { .. }
            | Proxy { .. } => 6,

            ServerError { .. } | PaginationDidNotTerminate { .. } => 7,

            UpdateAvailable { .. } => 3,

            Upgrade(
                UpgradeProblem::ReleaseList { failure, .. }
                | UpgradeProblem::Download { failure, .. },
            ) => match failure {
                FetchFailure::Network => 6,
                FetchFailure::RateLimited => 8,
                FetchFailure::Other => 1,
            },

            RateLimited { .. }
            | ChecksPending { .. }
            | CiPending { .. }
            | CiNoRuns { .. }
            | StillPending { .. } => 8,

            Cancelled { .. } => 130,

            DryRunWithheld { .. } => 0,

            // The code the API's answer with the same status has.
            WebRefused { status: 500.., .. } => 7,
            WebRefused { status: 404, .. } => 5,
            WebRefused { status: 401, .. } => 4,
            WebRefused { .. } => 1,

            // 1 is the honest answer for the rest: something the user asked for did not happen,
            // and no finer-grained code would tell a script anything it could act on. Listed
            // rather than caught by a wildcard, so a new variant is placed on purpose.
            //
            // Settled refusals and failures of what was asked for.
            Conflict { .. }
            | Validation { .. }
            | QuotaExceeded { .. }
            | Archived { .. }
            | StateConflict { .. }
            | NotMade { .. }
            | Forbidden { .. }
            | UnexpectedStatus { .. }
            | ChecksFailed { .. }
            | RunFailed { .. }
            | RunHeadMismatch { .. }
            | CiFailed { .. }
            | DoctorFailed { .. }
            | GitFailed { .. }
            | AnsweredNo
            | AgitRefused { .. } => 1,
            // Some of several targets failed: the exit class they share, so a script that
            // branches on one target's code reads the same code for several, or 1 when they
            // differ. A usage refusal is 2 only while nothing was changed: once the rest are
            // done, what the command line asked for is partly in place.
            TargetsFailed { phase, failed, .. } => {
                let mut exits = failed.iter().map(|(_, f)| f.exit);
                let first = exits.next();
                match first.filter(|&c| exits.all(|other| other == c)) {
                    Some(2) if *phase == TargetsPhase::Act => 1,
                    Some(code) if code != 0 => code,
                    Some(_) | None => 1,
                }
            }
            // The main write is done; what is left is listed with its retry, under the exit
            // class of what stopped it (a usage refusal cannot describe a half-done write).
            PartlyDone { failed, .. } => match failed.first().map(|(_, f)| f.exit) {
                Some(code) if code != 0 && code != 2 => code,
                Some(_) | None => 1,
            },
            // A credential store or web session that needs attention, which is not the
            // token-was-refused condition 4 reports.
            WebSessionMissing { .. }
            | WebSessionExpired { .. }
            | WebLoginFailed { .. }
            | WebAuthnRequired { .. }
            | KeyringUnavailable { .. }
            | ConfigNotSaved { .. }
            | CredFilePermissions { .. }
            | Warning { .. } => 1,
            // Certificate verification turned off: a warning about it, or a redirect it would
            // not follow to another origin.
            TlsVerificationDisabled { .. } | InsecureRedirectRefused { .. } => 1,
            // A redirect fjo will not follow: the server's answer, not the network's.
            RedirectRefused { .. } | RedirectNotFollowed { .. } => 1,
            // The repository context could not be settled from the checkout.
            NotAGitRepo
            | RepoNotResolved { .. }
            | AmbiguousRemote { .. }
            | RemoteOnSeveralHosts(_)
            | RemoteHostUnknown { .. } => 1,
            // Something local went wrong: a reply that would not decode, the filesystem.
            Decode { .. } | Io(_) => 1,
            // An upgrade refusal, or a failure after the download, left the binary as it was.
            Upgrade(
                UpgradeProblem::NoRelease { .. }
                | UpgradeProblem::UnsupportedPlatform { .. }
                | UpgradeProblem::PredatesSelfUpdate { .. }
                | UpgradeProblem::NoSuchRelease { .. }
                | UpgradeProblem::ChecksumMismatch { .. }
                | UpgradeProblem::Unusable { .. }
                | UpgradeProblem::NotWritable { .. }
                | UpgradeProblem::CargoManaged { .. }
                | UpgradeProblem::ContainerImage { .. }
                | UpgradeProblem::Replace { .. },
            ) => 1,
        }
    }

    /// What the server said, on one line: its message, each field complaint of a 422, or the
    /// start of a body that was neither. `None` when it said nothing, or was not asked.
    pub fn server_message(&self) -> Option<String> {
        use ErrorKind::*;
        let said = match self {
            RepoNotFound { server_message, .. } | ResourceNotFound { server_message, .. } => {
                server_message.clone()?
            }
            Conflict { server_message }
            | QuotaExceeded { server_message, .. }
            | StateConflict { server_message, .. }
            | Forbidden { server_message }
            | ServerError { server_message, .. } => server_message.clone(),
            Validation { fields, server_message, .. } => {
                let mut parts: Vec<String> = fields
                    .iter()
                    .map(|f| match &f.field {
                        Some(name) => format!("{name}: {}", f.message),
                        None => f.message.clone(),
                    })
                    .collect();
                // The server's sentence is often one of the complaints again.
                if let Some(m) = server_message
                    && !parts.iter().any(|p| p.contains(m.trim()))
                {
                    parts.push(m.clone());
                }
                parts.join("; ")
            }
            UnexpectedStatus { body_excerpt, .. } | Decode { body_excerpt, .. } => {
                body_excerpt.clone()
            }
            PartlyDone { failed, .. } => {
                failed.iter().find_map(|(_, why)| why.server_message.clone())?
            }
            // The server refused the push: its reply is in what git printed.
            AgitRefused { stderr, .. } => stderr.clone(),
            _ => return None,
        };
        let line = said.split_whitespace().collect::<Vec<_>>().join(" ");
        (!line.is_empty()).then_some(line)
    }

    /// Whether every later request of a batch would meet this error too, so a command acting on
    /// several things in turn stops here instead of sending the rest: the credential refused or
    /// short of a scope, a credential store or session that needs attention, the instance not
    /// reached (DNS, connect, TLS, timeout, proxy, a refused redirect), a gateway before it
    /// failing (502, 503, 504), the rate limit, Ctrl-C.
    ///
    /// The rest can be about the one thing the request named, so the next thing may fare
    /// better: it is not there, it is in a state that refuses this, the request about it was
    /// invalid, and also a 403 (the caller may not touch *this* object: another repository's
    /// issue, a protected one) and a plain 500 (the server could not handle *this* object). The
    /// target executor stops by this; `fjo ci rerun`, whose permission is the repository's,
    /// adds a 403 and every 5xx to it.
    pub fn stops_a_batch(&self) -> bool {
        use ErrorKind::*;
        match self {
            // The credential, or the way to get one: the same for every request.
            NotAuthenticated { .. }
            | UnknownLogin { .. }
            | TokenRejected { .. }
            | InsufficientScope { .. }
            | TwoFactorRequired { .. }
            | SignatureNotAccepted { .. }
            | SshSigning { .. }
            | SignatureClock { .. }
            | BasicAuthRefused { .. }
            | PasswordRequired { .. }
            | NoHostConfigured
            | UnknownHost { .. }
            | JobTokenElsewhere { .. }
            | OauthNotSupported { .. }
            | OauthAuthorizationDenied { .. }
            | OauthStateMismatch { .. }
            | OauthCallbackUnavailable { .. }
            | OauthTokenExchangeFailed { .. }
            | OauthRefreshFailed { .. }
            | OauthEntropyUnavailable { .. }
            | WebSessionMissing { .. }
            | WebSessionExpired { .. }
            | WebLoginFailed { .. }
            | WebAuthnRequired { .. }
            | KeyringUnavailable { .. }
            | ConfigNotSaved { .. }
            | CredFilePermissions { .. } => true,
            // The instance not reached, or reached in a way fjo refuses.
            Dns { .. }
            | Connect { .. }
            | Tls { .. }
            | TlsElsewhere { .. }
            | Timeout { .. }
            | BodyCut { .. }
            | Proxy { .. }
            | TlsVerificationDisabled { .. }
            // A setting of the instance's that cannot be used fails every request to it.
            | ConnectionSetting { .. }
            | InsecureRedirectRefused { .. }
            | RedirectNotFollowed { .. }
            | RedirectRefused { .. }
            | RateLimited { .. } => true,
            // A gateway before the instance failing, or the instance down behind it: the next
            // request meets it too.
            ServerError { status, .. } => matches!(status, 502..=504),
            // A 403 can be about the one object: the caller may not touch this one.
            Forbidden { .. } => false,
            // A status the classifier did not name, read the same way.
            UnexpectedStatus { status, .. } | WebRefused { status, .. } => {
                matches!(status, 401 | 407 | 429 | 502..=504)
            }
            Cancelled { .. } => true,
            // About the one thing the request named, or not a request's answer at all.
            RepoNotFound { .. }
            | ResourceNotFound { .. }
            | RouteNotFound { .. }
            | Conflict { .. }
            | Validation { .. }
            | QuotaExceeded { .. }
            | Archived { .. }
            | StateConflict { .. }
            | NotMade { .. }
            | PaginationDidNotTerminate { .. }
            | Decode { .. }
            | Io(_)
            | ChecksPending { .. }
            | ChecksFailed { .. }
            | RunFailed { .. }
            | RunHeadMismatch { .. }
            | CiFailed { .. }
            | DoctorFailed { .. }
            | CiPending { .. }
            | CiNoRuns { .. }
            | StillPending { .. }
            | NotAGitRepo
            | RepoNotResolved { .. }
            | AmbiguousRemote { .. }
            | RemoteOnSeveralHosts(_)
            | RemoteHostUnknown { .. }
            | Usage(_)
            | UnknownJsonField { .. }
            | JqCompile { .. }
            | Template { .. }
            | GitFailed { .. }
            | AgitRefused { .. }
            | UpdateAvailable { .. }
            | AnsweredNo
            | Upgrade(_)
            | TargetsFailed { .. }
            | PartlyDone { .. }
            | Warning { .. }
            | DryRunWithheld { .. } => false,
        }
    }

    /// Whether retrying this request could plausibly succeed. Note that this says nothing
    /// about whether it is *safe* to retry — see `http::retry`, which additionally refuses
    /// to retry POST and PATCH regardless of what this returns.
    pub fn is_transient(&self) -> bool {
        use ErrorKind::*;
        matches!(
            self,
            Dns { .. }
                | Connect { .. }
                | Timeout { .. }
                | BodyCut { .. }
                | RateLimited { .. }
                | ServerError { .. }
        )
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::new(ErrorKind::Io(e))
    }
}

/// Convenience constructor for the most common local error.
///
/// The credentials of a URL in the message are masked: it quotes what was typed, and a label, an
/// asset or a package may be called anything, a URL included.
pub fn usage(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::Usage(without_credentials(msg.into())))
}

/// The error of a write that Forgejo answered with success and left a change out of
/// ([`ErrorKind::NotMade`]): exit 1. Credentials in the message are masked as in [`usage`].
pub fn not_made(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::NotMade { message: without_credentials(msg.into()), look: None })
}

fn without_credentials(msg: String) -> String {
    match crate::http::redact::urls_in_text(&msg) {
        Cow::Borrowed(_) => msg,
        Cow::Owned(masked) => masked,
    }
}

/// A local failure that nothing on the command line caused: the HTTP client would not build, a
/// document fjo wrote itself would not serialise.
///
/// Filed as [`ErrorKind::Io`] (exit 1), never as [`ErrorKind::Usage`] (exit 2): 2 tells a
/// script its invocation was wrong, and here it was not. `what` leads the cause, as in
/// `could not store the session: …`.
pub fn local_failure(what: &str, cause: impl fmt::Display) -> Error {
    Error::new(ErrorKind::Io(std::io::Error::other(format!("{what}: {cause}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a write can have been done, and only when no answer says it was not.
    #[test]
    fn a_write_with_no_answer_or_a_5xx_may_have_arrived() {
        let host = || "h".to_owned();
        let lost = || {
            let (host, cause, scheme) = (host(), "closed".to_owned(), "https".to_owned());
            Error::new(ErrorKind::Connect { host, port: 0, cause, scheme })
        };
        let status =
            |status| Error::new(ErrorKind::ServerError { status, server_message: String::new() });
        let by = |e: Error, m: &str| {
            e.with_ctx(RequestCtx { method: Some(m.to_owned()), ..Default::default() })
        };
        assert!(by(lost(), "POST").may_have_arrived());
        assert!(by(status(502), "PATCH").may_have_arrived());
        let cut = || Error::new(ErrorKind::BodyCut { host: host(), cause: String::new() });
        assert!(by(cut(), "POST").may_have_arrived());
        assert!(cut().kind().is_transient());
        assert!(!by(lost(), "GET").may_have_arrived());
        assert!(!by(lost().unsent(), "POST").may_have_arrived());
        assert!(!by(Error::new(ErrorKind::Dns { host: host() }), "POST").may_have_arrived());
        assert!(!by(usage("no"), "POST").may_have_arrived());
        assert!(!lost().may_have_arrived());
    }

    fn full_sha() -> CommitSha {
        "a".repeat(40).parse().expect("a whole commit id")
    }

    /// The boxing invariant, asserted rather than commented.
    ///
    /// `Error` is the error half of every one of the 506 generated client functions, so its size
    /// is paid on all of them. Boxing only `ErrorKind` left it at 168 bytes and Clippy's
    /// `result_large_err` then fired crate-wide. Adding a variant may grow `ErrorKind` freely —
    /// it is behind a `Box` — but un-boxing either field would reintroduce the lint everywhere at
    /// once, and this test is what stops that happening by accident.
    #[test]
    fn error_is_two_pointers_wide() {
        assert_eq!(std::mem::size_of::<Error>(), 2 * std::mem::size_of::<usize>());
        assert_eq!(std::mem::size_of::<Result<(), Error>>(), 2 * std::mem::size_of::<usize>());
    }

    fn served(kind: ErrorKind) -> Error {
        Error::new(kind).with_ctx(RequestCtx {
            host: Some("git.example.org".into()),
            method: Some("GET".into()),
            path: Some("/api/v1/repos/o/r/releases/tags/v9".into()),
            status: Some(404),
            ..RequestCtx::default()
        })
    }

    /// Bug this prevents: re-pointing a 404 at what the user typed dropped the request, so the
    /// message lost its `request:` line, and dropped the server's sentence with it.
    #[test]
    fn retargeting_a_not_found_keeps_the_request_and_the_servers_words() {
        let e = served(ErrorKind::ResourceNotFound {
            kind: Resource::Tag,
            id: "v9".into(),
            slug: None,
            org: None,
            server_message: Some("release tag does not exist".into()),
        })
        .with_hint("check the tag.");
        let slug = RepoSlug::new("o", "r");
        let e = e.retarget_not_found(Resource::Release, "v9", Some(&slug));
        let ErrorKind::ResourceNotFound { kind, id, slug: s, org: None, server_message } = e.kind()
        else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str(), s.as_ref()), (Resource::Release, "v9", Some(&slug)));
        assert_eq!(server_message.as_deref(), Some("release tag does not exist"));
        assert_eq!(e.ctx.host.as_deref(), Some("git.example.org"));
        assert_eq!(e.ctx.status, Some(404));
        assert_eq!(e.ctx.hint.as_deref(), Some("check the tag."));
        assert_eq!(e.exit_code(), 5);
        let url = "https://bob:hunter2@h.test/x";
        let shown = e.retarget_not_found(Resource::WikiPage, url, Some(&slug)).to_string();
        assert!(shown.contains("@h.test/x") && !shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn retargeting_a_missing_route_names_the_object_and_anything_else_passes_through() {
        let route = served(ErrorKind::RouteNotFound {
            method: "GET".into(),
            path: "/x".into(),
            instance: None,
        });
        assert!(route.is_not_found());
        assert!(!route.answered_not_found(), "no route is no answer");
        let e = route.retarget_not_found(Resource::Release, "v9", None);
        assert!(matches!(
            e.kind(),
            ErrorKind::ResourceNotFound { kind: Resource::Release, server_message: None, .. }
        ));
        assert_eq!(e.ctx.status, Some(404));

        let repo = served(ErrorKind::RepoNotFound {
            slug: "o/r".into(),
            host: "git.example.org".into(),
            login: None,
            probed: true,
            server_message: None,
        });
        assert!(!repo.is_not_found(), "a missing repository is not a missing object");
        assert!(!repo.answered_not_found(), "nor an answer about the object");
        assert_eq!(repo.not_found(), Some(NotFound::Repository));
        let e = repo.retarget_not_found(Resource::Release, "v9", None);
        assert!(matches!(e.kind(), ErrorKind::RepoNotFound { .. }), "{:?}", e.kind());

        let other = served(ErrorKind::Forbidden { server_message: "no".into() });
        let e = other.retarget_not_found(Resource::Release, "v9", None);
        assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }));
    }

    #[test]
    fn a_hint_does_not_change_the_exit_code() {
        let e = served(ErrorKind::ResourceNotFound {
            kind: Resource::Issue,
            id: "42".into(),
            slug: None,
            org: None,
            server_message: None,
        });
        assert_eq!(e.with_hint("time tracking may be off.").exit_code(), 5);
    }

    /// Bug this prevents: the advice for a pending check on branch `fix$(touch x)` printing
    /// `fjo commit status fix$(touch x)`, which runs the substitution when pasted.
    #[test]
    fn a_recheck_quotes_the_revision() {
        let sha: crate::types::CommitSha =
            "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a full id");
        let subject = CheckSubject::Commit { rev: "fix$(touch x)".into(), sha: sha.clone() };
        let (words, rev) = subject.recheck();
        let cmd = crate::error::render::command_with(words, &[rev], None, None);
        assert_eq!(cmd.to_string(), "fjo commit status 'fix$(touch x)'");
        let plain = CheckSubject::Commit { rev: "main".into(), sha };
        let (words, rev) = plain.recheck();
        let cmd = crate::error::render::command_with(words, &[rev], None, None);
        assert_eq!(cmd.to_string(), "fjo commit status main");
    }

    /// Bug this prevents: an internal failure (a client that would not build, a config that
    /// would not serialise) exiting 2, which tells a script to fix an invocation that was fine.
    #[test]
    fn a_local_failure_is_not_a_usage_error() {
        let e = local_failure("could not store the session", "key must be a string");
        assert_eq!(e.exit_code(), 1);
        assert!(matches!(e.kind(), ErrorKind::Io(_)));
        assert!(e.to_string().contains("could not store the session: key must be a string"), "{e}");
    }

    /// Bug this prevents: `fjo upgrade --check` being unscriptable. "There is an update" has to
    /// be told apart from "up to date" (0) *and* from "the check failed" — which exits 1 for an
    /// unreadable release list, 6 for no network and 8 for GitHub's rate limit — so it needs a
    /// code none of those can produce.
    #[test]
    fn an_available_update_has_an_exit_code_no_failure_shares() {
        let available =
            ErrorKind::UpdateAvailable { current: "0.3.4".into(), latest: "0.3.5".into() };
        assert_eq!(available.exit_code(), 3);

        let list = |failure| {
            ErrorKind::Upgrade(UpgradeProblem::ReleaseList {
                url: "https://api.github.com/repos/perfectra1n/fjo/releases".into(),
                cause: "x".into(),
                failure,
            })
        };
        assert_eq!(list(FetchFailure::Network).exit_code(), 6);
        assert_eq!(list(FetchFailure::RateLimited).exit_code(), 8);
        assert_eq!(list(FetchFailure::Other).exit_code(), 1);
        // A refusal is not a usage error: the command line was fine, the install is not ours.
        let refused = ErrorKind::Upgrade(UpgradeProblem::CargoManaged { path: "/x/fjo".into() });
        assert_eq!(refused.exit_code(), 1);
    }

    /// Matches `gh pr checks`, and the overlap with `RateLimited` is the documented intent —
    /// both mean "wait, then try again".
    #[test]
    fn pending_checks_exit_8_like_gh() {
        let pending = ErrorKind::ChecksPending {
            repo: None,
            subject: CheckSubject::PullRequest { index: "42".into() },
            pending: vec![],
        };
        assert_eq!(pending.exit_code(), 8);
        assert_eq!(ErrorKind::RateLimited { host: "h".into(), retry_after: None }.exit_code(), 8);
    }

    #[test]
    fn the_new_failure_variants_exit_1() {
        for kind in [
            ErrorKind::StateConflict {
                resource: Some("pull request 42".into()),
                state: Some("closed".into()),
                server_message: "the pull request is closed".into(),
            },
            ErrorKind::RunFailed {
                repo: None,
                run: "12".into(),
                conclusion: "failure".into(),
                failed_jobs: vec![],
                url: None,
            },
            ErrorKind::GitFailed {
                command: "git push".into(),
                stderr: "permission denied".into(),
                status: Some(128),
                redirects_off: None,
            },
        ] {
            assert_eq!(kind.exit_code(), 1, "{kind:?}");
        }
    }

    /// Both are settled failures of something the user asked for, so they share the 1 bucket —
    /// and neither is a usage error, which is the distinction the doc comment argues.
    #[test]
    fn a_refused_push_and_a_red_check_are_failures_not_usage_errors() {
        let agit = ErrorKind::AgitRefused {
            refspec: "HEAD:refs/for/main/fix-parser".into(),
            remedy: AgitRemedy::ForcePush,
            stderr: "! [remote rejected] HEAD -> refs/for/main/fix-parser (non-fast-forward)"
                .into(),
        };
        let checks = ErrorKind::ChecksFailed {
            repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
            subject: CheckSubject::PullRequest { index: "4212".into() },
            failed: vec![FailedCheck::new("build", None)],
        };
        assert_eq!(agit.exit_code(), 1, "a server refusal is not a bad command line");
        assert_eq!(checks.exit_code(), 1, "gh pr checks exits 1 for a failed check");
        // And specifically *not* the codes each was most at risk of collapsing into.
        assert_ne!(agit.exit_code(), ErrorKind::Usage(String::new()).exit_code());
        assert_ne!(
            checks.exit_code(),
            ErrorKind::ChecksPending {
                repo: None,
                subject: CheckSubject::PullRequest { index: "4212".into() },
                pending: vec![]
            }
            .exit_code(),
            "failed and pending must not be the same code: one waits, the other does not"
        );
        assert!(!agit.is_transient() && !checks.is_transient());
    }

    /// `fjo ci` exits the way `fjo pr checks` does: 1 for a red commit, 8 for one still running.
    /// Bug this prevents: `CiPending` falling into the catch-all 1, which would make a script's
    /// `case $? in 8) sleep 60;;` give up on CI that was merely slow.
    #[test]
    fn ci_failed_exits_1_and_ci_pending_exits_8_like_pr_checks() {
        let failed = ErrorKind::CiFailed {
            repo: None,
            target: Some("42".into()),
            sha: ("f36d1a7".repeat(5) + "ab0de").parse().expect("a whole commit id"),
            workflow: None,
            failed: vec![FailedRun::new(6442, "ci.yml", "failure", vec![], None)],
        };
        let pending = ErrorKind::CiPending {
            repo: None,
            target: None,
            sha: full_sha(),
            pending: vec![],
            workflow: None,
        };
        assert_eq!(failed.exit_code(), 1);
        assert_eq!(pending.exit_code(), 8);
        assert!(!failed.is_transient() && !pending.is_transient());
    }

    #[test]
    fn a_failed_run_without_a_url_carries_none() {
        assert_eq!(FailedRun::new(1, "ci.yml", "failure", vec![], Some(" ".into())).url, None);
    }

    /// The order of the tests in `from_stderr` is the whole subtlety: a push-options refusal also
    /// says "rejected", so the general test must not run first.
    #[test]
    fn an_agit_refusal_is_classified_from_gits_own_words() {
        assert_eq!(
            AgitRemedy::from_stderr(
                "! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)"
            ),
            AgitRemedy::ForcePush
        );
        assert_eq!(
            AgitRemedy::from_stderr("fatal: the receiving end does not support push options"),
            AgitRemedy::PushOptionsDisabled
        );
        assert_eq!(
            AgitRemedy::from_stderr(
                "remote: rejected: the receiving end does not support push options"
            ),
            AgitRemedy::PushOptionsDisabled,
            "a push-options refusal that also says rejected must not read as an amended history"
        );
        assert_eq!(
            AgitRemedy::from_stderr("remote: Forgejo: topic is required"),
            AgitRemedy::TopicRequired
        );
        // Nothing recognised is its own answer, not a guess at the most likely cause.
        assert_eq!(AgitRemedy::from_stderr("something nobody predicted"), AgitRemedy::Unrecognised);
    }

    /// A check with no `target_url` must carry `None`, not `Some("")` — the renderer decides
    /// whether to offer "open the URL above" on exactly that.
    #[test]
    fn a_check_without_a_url_carries_none() {
        assert_eq!(FailedCheck::new("build", Some("  ".into())).url, None);
        assert_eq!(FailedCheck::new("build", None).url, None);
        assert_eq!(
            FailedCheck::new("build", Some("https://ci/1".into())).url.as_deref(),
            Some("https://ci/1")
        );
    }

    /// A partial success keeps the exit class of what stopped it (a missing scope is still 4),
    /// except a usage refusal, which cannot describe a write that is half done: that is 1.
    #[test]
    fn partly_done_exits_with_its_first_failure_and_never_as_usage() {
        let partly = |exit: i32| {
            Error::new(ErrorKind::PartlyDone {
                what: "x".into(),
                done: vec![],
                failed: vec![("y".into(), StepFailure { exit, ..StepFailure::from("z") })],
                retry: vec![],
            })
        };
        assert_eq!(partly(4).exit_code(), 4);
        assert_eq!(partly(2).exit_code(), 1);
        let scope = Error::new(ErrorKind::Usage("u".into())).with_hint("h");
        let why = StepFailure::from(&scope);
        assert_eq!((why.hint.as_deref(), why.exit), (Some("h"), 2));
    }

    /// Bug this prevents: `issue delete 4 5 6` with all three missing exiting 1, when one of them
    /// alone exits 5 and a script branches on that. Failures all of one exit class keep it;
    /// mixed classes are 1. A usage refusal is 2 only while nothing was changed.
    #[test]
    fn targets_failed_keeps_the_exit_class_its_failures_share() {
        let failed = |phase: TargetsPhase, exits: &[i32]| {
            let failed = exits
                .iter()
                .map(|&exit| {
                    let why = StepFailure { exit, ..StepFailure::from("r") };
                    ("t".to_owned(), why)
                })
                .collect();
            Error::new(ErrorKind::TargetsFailed { phase, failed, total: 3, retry: vec![] })
                .exit_code()
        };
        for phase in [TargetsPhase::Check, TargetsPhase::Act] {
            assert_eq!(failed(phase, &[5, 5, 5]), 5, "{phase:?}");
            assert_eq!(failed(phase, &[4, 4]), 4, "{phase:?}");
            assert_eq!(failed(phase, &[5, 1]), 1, "{phase:?}");
            assert_eq!(failed(phase, &[5, 6]), 1, "{phase:?}");
        }
        assert_eq!(failed(TargetsPhase::Check, &[2, 2]), 2, "nothing changed: a usage refusal");
        assert_eq!(failed(TargetsPhase::Act, &[2, 2]), 1, "the rest are done: never usage");
    }

    /// Bug this prevents: one of several targets failing with only `the server rejected the
    /// values (HTTP 422)`, when the server had said why and the same failure alone shows it.
    #[test]
    fn a_failed_step_keeps_what_the_server_said() {
        let failed = |status: u16, body: &str| {
            let ctx = classify::ClassifyCtx {
                method: "POST".into(),
                path: "/repos/o/r/actions/runs/7/jobs/1/rerun".into(),
                ..classify::ClassifyCtx::default()
            };
            let headers = http::HeaderMap::new();
            let kind = classify::classify(status, &headers, body.as_bytes(), &ctx);
            StepFailure::from(&Error::new(kind))
        };
        for status in [400, 403, 404, 405, 409, 413, 418, 500, 503] {
            let why = failed(status, r#"{"message":"the workflow\nis disabled"}"#);
            let said = why.server_message.unwrap_or_default();
            assert!(said.contains("the workflow"), "{status}: {said}");
            assert!(!said.contains('\n'), "{status}: one line: {said}");
        }
        let why = failed(422, r#"{"message":"bad","color":"is not a colour"}"#);
        assert_eq!(why.server_message.as_deref(), Some("color: is not a colour; bad"));
        assert_eq!(failed(500, "").server_message, None);

        let git = Error::new(ErrorKind::GitFailed {
            command: "git branch -D x".into(),
            stderr: "hint: x\nerror: branch 'x' is checked out\n\n".into(),
            status: Some(1),
            redirects_off: None,
        });
        assert!(StepFailure::from(&git).reason.ends_with(": error: branch 'x' is checked out"));
        let scope = Error::new(ErrorKind::InsufficientScope {
            host: "h".into(),
            needed: vec!["write:issue".into()],
            have: None,
            settings_url: String::new(),
        });
        assert!(StepFailure::from(&scope).reason.ends_with(": needs write:issue"));
    }

    /// What stops a batch is what every later target would meet too: the credential refused or
    /// short of a scope, the instance not reached or a gateway before it failing, the rate limit,
    /// Ctrl-C. A 403 or a plain 500 can be about the one object the request named (a target
    /// the caller may not touch, one the server cannot handle), so the next may fare better,
    /// as it may after a refusal of one target (not found, a conflict, an invalid request).
    #[test]
    fn a_batch_stops_on_what_every_target_would_meet() {
        let host = || "git.example.org".to_owned();
        let stops = [
            ErrorKind::TokenRejected { host: host(), login: None, settings_url: String::new() },
            ErrorKind::InsufficientScope {
                host: host(),
                needed: vec!["write:issue".into()],
                have: None,
                settings_url: String::new(),
            },
            ErrorKind::Dns { host: host() },
            ErrorKind::Connect {
                host: host(),
                port: 443,
                cause: "refused".into(),
                scheme: "https".into(),
            },
            ErrorKind::RateLimited { host: host(), retry_after: None },
            ErrorKind::UnexpectedStatus { status: 401, body_excerpt: String::new() },
            ErrorKind::UnexpectedStatus { status: 407, body_excerpt: String::new() },
            ErrorKind::UnexpectedStatus { status: 429, body_excerpt: String::new() },
            ErrorKind::Cancelled { after_write: false },
            // A gateway before the instance failing, or the instance down behind it.
            ErrorKind::ServerError { status: 502, server_message: String::new() },
            ErrorKind::ServerError { status: 503, server_message: String::new() },
            ErrorKind::ServerError { status: 504, server_message: String::new() },
            ErrorKind::UnexpectedStatus { status: 502, body_excerpt: String::new() },
            ErrorKind::UnexpectedStatus { status: 503, body_excerpt: String::new() },
            ErrorKind::UnexpectedStatus { status: 504, body_excerpt: String::new() },
        ];
        for kind in stops {
            let name = format!("{kind:?}");
            assert!(Error::new(kind).stops_a_batch(), "{name} should stop");
        }
        let goes_on = [
            ErrorKind::Conflict { server_message: String::new() },
            ErrorKind::Validation { status: 422, fields: Vec::new(), server_message: None },
            ErrorKind::UnexpectedStatus { status: 410, body_excerpt: String::new() },
            ErrorKind::Usage("x".into()),
            // About the one object: the caller may not touch this one, or the server could not
            // handle this one.
            ErrorKind::Forbidden { server_message: "you may not delete this issue".into() },
            ErrorKind::UnexpectedStatus { status: 403, body_excerpt: String::new() },
            ErrorKind::ServerError { status: 500, server_message: String::new() },
            ErrorKind::ServerError { status: 501, server_message: String::new() },
            ErrorKind::UnexpectedStatus { status: 500, body_excerpt: String::new() },
            ErrorKind::UnexpectedStatus { status: 505, body_excerpt: String::new() },
        ];
        for kind in goes_on {
            let name = format!("{kind:?}");
            assert!(!Error::new(kind).stops_a_batch(), "{name} should not stop");
        }
    }

    #[test]
    fn the_new_variants_are_not_transient() {
        assert!(
            !ErrorKind::ChecksPending {
                repo: None,
                subject: CheckSubject::PullRequest { index: "1".into() },
                pending: vec![]
            }
            .is_transient()
        );
        assert!(
            !ErrorKind::StateConflict {
                resource: None,
                state: None,
                server_message: String::new()
            }
            .is_transient()
        );
        // Especially this one: a retry re-walks the same non-terminating collection.
        assert!(
            !ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 500_000 }.is_transient()
        );
    }

    /// A runaway walk is the instance misbehaving, not the command line being wrong, so it
    /// shares a bucket with `ServerError` rather than with `Usage`.
    #[test]
    fn a_runaway_walk_is_a_server_problem() {
        assert_eq!(
            ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 500_000 }.exit_code(),
            7
        );
    }
}
