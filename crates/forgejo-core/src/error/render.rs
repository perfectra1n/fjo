//! The three-part diagnostic renderer.
//!
//! Every error this tool prints has the same shape, and the shape is the contract:
//!
//! 1. **What happened** — one plain line, lowercase, no jargon.
//! 2. **The relevant facts** — indented `key: value`, only facts that bear on *this* failure.
//! 3. **What to do** — imperative bullets, at least one of which is a literal runnable command.
//!
//! Part 3 is the one that matters and the one every CLI skips. An error that says "403 Forbidden"
//! is a transcription of the wire; an error that says "Forgejo token scopes are fixed at creation
//! — create a NEW token that includes `write:issue` at the instance's token page, then
//! `fjo auth login`" is the answer. A test at the bottom of this file iterates **every**
//! [`ErrorKind`] variant and asserts its rendering contains a "what to do" section with a
//! runnable command, so a new variant physically cannot ship without a remedy.
//!
//! Two rules keep the voice consistent:
//!
//! - **Never blame the user and never blame "the request".** Name the thing that is wrong.
//! - **Never invent certainty.** A 404 is genuinely ambiguous and the message says so, listing
//!   all three real causes, because confidently sending someone to debug the wrong one costs more
//!   than admitting the ambiguity.

use std::borrow::Cow;
use std::fmt::Write as _;

use anstyle::{AnsiColor, Style};

use super::read_back::{ReadBack, read_back};
use super::{
    AgitRemedy, Attempt, BasicRefusal, CallbackFailure, CheckSubject, CredentialKind, Error,
    ErrorKind, FailedCheck, FailedRun, FetchFailure, FieldError, KeyringCause, NotSaved, Phase,
    Proof, RedirectRefusal, RemoteCandidate, RequestCtx, Resource, SharedName, SignFailure,
    StepFailure, TargetsPhase, TlsProblem, TokenSource, UpgradeProblem, WarningFix, WebAnswer,
};
use crate::config::{HostFlag, InstanceKey};
use crate::context::git::RedirectsOff;
use crate::http::InsecureSource;
use crate::types::{HttpTimeout, RepoRef, RepoSlug};

/// Whether to emit ANSI styling.
///
/// TTY detection is deliberately **not** done here: `std::io::IsTerminal` on stderr is the
/// binary's business, the renderer is called from tests and from `--json` error paths where the
/// answer differs, and a library that reaches for the terminal state cannot be tested for both
/// outcomes. Callers pass the answer in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Never,
    Always,
}

impl Color {
    /// The usual policy: colour only on a terminal, and never when `NO_COLOR` is set.
    /// `CLICOLOR_FORCE` overrides both, per <https://bixense.com/clicolors/>.
    pub fn from_tty(tty: bool) -> Self {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty() && v != "0");
        if set("CLICOLOR_FORCE") {
            return Color::Always;
        }
        if !tty || set("NO_COLOR") {
            return Color::Never;
        }
        Color::Always
    }

    fn paint(self, s: &str, style: Style) -> String {
        match self {
            Color::Never => s.to_owned(),
            Color::Always => format!("{}{s}{}", style.render(), style.render_reset()),
        }
    }
}

fn bold_red() -> Style {
    Style::new().bold().fg_color(Some(AnsiColor::Red.into()))
}

fn bold() -> Style {
    Style::new().bold()
}

fn command_style() -> Style {
    Style::new().fg_color(Some(AnsiColor::Cyan.into()))
}

fn url_style() -> Style {
    Style::new().underline()
}

/// One piece of an advice line, so a command inside a sentence can be styled without the caller
/// hand-assembling escape codes (and without a markup mini-language that would have to be
/// escaped).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Frag {
    Plain(String),
    /// Where a line starts to say that the whole command is run again. Prose, but [`remedy`]
    /// ends the line there: what a partly done command did would be done twice.
    WholeCommand(String),
    /// A literal runnable command. Rendered cyan.
    Cmd(String),
    /// Rendered underlined.
    Url(String),
    /// Something to find or copy as written, such as a file's path. Rendered plain, and never
    /// wrapped, so a long one is not broken across lines.
    Literal(String),
}

/// The body of a numbered step: a command, which is what a step is unless it says otherwise,
/// or prose for a step no command performs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A command written out as text, printed as written.
    Cmd(String),
    /// A `fjo` command built in parts, which a flag is added to through [`Command::flag`].
    Fjo(Command),
    /// A `fjo api` command for the failed request, built by [`api_words`]. Its path carries the
    /// request's query with any secret in it masked, so a [`Line`] holding one shows
    /// [`masked_note`] under the remedy whenever the mask is in it.
    Api(Command),
    Prose(String),
}

impl From<String> for Step {
    fn from(cmd: String) -> Self {
        Step::Cmd(cmd)
    }
}

impl From<&str> for Step {
    fn from(cmd: &str) -> Self {
        Step::Cmd(cmd.to_owned())
    }
}

impl From<Command> for Step {
    fn from(cmd: Command) -> Self {
        Step::Fjo(cmd)
    }
}

impl Step {
    /// A `fjo api` read with `flags` added before any `--` that ends its flags; any other step as
    /// it is. Only [`Step::Api`]: the flags given here (`-i`, `--paginate`) are `fjo api`'s, and
    /// another command, such as the `fjo repo view` [`api_command`] falls back to, takes none
    /// of them.
    fn with_api_flags(self, flags: &str) -> Self {
        match self {
            Step::Api(c) => Step::Api(c.flag(flags)),
            other @ (Step::Fjo(_) | Step::Cmd(_) | Step::Prose(_)) => other,
        }
    }
}

/// One line of the "what to do" section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    frags: Vec<Frag>,
    /// Extra indent, for continuation lines under a numbered bullet.
    hang: usize,
    /// Whether a [`Step::Api`] in this line shows a masked value, which [`Advice::todo`]
    /// answers with [`masked_note`].
    masked: bool,
}

impl Line {
    fn text(s: impl Into<String>) -> Self {
        Self { frags: vec![Frag::Plain(s.into())], hang: 0, masked: false }
    }

    /// A numbered bullet whose body is a command, `1. fjo auth login --host x`, or where no
    /// command applies, what to do instead.
    fn step(n: usize, body: impl Into<Step>) -> Self {
        Line::text(format!("{n}. ")).and_step(body.into())
    }

    fn note(s: impl Into<String>) -> Self {
        Self { frags: vec![Frag::Plain(format!("note: {}", s.into()))], hang: 6, masked: false }
    }

    /// `step` appended: a command, or prose. The one place a [`Step::Api`] becomes text, so
    /// the one place that notices a mask in it.
    fn and_step(mut self, step: Step) -> Self {
        match step {
            Step::Cmd(c) => self.frags.push(Frag::Cmd(c)),
            Step::Fjo(c) => self.frags.push(Frag::Cmd(c.to_string())),
            Step::Api(c) => {
                let c = c.to_string();
                self.masked |= c.contains(crate::http::redact::MASK);
                self.frags.push(Frag::Cmd(c));
            }
            Step::Prose(p) => self.frags.push(Frag::Plain(p)),
        }
        self
    }

    fn and_text(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Plain(s.into()));
        self
    }

    /// Prose that says to run the whole command again, which what follows is part of.
    fn and_again(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::WholeCommand(s.into()));
        self
    }

    /// This line up to where it says to run the whole command again, or `None` when that leaves
    /// nothing but its number.
    fn before_again(mut self) -> Option<Self> {
        if let Some(at) = self.frags.iter().position(|f| matches!(f, Frag::WholeCommand(_))) {
            self.frags.truncate(at);
            let left = self.render(Color::Never);
            if left.chars().all(|c| c.is_ascii_digit() || c == '.' || c.is_whitespace()) {
                return None;
            }
        }
        Some(self)
    }

    fn and_cmd(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Cmd(s.into()));
        self
    }

    fn and_url(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Url(s.into()));
        self
    }

    fn and_literal(mut self, s: impl Into<String>) -> Self {
        self.frags.push(Frag::Literal(s.into()));
        self
    }

    fn hang(mut self, n: usize) -> Self {
        self.hang = n;
        self
    }

    /// Whether this line contains a literal runnable command. The all-variants test asserts at
    /// least one line in every rendering does; nothing in the rendering path needs to ask.
    #[cfg(test)]
    fn has_command(&self) -> bool {
        self.frags.iter().any(|f| matches!(f, Frag::Cmd(_)))
    }

    fn render(&self, color: Color) -> String {
        let mut out = String::new();
        for frag in &self.frags {
            match frag {
                Frag::Plain(s) | Frag::WholeCommand(s) | Frag::Literal(s) => out.push_str(s),
                Frag::Cmd(s) => out.push_str(&color.paint(s, command_style())),
                Frag::Url(s) => out.push_str(&color.paint(s, url_style())),
            }
        }
        out
    }

    /// The physical lines this logical line occupies.
    ///
    /// Prose is soft-wrapped at [`WRAP`]; anything containing a command or a URL is not.
    /// Wrapping a styled fragment would have to count escape bytes as zero-width, and wrapping a
    /// command would break something the reader is meant to copy and paste — so lines that carry
    /// one are written to fit by hand instead.
    fn lines(&self, color: Color) -> Vec<String> {
        let prose = self.frags.iter().all(|f| matches!(f, Frag::Plain(_) | Frag::WholeCommand(_)));
        let text = self.render(color);
        if !prose {
            return text.split('\n').map(str::to_owned).collect();
        }
        let width = WRAP.saturating_sub(2 + self.hang);
        text.split('\n').flat_map(|part| wrap(part, width)).collect()
    }
}

/// Total line width, including the two-space indent.
///
/// 80 is the width every terminal is at least as wide as. Prose is wrapped here rather than left
/// to the terminal because a terminal's own wrap ignores the hanging indent, so a long note
/// reflows into the left margin and stops looking like a note.
const WRAP: usize = 80;

/// Greedy word wrap. A word longer than `width` (a URL, a long path) gets its own line rather
/// than being broken, because breaking it would make it unusable. What is in backticks is one word
/// for the same reason: a command broken over two lines is two commands once pasted.
fn wrap(s: &str, width: usize) -> Vec<String> {
    if s.chars().count() <= width {
        return vec![s.to_owned()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in words(s) {
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= width {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// `s` split at its spaces, except those between two backticks. A backtick nothing closes quotes
/// nothing.
fn words(s: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in s.char_indices() {
        match c {
            '`' => quoted = !quoted && s[i + 1..].contains('`'),
            ' ' if !quoted => {
                words.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    words.push(&s[start..]);
    words
}

/// The facts and the remedy for one error.
struct Advice {
    facts: Vec<(String, String)>,
    todo: Vec<Line>,
    /// [`masked_note`], once a line of `todo` shows a masked value in a `fjo api` command:
    /// rendered after every other line, once however many lines show one.
    mask_note: Option<Line>,
}

impl Advice {
    fn new() -> Self {
        Self { facts: Vec::new(), todo: Vec::new(), mask_note: None }
    }

    fn fact(mut self, key: &str, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.facts.push((key.to_owned(), value));
        }
        self
    }

    /// A fact with no key, aligned under the previous one. Used for lists (repeated `tried:`
    /// lines, a caret under an expression).
    fn cont(mut self, value: impl Into<String>) -> Self {
        self.facts.push((String::new(), value.into()));
        self
    }

    /// A line of the remedy. One that shows a masked value in a `fjo api` command (see
    /// [`Step::Api`]) brings [`masked_note`] with it, so no remedy can show the mask without
    /// saying it is not the value to send.
    fn todos(self, lines: impl IntoIterator<Item = Line>) -> Self {
        lines.into_iter().fold(self, Self::todo)
    }

    fn todo(mut self, line: Line) -> Self {
        if line.masked && self.mask_note.is_none() {
            self.mask_note = Some(masked_note());
        }
        self.todo.push(line);
        self
    }

    /// Every line of the remedy, in the order it is rendered.
    fn lines(&self) -> impl Iterator<Item = &Line> {
        self.todo.iter().chain(&self.mask_note)
    }
}

/// What to do about the error that stopped one step of a command, for the report of a command
/// partly done ([`StepFailure::remedy`]): a sign-in, a scope, git's credential configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Remedy(Vec<Line>);

impl Remedy {
    /// Its lines, without styling.
    pub fn lines(&self) -> Vec<String> {
        self.0.iter().map(|line| line.render(Color::Never).trim().to_owned()).collect()
    }
}

/// [`render`]'s "what to do" for `err`, leaving out what would run the whole command again, and
/// git's own command, which is among the retries.
pub fn remedy(err: &Error) -> Remedy {
    let advice = match &*err.kind {
        // Their remedies are the commands that finish or repeat the whole.
        ErrorKind::PartlyDone { .. }
        | ErrorKind::TargetsFailed { .. }
        | ErrorKind::Cancelled { .. }
        | ErrorKind::DryRunWithheld { .. }
        // The message is all there is to say.
        | ErrorKind::NotMade { look: None, .. }
        | ErrorKind::Usage(_) => return Remedy::default(),
        ErrorKind::NotMade { look: Some(look), .. } => Advice::new()
            .todo(Line::text("see how it is now: ").and_cmd(reaching(&err.ctx, look))),
        ErrorKind::GitFailed { redirects_off, .. } => {
            git_remedy(Advice::new(), None, *redirects_off)
        }
        _ => advised(err),
    };
    Remedy(advice.lines().cloned().filter_map(Line::before_again).collect())
}

/// [`advise`] for a whole error, which knows whether its request may have been carried out.
fn advised(err: &Error) -> Advice {
    let advice = advise(&err.kind, &err.ctx);
    // Only a POST does more the second time, and these two say it in words of their own.
    let quiet = err.ctx.says_arrival
        || matches!(*err.kind, ErrorKind::Timeout { .. } | ErrorKind::Decode { .. });
    match arrival(err, None) {
        Some(arrival) if !quiet && err.ctx.method.as_deref() == Some("POST") => {
            advice.todo(Line::note(format!("the request {arrival}.")))
        }
        _ => advice,
    }
}

/// For a write that may have been carried out though the command failed
/// ([`Error::may_have_arrived`]), itself or as a step of a command partly done: that it may, and
/// how to find out, after a noun: `may have arrived: check with … before sending it again`.
/// `instance` is the host it was sent to, for an error that does not name it yet.
pub fn arrival(err: &Error, instance: Option<&str>) -> Option<String> {
    if let ErrorKind::PartlyDone { failed, .. } = &*err.kind {
        return failed.iter().find_map(|(_, why)| why.arrival.clone());
    }
    if !err.may_have_arrived() {
        return None;
    }
    let mut ctx = (*err.ctx).clone();
    ctx.instance = ctx.instance.or_else(|| instance.map(str::to_owned));
    let check = match api_command(&ctx) {
        Step::Prose(check) => check,
        Step::Cmd(cmd) => format!("check with `{cmd}`"),
        Step::Fjo(cmd) | Step::Api(cmd) => format!("check with `{cmd}`"),
    };
    Some(format!("may have arrived: {check} before sending it again"))
}

/// [`headline`] for `err`, which knows what its kind alone does not: whether a server answered.
/// A resource `fjo` found missing itself, in a list it read, says no HTTP status, and a route
/// that refused the method is a 405.
///
/// What every caller that holds the whole error uses: [`render`], `Display for Error`, and the
/// JSON error's `message`.
pub fn error_headline(err: &Error) -> String {
    match &*err.kind {
        ErrorKind::ResourceNotFound { kind, id, slug, org, .. } => {
            not_found_headline(*kind, id, slug.as_ref(), org.as_deref(), err.ctx.status.is_some())
        }
        ErrorKind::RouteNotFound { .. } if err.ctx.status == Some(405) => {
            "the API endpoint does not take this method (HTTP 405)".to_owned()
        }
        other => headline(other),
    }
}

/// [`error_headline`], then the command's hint after a `;` when it has one: what a reporter with
/// one line to spare prints (a warning, a note about one of several targets, a refusal from a
/// typed argument), so a hint holding the only useful detail — the jobs a run does have, for a
/// job it does not — is not dropped with the rest of the remedy.
pub fn error_line(err: &Error) -> String {
    let headline = error_headline(err);
    match err.ctx.hint.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
        Some(hint) => format!("{headline}; {hint}"),
        None => headline,
    }
}

/// `there is no team devs in acme (HTTP 404)`, the status only when `served`.
///
/// An empty id is the *collection* — `POST /repos/o/r/pulls`. Nothing in the path was named, so
/// nothing in the path can be missing; what 404'd is something the request referred to, and only
/// the server's message knows which. Saying "that pull request does not exist" here would be
/// describing the object the user was trying to create.
fn not_found_headline(
    kind: Resource,
    id: &str,
    slug: Option<&RepoSlug>,
    org: Option<&str>,
    served: bool,
) -> String {
    let status = if served { " (HTTP 404)" } else { "" };
    if id.is_empty() {
        return match slug {
            Some(s) => format!("referenced resource not found in {s}{status}"),
            None => format!("referenced resource not found{status}"),
        };
    }
    let id = prose_name(id);
    match org {
        Some(org) => format!("there is no {kind} {id} in {}{status}", prose_name(org)),
        None => format!("there is no {kind} {id}{status}"),
    }
}

/// A name as a sentence shows it: as it is when it is one plain word, and otherwise quoted as a
/// Rust string literal (`"my team"`), which keeps a name with a space in it one name and shows a
/// control character as an escape rather than sending it to the terminal. Prose, not a command:
/// a command quotes with [`shell_word`](crate::dry_run::shell_word).
pub(crate) fn prose_name(name: &str) -> std::borrow::Cow<'_, str> {
    if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        format!("{name:?}").into()
    } else {
        name.into()
    }
}

/// The one-line summary: lowercase, no jargon, no punctuation at the end.
///
/// Used as `Display for Error` and as the first line of [`render`]. Kept separate so that
/// `--json` error output and log lines can have the summary without the essay.
pub fn headline(kind: &ErrorKind) -> String {
    use ErrorKind::*;
    match kind {
        Dns { host } => format!("cannot resolve hostname {host}"),
        Connect { host, .. } => format!("cannot connect to {host}"),
        Tls { host, .. } => format!("TLS connection to {host} failed"),
        TlsElsewhere { host, .. } => {
            format!("TLS connection to {host}, which is not the instance, failed")
        }
        Timeout { host, .. } => format!("timed out waiting for {host}"),
        BodyCut { host, .. } => format!("the connection was lost partway through {host}'s answer"),
        Proxy { proxy, .. } => format!("proxy {proxy} rejected the request"),

        NoHostConfigured => "no Forgejo host configured".to_owned(),
        UnknownHost { given, .. } => format!("host {given} is not configured"),
        NotAuthenticated { host } => format!("you are not logged in to {host}"),
        JobTokenElsewhere { host, .. } => {
            format!("the token of this Forgejo Actions job is not for {host}")
        }
        UnknownLogin { host, login, var: None, .. } => format!("{host} has no login {login}"),
        UnknownLogin { host, login, var: Some(var), .. } => {
            format!("{host} has no login {login}, which ${var} names")
        }
        WebSessionMissing { host } => format!("no web session for {host}"),
        WebSessionExpired { host } => format!("your web session for {host} has expired"),
        WebRefused { path, status, answer } => match answer {
            WebAnswer::Said(m) => {
                format!("Forgejo refused that: {}", m.trim_end_matches('.'))
            }
            WebAnswer::Silent => format!("Forgejo answered HTTP {status} to {path}"),
            WebAnswer::Moved { from, to, .. } => format!("{from} has moved to {to}"),
            WebAnswer::Redirected { to, .. } => {
                format!("Forgejo answered {path} by sending it on to {to}")
            }
        },
        WebLoginFailed { host, .. } => format!("{host} rejected the sign-in"),
        WebAuthnRequired { host } => {
            format!("the account on {host} requires WebAuthn, which needs a browser")
        }
        TokenRejected { host, .. } => format!("{host} refused your token (HTTP 401)"),
        InsufficientScope { .. } => "token is missing a required scope (HTTP 403)".to_owned(),
        TwoFactorRequired { host } => format!("{host} requires a two-factor code"),
        PasswordRequired { host } => {
            format!("{host} takes a password for this, not a token (HTTP 401)")
        }
        BasicAuthRefused { host, reason, .. } => match reason {
            BasicRefusal::SecurityKeyEnrolled => {
                format!("{host} takes no password for an account with a security key (HTTP 401)")
            }
            BasicRefusal::InvalidOtp => {
                format!("{host} did not accept the two-factor code (HTTP 401)")
            }
            BasicRefusal::Disabled => {
                format!("{host} takes no password on its API (HTTP 401)")
            }
            BasicRefusal::NotAccepted => {
                format!("{host} did not accept the login and password (HTTP 401)")
            }
        },
        SignatureNotAccepted { host, .. } => {
            format!("{host} did not accept the signature of your SSH key (HTTP 401)")
        }
        SignatureClock { host, ahead_secs } => {
            let way = if *ahead_secs < 0 { "behind" } else { "ahead of" };
            format!(
                "the clock of {host} is {} {way} this machine's",
                span(std::time::Duration::from_secs(ahead_secs.unsigned_abs()))
            )
        }
        SshSigning { failure, .. } => match failure {
            SignFailure::AgentUnavailable => {
                "ssh-agent is not running or cannot be reached".to_owned()
            }
            SignFailure::AgentUnsupported => {
                "ssh-agent signing is not available on this system".to_owned()
            }
            SignFailure::AgentRefused => "ssh-agent did not sign the request".to_owned(),
            SignFailure::AgentNoAnswer => "ssh-agent did not answer in time".to_owned(),
            SignFailure::AgentTooSlow => "each signature took too long to be made".to_owned(),
            SignFailure::AgentNoRsaSha512 => {
                "ssh-agent signed with SHA-1, which Forgejo does not accept".to_owned()
            }
            SignFailure::KeyNotInAgent => "ssh-agent does not hold that key".to_owned(),
            SignFailure::AgentKeyAmbiguous(_) => {
                "ssh-agent holds several keys; name one".to_owned()
            }
            SignFailure::EncryptedKeyNoPrompt => {
                "the SSH key is encrypted and no passphrase can be asked for".to_owned()
            }
            SignFailure::UnsupportedKeyType(t) => {
                format!("Forgejo cannot verify the signatures of an SSH key of type {t}")
            }
            SignFailure::RsaFile => "an RSA key signs requests only through ssh-agent".to_owned(),
            SignFailure::Unreadable(_) => "the SSH key cannot be used".to_owned(),
        },
        KeyringUnavailable { .. } => "OS keyring is unavailable".to_owned(),
        ConfigNotSaved { path, why: NotSaved::Locked { waited, .. } } => format!(
            "could not save {}: another fjo has been saving it for {} s",
            path.display(),
            waited.as_secs()
        ),
        ConfigNotSaved { path, why: NotSaved::Managed { target } } => format!(
            "could not save {}: it is a link to {}, which fjo may not change",
            path.display(),
            target.display()
        ),
        CredFilePermissions { .. } => "your credentials file can be read by other users".to_owned(),
        Warning { problem, .. } => problem.clone(),
        InsecureRedirectRefused { to, .. } => {
            format!("refused to follow a redirect to {to} with certificate verification off")
        }
        RedirectNotFollowed { write: true, .. } => {
            "the instance redirected this change to another address, and fjo did not follow"
                .to_owned()
        }
        RedirectNotFollowed { write: false, .. } => {
            "the instance redirected this request to another address, and fjo did not follow"
                .to_owned()
        }
        RedirectRefused { reason: RedirectRefusal::TooMany { limit }, .. } => {
            format!("gave up after {limit} redirects")
        }
        RedirectRefused { reason: RedirectRefusal::NotHttp { scheme }, .. } => {
            format!("refused to follow a redirect to a {scheme}: URL")
        }
        RedirectRefused { reason: RedirectRefusal::SignedUpgrade { root }, .. } => {
            format!("the instance sent this on to {root}")
        }
        RedirectRefused { reason: RedirectRefusal::Signed { renamed: Some(to) }, .. } => {
            format!("the repository is now called {to}")
        }
        RedirectRefused { reason: RedirectRefusal::Signed { renamed: None }, .. } => {
            "refused to sign a request to an address the server chose".to_owned()
        }
        TlsVerificationDisabled { source: InsecureSource::Flag } => {
            "TLS certificate verification is off for this command".to_owned()
        }
        TlsVerificationDisabled { source: InsecureSource::Setting { host } } => {
            format!("TLS certificate verification is off for {host} (its insecure setting)")
        }
        ConnectionSetting { host, key, .. } => {
            format!("the {key} setting for {host} cannot be used")
        }

        OauthNotSupported { host, .. } => format!("{host} does not offer OAuth login"),
        OauthAuthorizationDenied { host, .. } => format!("{host} did not authorize fjo"),
        OauthStateMismatch { host } => {
            format!("the OAuth reply from {host} did not match the request")
        }
        OauthCallbackUnavailable { reason, .. } => match reason {
            CallbackFailure::Timeout(secs) => {
                format!("nothing came back from your browser within {secs}s")
            }
            CallbackFailure::Bind(_) => "fjo could not listen for the OAuth reply".to_owned(),
        },
        OauthTokenExchangeFailed { host, .. } => format!("{host} refused the OAuth code"),
        OauthRefreshFailed { host, .. } => format!("your OAuth session for {host} has expired"),
        OauthEntropyUnavailable { .. } => {
            "could not generate a secure random value for the login".to_owned()
        }

        NotAGitRepo => "this command works in a Git checkout, and this is not one".to_owned(),
        RepoNotResolved { .. } => "could not determine the repository".to_owned(),
        AmbiguousRemote { .. } => "multiple Git remotes match; select a repository".to_owned(),
        RemoteOnSeveralHosts(SharedName { remote, name, hosts, .. }) => {
            format!("remote {remote} is on {name}, which is {}", hosts.join(" and "))
        }
        RemoteHostUnknown { remote, host, .. } => {
            format!("remote {remote} uses unconfigured host {host}")
        }

        // Two different claims, and only one of them is ever supported by evidence. `probed`
        // means `GET /repos/{owner}/{repo}` was run and 404'd, so the repository is genuinely
        // unreachable. Without it nobody asked, and saying the repository could not be found
        // would be inventing the result of a request that was never sent — visibly so once
        // `server says:` prints a sentence about a branch two lines below.
        RepoNotFound { slug, host, probed: true, .. } => {
            format!("could not find the repository {slug} on {host} (HTTP 404)")
        }
        RepoNotFound { slug, host, .. } => {
            format!("repository or resource not found under {slug} on {host} (HTTP 404)")
        }
        // With the status: a kind alone cannot tell, so `error_headline` says when it was not.
        ResourceNotFound { kind, id, slug, org, .. } => {
            not_found_headline(*kind, id, slug.as_ref(), org.as_deref(), true)
        }
        RouteNotFound { .. } => "API endpoint not found (HTTP 404)".to_owned(),
        Conflict { .. } => "request conflicts with the current state (HTTP 409)".to_owned(),
        Validation { status, .. } => {
            format!("the server rejected the values in this request (HTTP {status})")
        }
        QuotaExceeded { .. } => "the storage quota is full (HTTP 413)".to_owned(),
        Archived { slug, .. } => {
            format!("{slug} is archived and read-only (HTTP 423)")
        }
        StateConflict { resource, state, .. } => {
            let what = resource.clone().unwrap_or_else(|| "that resource".to_owned());
            match state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => format!("operation unavailable: {what} is {s}"),
                None => format!("operation unavailable in the current state of {what}"),
            }
        }
        ChecksPending { subject, .. } => {
            format!("checks are pending on {}", subject.describe())
        }
        ChecksFailed { subject, failed, .. } => {
            let what = subject.describe();
            match failed.len() {
                1 => format!("a check on {what} failed"),
                0 => format!("the checks on {what} did not pass"),
                n => format!("{n} checks on {what} failed"),
            }
        }
        RunFailed { run, conclusion, .. } => match conclusion.trim() {
            "" => format!("workflow run {run} did not succeed"),
            c => format!("workflow run {run} ended in {c}"),
        },
        RunHeadMismatch { run, run_sha, expected, .. } => format!(
            "workflow run {run} is of commit {}, not the expected {}",
            crate::types::sha::abbreviate(run_sha, crate::types::CommitSha::SHORT),
            expected.short()
        ),
        CiFailed { sha, failed, .. } => match failed.len() {
            0 => format!("CI did not pass for commit {}", sha.short()),
            1 => format!("1 workflow run failed for commit {}", sha.short()),
            n => format!("{n} workflow runs failed for commit {}", sha.short()),
        },
        DoctorFailed { failed, total, .. } => {
            let checks = if *total == 1 { "check" } else { "checks" };
            format!("{failed} of {total} {checks} failed")
        }
        CiPending { sha, pending, .. } => match pending.len() {
            0 | 1 => format!("CI is still running for commit {}", sha.short()),
            n => format!("{n} workflow runs are still running for commit {}", sha.short()),
        },
        CiNoRuns { sha, workflow, .. } => {
            let of = workflow.as_ref().map(|w| format!(" of {}", crate::http::redact::name(w)));
            format!("no Actions run{} appeared for commit {}", of.unwrap_or_default(), sha.short())
        }
        StillPending { what, waited, failed, .. } => {
            let failed = failed.as_ref().map(|why| format!("; the latest request failed: {why}"));
            format!("{what} is still pending after {}{}", span(*waited), failed.unwrap_or_default())
        }
        PaginationDidNotTerminate { pages, .. } => {
            format!("pagination stopped after {pages} pages without reaching the end")
        }
        RateLimited { host, .. } => format!("rate limit reached on {host} (HTTP 429)"),
        Forbidden { .. } => "permission denied (HTTP 403)".to_owned(),
        ServerError { status, .. } => format!("server error (HTTP {status})"),
        UnexpectedStatus { status, .. } => {
            format!("unexpected HTTP status {status}")
        }

        Decode { .. } => "unexpected API response format".to_owned(),

        NotMade { message: msg, .. } | Usage(msg) => msg.clone(),
        UnknownJsonField { given, .. } => {
            // Not "--json": the same selection is made by --csv, and the message must fit both.
            format!("unknown output field: {given}")
        }
        JqCompile { .. } => "invalid --jq expression".to_owned(),
        Template { .. } => "invalid --template syntax".to_owned(),
        GitFailed { command, .. } => {
            format!("Git command failed: {}", first_words(command))
        }
        AgitRefused { refspec, .. } => format!("the AGit push to {refspec} was refused"),
        UpdateAvailable { current, latest } => {
            format!("fjo {latest} is available, and this is {current}")
        }
        Upgrade(problem) => upgrade_headline(problem),
        Io(e) => format!("a local file operation failed: {e}"),
        TargetsFailed { phase: TargetsPhase::Check, failed, total, .. } => {
            format!("{} of {total} targets failed their check; nothing was changed", failed.len())
        }
        TargetsFailed { phase: TargetsPhase::Act, failed, total, .. } => {
            format!("{} of {total} targets failed", failed.len())
        }
        PartlyDone { what, failed, .. } => format!(
            "{what}, but {} step{} after it failed",
            failed.len(),
            if failed.len() == 1 { "" } else { "s" }
        ),
        AnsweredNo => "the answer is no".to_owned(),
        Cancelled { .. } => "cancelled".to_owned(),
        DryRunWithheld { what } => format!("dry run: withheld {what}"),
    }
}

fn upgrade_headline(problem: &UpgradeProblem) -> String {
    use UpgradeProblem::*;
    match problem {
        ReleaseList { failure: FetchFailure::RateLimited, .. } => {
            "GitHub rate-limited the request for fjo's release list".to_owned()
        }
        ReleaseList { .. } => "could not read fjo's release list".to_owned(),
        NoRelease { .. } => "the release list holds no release of fjo".to_owned(),
        Download { .. } => "could not download the release".to_owned(),
        UnsupportedPlatform { os, arch } => {
            format!("there is no published build of fjo for {arch} {os}")
        }
        PredatesSelfUpdate { tag, .. } => {
            format!("fjo {tag} was released before `fjo upgrade` existed")
        }
        NoSuchRelease { tag, target } => format!("there is no fjo {tag} for {target}"),
        ChecksumMismatch { .. } => "the download does not match its published checksum".to_owned(),
        Unusable { .. } => "the downloaded binary failed its test run".to_owned(),
        NotWritable { dir, .. } => {
            format!("fjo cannot replace itself: {} is not writable", dir.display())
        }
        CargoManaged { .. } => "this fjo was installed with cargo".to_owned(),
        ContainerImage { .. } => "this fjo is part of a container image".to_owned(),
        Replace { path, .. } => format!("could not replace {}", path.display()),
    }
}

/// The first few words of a command, so a headline naming it stays one readable line. The whole
/// command is in the facts block directly underneath, so nothing is lost by clipping here.
fn first_words(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().take(3).collect();
    if command.split_whitespace().count() > 3 {
        format!("{} …", words.join(" "))
    } else {
        words.join(" ")
    }
}

/// The full three-part diagnostic.
pub fn render(err: &Error, color: Color) -> String {
    let mut advice = advised(err);
    if let Some(hint) = &err.ctx.hint {
        advice.todo.push(Line::note(hint.clone()));
    }

    let mut facts: Vec<(String, String)> = Vec::new();
    if let Some(request) = request_line(&err.ctx) {
        facts.push(("request".to_owned(), request));
    }
    facts.extend(std::mem::take(&mut advice.facts));
    if let Some(source) = token_source_line(&err.ctx) {
        // Placed last, because it is context for the *credential* rather than for the failure,
        // and only shown for failures where the credential is implicated.
        if credential_relevant(&err.kind) {
            facts.push(("token from".to_owned(), source));
        }
    }

    let mut out = String::new();
    let _ = write!(out, "{} {}", color.paint("error:", bold_red()), error_headline(err));

    if !facts.is_empty() {
        out.push_str("\n\n");
        // Align values one column past the longest key, so the block scans vertically.
        let width = facts.iter().map(|(k, _)| k.len()).max().unwrap_or(0) + 1;
        for (key, value) in &facts {
            let label = if key.is_empty() { String::new() } else { format!("{key}:") };
            let _ = writeln!(out, "  {label:<width$} {value}");
        }
        // Trim the trailing newline; the "what to do" block adds its own separator.
        while out.ends_with('\n') {
            out.pop();
        }
    }

    if !advice.todo.is_empty() {
        out.push_str("\n\n");
        let _ = writeln!(out, "{}", color.paint("what to do:", bold()));
        for line in advice.lines() {
            let pad = " ".repeat(2 + line.hang);
            for (i, part) in line.lines(color).into_iter().enumerate() {
                if i == 0 {
                    let _ = writeln!(out, "  {part}");
                } else {
                    let _ = writeln!(out, "{pad}{part}");
                }
            }
        }
        while out.ends_with('\n') {
            out.pop();
        }
    }

    out
}

/// `POST /api/v1/repos/perf3ct/fjo/issues`
/// The server's own words for an OAuth failure, preferring `error_description` over the bare
/// `error` code.
///
/// Forgejo's OAuth handlers return both, and the description is the one written for a human —
/// "PKCE is required for public clients" says what to fix, where `invalid_request` does not.
/// Neither is ever paraphrased: `docs/porcelain-conventions.md` is explicit that a server
/// message is never swallowed, and a guess about someone else's error is worse than a quote.
fn oauth_reason(error: &str, description: &Option<String>) -> String {
    match description {
        Some(d) if !d.trim().is_empty() => d.clone(),
        _ => error.to_owned(),
    }
}

fn request_line(ctx: &RequestCtx) -> Option<String> {
    let path = ctx.path.as_deref()?;
    Some(match &ctx.method {
        Some(m) => format!("{m} {path}"),
        None => path.to_owned(),
    })
}

/// Where the credential came from. This is the difference between "your token was rejected" and
/// "the token in your keyring under `fjo:git.example.org` was rejected" — the second tells the
/// user which of their three credentials to go fix.
fn token_source_line(ctx: &RequestCtx) -> Option<String> {
    Some(match ctx.token_source.as_ref()? {
        TokenSource::Keyring { entry } => format!("the OS keyring, entry {entry}"),
        TokenSource::File { path } => format!("the file {}", path.display()),
        TokenSource::Env { var } => format!("the environment variable {var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    })
}

fn credential_relevant(kind: &ErrorKind) -> bool {
    use ErrorKind::*;
    matches!(
        kind,
        TokenRejected { .. }
            | InsufficientScope { .. }
            | NotAuthenticated { .. }
            | TwoFactorRequired { .. }
            | SignatureNotAccepted { .. }
            | BasicAuthRefused { .. }
            | PasswordRequired { .. }
            | Forbidden { .. }
            | RepoNotFound { .. }
            | OauthStateMismatch { .. }
            | OauthCallbackUnavailable { .. }
            | OauthTokenExchangeFailed { .. }
            | OauthRefreshFailed { .. }
    )
}

/// Whether the hint stands in for the general advice on a refusal: a file on the web root has no
/// number to check and no list, and one asked for as nobody is not the account's to be let at.
/// Nor does a command that knows why the thing is not there ([`Error::with_advice`]) need any.
fn hint_is_the_advice(ctx: &RequestCtx) -> bool {
    (ctx.advises || ctx.route == crate::error::Route::Web) && ctx.hint.is_some()
}

/// The step that reads what the failed request was for: a `GET`, whatever its method was, of
/// its path or, for an action route such as `runs/5/rerun`, of the resource it acted on (see
/// [`read_back`](super::read_back)). Where nothing in the API reads it, the step says to check
/// the resource and names no command. What "read the current state" and "check whether it went
/// through" mean: repeating a `DELETE` to find out would send it again.
///
/// With no request (a conflict fjo found itself) the step views the repository the command
/// acted on, or, with none known, says to check what it acted on; with a request on the web
/// root rather than the API (a release asset download) it is about the web interface, since
/// `fjo api` takes only API paths.
fn api_command(ctx: &RequestCtx) -> Step {
    if ctx.path.is_none() {
        return match ctx.repo.as_deref().and_then(|r| r.parse::<RepoSlug>().ok()) {
            Some(slug) => Step::Fjo(here_command(ctx, None, "repo view", Some(&slug))),
            None => Step::Prose("check what the command acted on".to_owned()),
        };
    }
    let Some(rel) = api_rel(ctx) else {
        return Step::Prose("check the resource in the web interface".to_owned());
    };
    match read_back(ctx.method.as_deref(), rel) {
        _ if ctx.logging_in => Step::Prose("check the account in the web interface".to_owned()),
        ReadBack::Path(rel) => Step::Api(api_words(ctx, &rel, None)),
        ReadBack::Unreadable => Step::Prose("check the resource the request acted on".to_owned()),
    }
}

/// `fjo api <path>` for the failed request's path, on the instance it ran against; `None` when
/// the error names no request, or a request `fjo api` cannot send (one on the web root), and
/// then a remedy has no command step for it rather than one about something else.
fn api_request(ctx: &RequestCtx) -> Option<Step> {
    Some(Step::Api(api_words(ctx, api_rel(ctx)?, None)))
}

/// The failed request's path relative to `/api/v1/`, as `fjo api` takes it; `None` for no
/// request, or one sent to the web root ([`Route::Web`](crate::error::Route::Web)), which
/// `fjo api` would send to a different place — whatever its path says, since a repository `v1`
/// owned by `api` has `/api/v1/` in every web path.
///
/// Only the path is searched for the prefix, which a subpath install puts after its subpath: a
/// query or fragment may name an API path of its own (`/x?redirect_to=/api/v1/y`). What
/// follows the prefix, query and fragment included, is the result.
fn api_rel(ctx: &RequestCtx) -> Option<&str> {
    if ctx.route == crate::error::Route::Web {
        return None;
    }
    let path = ctx.path.as_deref()?;
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let at = path[..end].find("/api/v1/")?;
    Some(path[at + "/api/v1/".len()..].trim_start_matches('/'))
}

/// `fjo api [-X method] <rel>` on the instance the request ran against.
fn api_words(ctx: &RequestCtx, rel: &str, method: Option<&str>) -> Command {
    let rel = crate::dry_run::shell_word(rel);
    let words = match method {
        Some("GET") | None => format!("api {rel}"),
        Some(m) => format!("api -X {m} {rel}"),
    };
    here_command(ctx, None, &words, None)
}

/// Whether the request only asked for something, so that a refusal changed nothing by its nature.
fn reads(ctx: &RequestCtx) -> bool {
    ctx.method.as_deref() == Some("GET")
}

/// The web address of the instance the command ran against, path prefix included, for "do it in
/// the web interface" advice: where the failed request went, or, of an error that sent none, of
/// the instance the command picked, of `fallback`, the host the error itself names, or of the
/// host the request named.
fn web_base(ctx: &RequestCtx, fallback: Option<&str>) -> String {
    if let Some(root) = &ctx.web_root {
        return root.clone();
    }
    match ctx.instance.as_deref().or(fallback).or(ctx.host.as_deref()) {
        Some(h) => root_url(h),
        None => "https://your-instance".to_owned(),
    }
}

fn settings_hint(ctx: &RequestCtx) -> String {
    format!("{}/user/settings/applications", web_base(ctx, None))
}

/// `scheme://at` with the path prefix the instance is served under when `at`, a host the request
/// went to with or without a port, is the instance: what a remedy that changes the scheme or
/// the port of an address must keep.
fn moved_root(ctx: &RequestCtx, scheme: &str, host: &str, at: &str) -> String {
    let bare = crate::config::hosts::split_port(host).map_or(host, |(name, _)| name);
    let prefix = ctx
        .instance
        .as_deref()
        .and_then(|i| url::Url::parse(&root_url(i)).ok())
        .filter(|u| u.host_str() == Some(bare))
        .map(|u| u.path().trim_end_matches('/').to_owned())
        .unwrap_or_default();
    format!("{scheme}://{at}{prefix}")
}

/// A `fjo` command for a hint or a remedy to name: `fjo <words>`, then `--host <host>` when the
/// instance is known and `-R owner/name` when a repository is, each quoted where a shell would
/// split it. `words` are pasted as given, so the caller quotes any it builds from data.
///
/// The host is the instance as `hosts.toml` saves it, which selects it exactly, in `--host` —
/// never folded into `-R host/owner/name`, which `-R` reads otherwise for a subpath install
/// (`h.example/forgejo/o/r` is the repository `o/r` on `h.example`). A bare `-R owner/name`, or no
/// `--host` at all, reaches whichever host the place the command is pasted in does, so every
/// caller that knows the instance passes it.
///
/// The one rendering of such a command, for every remedy in this module and every hint `fjo`
/// prints, so none can name a command without its host. A command that names data the user
/// gave (a branch, a milestone, a package) passes it to [`command_with`] instead.
pub fn command(words: &str, host: Option<&str>, repo: Option<&RepoSlug>) -> String {
    command_with(words, &[], host, repo).to_string()
}

/// Who a printed command acts as: the `--login` and `--sudo` this run was given. Whatever is per
/// user (a stopwatch, tracked time, notifications, keys, the author of an issue, "who am I")
/// means someone else's without them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub login: Option<String>,
    pub sudo: Option<String>,
}

/// Have every `fjo` command this thread builds from now on act as `identity`: `--login` and
/// `--sudo` as this run was given them, so a pasted hint acts as this run did.
///
/// Set once, where the command line is read, for the reason [`spell_host_as`] is: every hint, in
/// this module or a command's own, carries it without each being handed it.
pub fn act_as(identity: Identity) {
    IDENTITY.with(|i| *i.borrow_mut() = identity);
}

/// Have the commands for credentials that this thread builds from now on name `login` on the host
/// saved as `host`, which this run acts as because a variable says so: those commands go by
/// `--login` alone, and would otherwise be about the active login.
pub fn act_as_chosen(host: &str, login: &str) {
    CHOSEN.with(|c| *c.borrow_mut() = Some((host.to_owned(), login.to_owned())));
}

/// The commands that no variable chooses the login of.
const BY_FLAG: &[&str] = &["auth export", "auth login", "auth logout", "auth token"];

/// The first words of the commands that act on this machine alone, so on no account.
const LOCAL: &[&str] = &["alias", "completion", "config", "raw search", "schema", "upgrade"];

/// The first words of the commands that act on an instance alone, in no repository.
const INSTANCE: &[&str] = &["admin", "api", "auth", "nodeinfo", "notification"];

/// The first words of the commands that use the checkout they run in, whatever `-R` says: they
/// write there, or read a branch or a commit from it.
const CHECKOUT: &[&str] = &[
    "browse",
    "auth setup-git --local",
    "ci",
    "pr checkout",
    "pr close",
    "pr create",
    "pr merge",
    "repo clone",
    "repo create",
    "repo fork",
    "repo set-default",
    "repo sync",
    "workflow run",
];

/// Whether `words` start with one of `groups`.
fn among(words: &str, groups: &[&str]) -> bool {
    groups.iter().any(|group| {
        words.strip_prefix(group).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

/// Have every `fjo` command this thread builds from now on that depends on the directory it runs
/// in name `dir`, this run's `--cwd`, so that pasted elsewhere it finds the same checkout. Set
/// where [`act_as`] is.
pub fn work_in(dir: Option<std::path::PathBuf>) {
    WORK_DIR.with(|d| *d.borrow_mut() = dir);
}

impl Identity {
    /// Who `fjo <words>` acts as when this run suggests it. `fjo auth` handles the credentials
    /// themselves, which `--sudo` does not change, so it keeps `--login` alone.
    fn suggested(words: &str) -> Self {
        if among(words, LOCAL) {
            return Self::default();
        }
        let acting = IDENTITY.with(|i| i.borrow().clone());
        if among(words, &["auth"]) { Self { sudo: None, ..acting } } else { acting }
    }
}

/// A `fjo` command a hint or a remedy prints, kept in parts until it is printed so that adding
/// to it cannot change what its parts mean.
///
/// It holds the words a caller writes (the verb and any flags, pasted as given), the instance as
/// `--host`, the repository as `-R`, who it acts as (this run's `--login` and `--sudo`, see
/// [`act_as`]), flags added afterwards, and the operands: data the user named, which are
/// shell-quoted when printed. Printed, it reads
/// `fjo <words> [operands] [--host h] [-R o/r] [--cwd d] [--login l] [--sudo u] [flags]`, or, when
/// an operand starts with `-` and would be read as a flag, the same with `-- <operands>` last. So a
/// flag added with [`Command::flag`] or a host with [`Command::with_host`] always lands before the
/// `--`, never among the operands, and an operand containing ` -- ` stays one quoted word.
///
/// [`command_with`] and [`ci_command`] build one; [`command`] prints one with no operands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The verb and any flags the caller wrote, pasted as given.
    words: String,
    /// `--host <host>`'s value, already spelled ([`host_word`]) and quoted.
    host: Option<String>,
    /// `-R` and its value, as [`flag_and_value`] writes them.
    repo: Option<String>,
    /// `--login` and `--sudo`, unquoted; quoted when printed.
    identity: Identity,
    /// The host and login of [`act_as_chosen`], printed where the command is for that host and
    /// `identity` names no login.
    chosen: Option<Box<(String, String)>>,
    /// This run's `--cwd`, printed where the command depends on it ([`Command::cwd`]).
    cwd: Option<std::path::PathBuf>,
    /// Flags added after the command was built, pasted as given.
    flags: Vec<String>,
    /// Operands, unquoted; quoted when printed.
    operands: Vec<String>,
}

impl Command {
    /// `fjo <words>`, acting as whoever this run does ([`act_as`]): the verb and any flags,
    /// pasted as given, so the caller quotes any word it builds from data. Data the user named
    /// goes in [`Command::operand`] instead.
    pub fn new(words: &str) -> Self {
        Self {
            words: words.to_owned(),
            host: None,
            repo: None,
            identity: Identity::suggested(words),
            chosen: CHOSEN
                .with(|c| c.borrow().clone())
                .filter(|_| among(words, BY_FLAG))
                .map(Box::new),
            cwd: WORK_DIR.with(|d| d.borrow().clone()),
            flags: Vec::new(),
            operands: Vec::new(),
        }
    }

    /// One more operand: data the user named, quoted where a shell would split it, and put
    /// behind `--` when any operand starts with `-`.
    #[must_use]
    pub fn operand(mut self, operand: &str) -> Self {
        self.operands.push(operand.to_owned());
        self
    }

    /// One more flag, pasted as given (`--all`, `--appear-timeout 300`), after `--host` and `-R`
    /// and before any `--` that ends the flags. A flag carrying a value someone else named goes
    /// through [`Command::flag_value`], which quotes it.
    #[must_use]
    pub fn flag(mut self, words: &str) -> Self {
        self.flags.push(words.to_owned());
        self
    }

    /// This command acting as `identity` rather than as this run does.
    #[must_use]
    pub fn acting_as(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self.chosen = None;
        self
    }

    /// This command as the saved account `login`, for one about an account the run was not
    /// started as.
    #[must_use]
    pub fn with_login(self, login: &str) -> Self {
        self.acting_as(Identity { login: Some(login.to_owned()), sudo: None })
    }

    /// This command for someone else to run: without this run's `--login`, which names one of
    /// the caller's saved accounts, or `--sudo`, which acts as whoever the caller named, or its
    /// `--cwd`, a directory of the caller's.
    #[must_use]
    pub fn for_another(self) -> Self {
        Self { cwd: None, ..self }.acting_as(Identity::default())
    }

    /// This command without `--sudo`, for one that refuses it (a package registry write acts as
    /// the token's own user).
    #[must_use]
    pub fn without_sudo(mut self) -> Self {
        self.identity.sudo = None;
        self
    }

    /// A flag and its value: `name value`, the value quoted where a shell would split it, or
    /// `name=value` when the value starts with `-`, which pasted as a word of its own would be
    /// read as another flag (`--head -x`). For a value the user or the server named; a value
    /// written into the hint itself can go through [`Command::flag`]. Like it, the flag lands
    /// after `--host` and `-R` and before any `--` that ends the flags.
    #[must_use]
    pub fn flag_value(self, name: &str, value: &str) -> Self {
        self.flag(&flag_and_value(name, value))
    }

    /// [`Command::flag`] for each of `words`, in order.
    #[must_use]
    pub fn flags<'a>(self, words: impl IntoIterator<Item = &'a str>) -> Self {
        words.into_iter().fold(self, Command::flag)
    }

    /// `--host <host>`, as saved, spelled by its address where [`spell_host_as`] says so and
    /// quoted; it replaces any `--host` already set. An empty `host` names none and changes
    /// nothing. Credentials in it are left out ([`HostFlag`]), wherever it came from.
    #[must_use]
    pub fn with_host(mut self, host: &str) -> Self {
        if !host.is_empty() {
            self.chosen = self.chosen.filter(|chosen| chosen.0 == host);
            self.host = Some(host_word(host));
        }
        self
    }

    /// `-R owner/name`; it replaces any `-R` already set.
    #[must_use]
    pub fn with_repo(mut self, repo: &RepoSlug) -> Self {
        self.repo = Some(flag_and_value("-R", &repo.to_string()));
        self
    }

    /// `--cwd`'s value, for a command that means something else in another directory: one that
    /// uses the checkout, or that would find its instance, its repository or its pull request in
    /// it, having none of its own.
    fn cwd(&self) -> Option<std::borrow::Cow<'_, str>> {
        let words = self.words.as_str();
        // `fjo api 'repos/{owner}/{repo}'` is filled in from the checkout.
        let filled = words.contains('{') || self.operands.iter().any(|o| o.contains('{'));
        let settled = self.host.is_some()
            && !filled
            && !among(words, CHECKOUT)
            && !(among(words, &["commit", "pr"]) && self.operands.is_empty())
            && (self.repo.is_some() || among(words, INSTANCE));
        let dir = self.cwd.as_deref().filter(|_| !settled && !among(words, LOCAL))?;
        Some(dir.to_string_lossy())
    }

    /// Whether the command names its instance with `--host`.
    pub fn has_host(&self) -> bool {
        self.host.is_some()
    }
}

/// `name value`, the value quoted where a shell would split it, or `name=value` for one that
/// starts with `-`: see [`Command::flag_value`].
pub fn flag_and_value(name: &str, value: &str) -> String {
    let gap = if value.starts_with('-') { '=' } else { ' ' };
    format!("{name}{gap}{}", crate::dry_run::shell_word(value))
}

impl std::fmt::Display for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let operands = |f: &mut std::fmt::Formatter<'_>| {
            self.operands.iter().try_for_each(|o| write!(f, " {}", crate::dry_run::shell_word(o)))
        };
        let flag_like = self.operands.iter().any(|o| o.starts_with('-'));
        write!(f, "fjo {}", self.words)?;
        if !flag_like {
            operands(f)?;
        }
        if let Some(h) = &self.host {
            write!(f, " --host {h}")?;
        }
        if let Some(r) = &self.repo {
            write!(f, " {r}")?;
        }
        if let Some(dir) = self.cwd() {
            write!(f, " {}", flag_and_value("--cwd", &dir))?;
        }
        let chosen = self.chosen.as_ref().map(|chosen| &chosen.1);
        let login = self.identity.login.as_ref().or(chosen);
        for (name, value) in [("--login", login), ("--sudo", self.identity.sudo.as_ref())] {
            if let Some(value) = value {
                write!(f, " {}", flag_and_value(name, value))?;
            }
        }
        self.flags.iter().try_for_each(|w| write!(f, " {w}"))?;
        if flag_like {
            f.write_str(" --")?;
            operands(f)?;
        }
        Ok(())
    }
}

impl From<Command> for String {
    fn from(cmd: Command) -> Self {
        cmd.to_string()
    }
}

/// A command an error carries for the user to run next: a `fjo` command, kept in parts so the
/// rendering can name the instance in it ([`Command::with_host`]), or another program's (`git
/// …`), printed as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Carried {
    /// A `fjo` command.
    Fjo(Command),
    /// Another program's command, as the user would type it.
    Other(String),
    /// Commands that each need the one before: one line joined by `&&`, so that pasting it
    /// stops where one fails.
    Then(Vec<Carried>),
}

impl Carried {
    /// `steps` as one command, each of which needs the one before it.
    pub fn in_turn(steps: impl IntoIterator<Item = Carried>) -> Self {
        let mut steps: Vec<Carried> = steps.into_iter().collect();
        match steps.len() {
            1 => steps.remove(0),
            _ => Carried::Then(steps),
        }
    }

    /// This command, with `on` applied to each `fjo` one in it.
    fn map_fjo(&self, on: &impl Fn(&Command) -> Command) -> Self {
        match self {
            Carried::Fjo(cmd) => Carried::Fjo(on(cmd)),
            Carried::Other(cmd) => Carried::Other(cmd.clone()),
            Carried::Then(steps) => Carried::Then(steps.iter().map(|s| s.map_fjo(on)).collect()),
        }
    }
}

impl From<Command> for Carried {
    fn from(cmd: Command) -> Self {
        Carried::Fjo(cmd)
    }
}

impl std::fmt::Display for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Carried::Fjo(cmd) => cmd.fmt(f),
            Carried::Other(cmd) => f.write_str(cmd),
            Carried::Then(steps) => steps.iter().enumerate().try_for_each(|(i, step)| {
                f.write_str(if i == 0 { "" } else { " && " })?;
                step.fmt(f)
            }),
        }
    }
}

thread_local! {
    /// Who a printed command acts as; see [`act_as`].
    static IDENTITY: std::cell::RefCell<Identity> =
        const { std::cell::RefCell::new(Identity { login: None, sudo: None }) };
    /// The host and the login a variable chose; see [`act_as_chosen`].
    static CHOSEN: std::cell::RefCell<Option<(String, String)>> =
        const { std::cell::RefCell::new(None) };
    /// This run's `--cwd`; see [`work_in`].
    static WORK_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
    /// The root URL of each saved host, by its name; see [`root_is`].
    static ROOTS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Saved host names a printed `--host` spells as an address instead; see [`spell_host_as`].
    static ADDRESSES: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Spell the host saved as `name` as `address` in every `--host` this thread prints from now on.
///
/// For a host whose name alone a later run would read with another scheme
/// ([`HostEntry::host_flag`](crate::config::HostEntry::host_flag)): `--host h:3000` for a
/// plain-http host reconnects over https, `--host http://h:3000` does not. Called by whatever
/// chooses the hosts a command runs against (`fjo`'s runtime), so every hint, in this module or
/// the command's own, names the host the same way without each carrying its scheme. A command
/// runs on one thread, so this is as wide as the run and no wider.
pub fn spell_host_as(name: &str, address: &str) {
    ADDRESSES.with(|a| {
        let mut a = a.borrow_mut();
        a.retain(|(n, _)| n != name);
        a.push((name.to_owned(), address.to_owned()));
    });
}

/// Record that the host saved as `name` is served at `url`, path prefix included: what a web
/// address or a `curl` this thread prints from now on starts with. Called with
/// [`spell_host_as`], for the same reason.
pub fn root_is(name: &str, url: &str) {
    ROOTS.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|(n, _)| n != name);
        r.push((name.to_owned(), url.trim_end_matches('/').to_owned()));
    });
}

/// The root URL of the host `name`, as [`root_is`] recorded it, or as the name reads.
fn root_url(name: &str) -> String {
    let known = ROOTS.with(|r| r.borrow().iter().find(|(n, _)| n == name).map(|(_, u)| u.clone()));
    let url = known.unwrap_or_else(|| {
        crate::config::NamedHost::parse(name)
            .map_or_else(|_| format!("https://{name}"), |n| n.root())
    });
    crate::http::redact::without_credentials(&url)
}

/// How a printed `--host` names the host saved as `name`: its address when [`spell_host_as`] gave
/// one, otherwise the name.
fn host_word(name: &str) -> String {
    let spelled =
        ADDRESSES.with(|a| a.borrow().iter().find(|(n, _)| n == name).map(|(_, a)| a.clone()));
    let word = spelled.as_deref().unwrap_or(name);
    // A saved name that holds credentials is shown masked, and typed so it selects its entry.
    if word.contains('@') && !word.contains(crate::http::redact::MASK) {
        return crate::dry_run::shell_word(HostFlag::typed(word).as_str());
    }
    crate::dry_run::shell_word(word)
}

/// [`command`] for a command with operands: data the user named, which this quotes. `words` are
/// the verb and any flags, as the caller writes them.
///
/// An operand that starts with `-` (a milestone `-rc1`) would be read as a flag when the command
/// is pasted, so then `--host` and `-R` come first and `--` ends the flags before the operands:
/// `fjo milestone view --host h -R o/r -- -rc1`. Otherwise the operands keep their place after
/// `words`. A flag to add goes through [`Command::flag`], which keeps it before that `--`.
pub fn command_with(
    words: &str,
    operands: &[&str],
    host: Option<&str>,
    repo: Option<&RepoSlug>,
) -> Command {
    let cmd = operands.iter().fold(Command::new(words), |c, o| c.operand(o));
    let cmd = match host {
        Some(h) => cmd.with_host(h),
        None => cmd,
    };
    match repo {
        Some(r) => cmd.with_repo(r),
        None => cmd,
    }
}

/// The command that stops sending one configured header to `host`, leaving the others.
fn drop_header(header: &str, host: &str) -> String {
    command_with("config set headers", &[&format!("{header}:")], Some(host), None).to_string()
}

/// `fjo ci <verb> [target]` through [`command`]: the target when there was one (none means "the
/// branch you are on", which must stay implicit), then the `--workflow` filter the runs were
/// selected with (without it `ci rerun` would rerun every failed workflow of the commit), then
/// `--host` and `-R` as given.
///
/// Whether the command needs `-R` is the caller's decision, which knows whether the user gave
/// one and whether the target already names the repository (a pull request URL does). `fjo ci`
/// builds its own `next:` hint with this too, so the two never disagree.
///
/// What is printed is meant to be pasted, so it is pasteable: a target written as a URL loses
/// its userinfo and any sensitive query parameter rather than showing them masked (a command
/// with `<redacted>` in it does not run), and every word is quoted where a shell would split it.
pub fn ci_command(
    verb: &str,
    target: Option<&str>,
    workflow: Option<&str>,
    host: Option<&str>,
    repo: Option<&RepoSlug>,
) -> Command {
    let target = target.map(str::trim).filter(|t| !t.is_empty()).map(|t| {
        if crate::types::written_as_url(t) {
            crate::http::redact::without_credentials(t)
        } else {
            t.to_owned()
        }
    });
    let operands: Vec<&str> = target.iter().map(String::as_str).collect();
    let cmd = command_with(&format!("ci {verb}"), &operands, host, repo);
    match workflow {
        Some(w) => cmd.flag_value("-W", w),
        None => cmd,
    }
}

/// The command that shows `subject`'s checks again, with its operand quoted.
fn recheck(subject: &CheckSubject, host: Option<&str>, repo: Option<&RepoSlug>) -> Command {
    let (words, operand) = subject.recheck();
    command_with(words, &[operand], host, repo)
}

/// [`command`] on the instance the command ran against ([`RequestCtx::instance`]), or on
/// `fallback` — the host the error itself names — until that is known.
fn here(ctx: &RequestCtx, fallback: Option<&str>, words: &str, repo: Option<&RepoSlug>) -> String {
    here_command(ctx, fallback, words, repo).to_string()
}

/// The command that shows whether the instance answers. An `auth login` that failed left no login
/// a `fjo` command could run with, so there it is not one.
fn is_up(ctx: &RequestCtx, fallback: Option<&str>) -> String {
    if ctx.logging_in {
        let version = format!("{}/api/v1/version", web_base(ctx, fallback));
        return format!("curl -sS {}", crate::dry_run::shell_word(&version));
    }
    here(ctx, fallback, "api version", None)
}

/// [`here`] kept in parts, for a remedy that adds a flag to it.
fn here_command(
    ctx: &RequestCtx,
    fallback: Option<&str>,
    words: &str,
    repo: Option<&RepoSlug>,
) -> Command {
    command_with(words, &[], ctx.instance.as_deref().or(fallback), repo)
}

/// `fjo auth login` for the instance the command ran against, or for `host` until that is known.
fn sign_in(ctx: &RequestCtx, host: &str) -> Command {
    here_command(ctx, Some(host), "auth login", None)
}

/// `fjo auth login --host address`, for an address other than the one the command ran against.
fn login_at(address: &str) -> Command {
    Command::new("auth login").with_host(address)
}

/// The step that gives `host` a certificate file it is reached with: the setting, or for a login
/// the flag, since an instance is not saved, and has no settings, until a login to it works.
fn reach_with(ctx: &RequestCtx, host: &str, lead: &str, key: InstanceKey) -> Line {
    let (setting, flag) = match key {
        InstanceKey::ClientCert => {
            ("config set client_cert /path/to/cert.pem", "--client-cert /path/to/cert.pem")
        }
        _ => ("config set ca_file /path/to/ca.pem", "--ca-file /path/to/ca.pem"),
    };
    let line = Line::text(lead);
    let line = if ctx.logging_in {
        line.and_again("run it again with ").and_cmd(flag)
    } else {
        line.and_cmd(here(ctx, Some(host), setting, None))
    };
    line.hang(3)
}

/// `n. run it again with <flag>`, for a remedy that is the user's own command and one more flag.
fn again_with(n: usize, flag: &str) -> Line {
    Line::text(format!("{n}. ")).and_again("run it again with ").and_cmd(flag)
}

/// A `fjo` command a variant carries ([`ErrorKind::TargetsFailed`]'s retry,
/// [`ErrorKind::StillPending`]'s resume), on the instance the command ran against: one that names no host gets `--host <instance>`, as every command
/// [`command`] builds does, through [`Command::with_host`], which spells the host as [`command`]
/// does ([`spell_host_as`]) and keeps it before any `--` that ends the flags. One that names a host
/// keeps it.
fn reaching(ctx: &RequestCtx, cmd: &Command) -> Command {
    match ctx.instance.as_deref() {
        Some(h) if !cmd.has_host() => cmd.clone().with_host(h),
        Some(_) | None => cmd.clone(),
    }
}

/// [`reaching`] for a command that may be another program's ([`ErrorKind::PartlyDone`]'s
/// retries): a `fjo` one names the instance, anything else (`git …`) is left as it is.
fn reaching_carried(ctx: &RequestCtx, cmd: &Carried) -> Step {
    Step::Cmd(cmd.map_fjo(&|cmd| reaching(ctx, cmd)).to_string())
}

/// The `failed:` fact of [`ErrorKind::TargetsFailed`] and [`ErrorKind::PartlyDone`]: each target
/// or step, `name: reason`, with what the server said, the request and the hint of the error that
/// stopped it beneath, as that error alone would have shown them.
fn failures(mut a: Advice, failed: &[(String, StepFailure)]) -> Advice {
    for (i, (name, why)) in failed.iter().enumerate() {
        let line = format!("{name}: {}", why.reason);
        a = if i == 0 { a.fact("failed", line) } else { a.cont(line) };
        if let Some(said) = &why.server_message {
            a = a.cont(format!("  server says: {said}"));
        }
        if let Some(request) = &why.request {
            a = a.cont(format!("  request: {request}"));
        }
        if let Some(hint) = &why.hint {
            a = a.cont(format!("  note: {hint}"));
        }
    }
    a
}

/// The host and repository a variant that carries its own `-R` decision names: its repository's
/// host, as saved, or the instance the command ran against.
fn addressed<'a>(
    repo: Option<&'a RepoRef>,
    ctx: &'a RequestCtx,
) -> (Option<String>, Option<&'a RepoSlug>) {
    let named = repo.and_then(|r| r.host.as_ref()).map(crate::config::NamedHost::as_flag);
    (named.or_else(|| ctx.instance.clone()), repo.map(|r| &r.slug))
}

/// One `failed:` fact for [`ErrorKind::CiFailed`]: `ci.yml (run 6442): failure — jobs: a, b — url`.
/// A run that finished with no conclusion at all says so, rather than ending in a bare `: `.
fn failed_run_line(run: &FailedRun) -> String {
    let conclusion = match run.conclusion.trim() {
        "" => "no conclusion",
        c => c,
    };
    let mut line = format!("{} (run {}): {conclusion}", run.workflow, run.id);
    if !run.failed_jobs.is_empty() {
        line.push_str(&format!(" — jobs: {}", run.failed_jobs.join(", ")));
    }
    if let Some(u) = &run.url {
        line.push_str(&format!(" — {u}"));
    }
    line
}

/// A wait's length as the duration grammar writes it, so it can be passed back as a
/// `--timeout`: `45s`, `10m`, `1h30m`, `2h0m5s` reads `2h5s`. Whole seconds; zero is `0s`.
fn span(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let parts = [(secs / 3600, "h"), (secs / 60 % 60, "m"), (secs % 60, "s")];
    let text: String =
        parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    if text.is_empty() { "0s".to_owned() } else { text }
}

fn quoted(server_message: &str) -> String {
    if server_message.trim().is_empty() {
        "(the server sent no message)".to_owned()
    } else {
        server_message.trim().to_owned()
    }
}

fn join_scopes(v: &[String]) -> String {
    v.join(", ")
}

/// The scope list, or an honest placeholder.
///
/// `classify` fills this from the server's own message, then from `OpMeta::scope`, then from
/// inference, so in practice it is always populated — but a caller that constructs
/// `InsufficientScope` by hand may not, and "create a NEW token that includes  at" is worse than
/// saying we do not know.
fn scopes_or_unknown(v: &[String]) -> String {
    if v.is_empty() {
        "the scope for this route (fjo could not determine it)".to_owned()
    } else {
        join_scopes(v)
    }
}

fn attempts(mut a: Advice, tried: &[Attempt]) -> Advice {
    for (i, attempt) in tried.iter().enumerate() {
        let text = format!("{} — {}", attempt.what, attempt.outcome);
        a = if i == 0 { a.fact("tried", text) } else { a.cont(text) };
    }
    a
}

fn fields_facts(mut a: Advice, fields: &[FieldError]) -> Advice {
    for f in fields {
        a = match &f.field {
            Some(name) => a.fact(name, &f.message),
            None => a.fact("problem", &f.message),
        };
    }
    a
}

/// What a set of checks was about, as the first fact: `pull request: 42`, or `commit: main`
/// with the resolved full SHA unless the revision is that SHA (in any case), so the reader
/// always sees which commit the checks are on.
fn subject_fact(a: Advice, subject: &CheckSubject) -> Advice {
    match subject {
        CheckSubject::PullRequest { index } => a.fact("pull request", index),
        CheckSubject::Commit { rev, sha } if rev.eq_ignore_ascii_case(sha.as_str()) => {
            a.fact("commit", rev)
        }
        CheckSubject::Commit { rev, sha } => a.fact("commit", format!("{rev} ({sha})")),
    }
}

/// A porcelain command that lists things of this kind, for a `ResourceNotFound` remedy: in
/// `slug`, or in `org` for a thing an organization holds.
fn list_command(
    kind: Resource,
    slug: Option<&RepoSlug>,
    org: Option<&str>,
    ctx: &RequestCtx,
) -> String {
    let words = match kind {
        Resource::PullRequest => "pr list --state all",
        Resource::Issue => "issue list --state all",
        Resource::Release => "release list",
        Resource::Label => "label list",
        Resource::Branch => "branch list",
        Resource::BranchProtection => "branch protection list",
        Resource::Tag => "tag list",
        Resource::TagProtection => "tag protection list",
        Resource::Commit => "commit list",
        Resource::Milestone => "milestone list",
        Resource::WorkflowRun => "run list",
        // `team list` lists one organization's teams, so without one it is the organizations.
        Resource::Team => {
            return match org {
                Some(org) => {
                    command_with("team list", &[org], ctx.instance.as_deref(), None).to_string()
                }
                None => here(ctx, None, "org list", None),
            };
        }
        Resource::User => return here(ctx, None, "api users/search --jq '.data[].login'", None),
        Resource::Org => return here(ctx, None, "org list", None),
        // Without a repository these are an organization's or an account's, whose flag is not
        // known here.
        Resource::Runner if slug.is_some() => "runner list",
        Resource::Secret if slug.is_some() => "secret list",
        Resource::Variable if slug.is_some() => "variable list",
        Resource::Workflow if slug.is_some() => "workflow list",
        // No porcelain lists these on its own, so point at what does exist.
        Resource::Asset
        | Resource::Attachment
        | Resource::Collaborator
        | Resource::Comment
        | Resource::File
        | Resource::GpgKey
        | Resource::Job
        | Resource::Key
        | Resource::Member
        | Resource::Package
        | Resource::PushMirror
        | Resource::Ref
        | Resource::Review
        | Resource::ReviewComment
        | Resource::Runner
        | Resource::Secret
        | Resource::Token
        | Resource::Topic
        | Resource::TrackedTime
        | Resource::Variable
        | Resource::Webhook
        | Resource::WikiPage
        | Resource::Workflow
        | Resource::Other(_) => {
            return match slug {
                Some(s) => here(ctx, None, &format!("api repos/{s}"), None),
                None => "fjo auth status".to_owned(),
            };
        }
    };
    here(ctx, None, words, slug)
}

/// The per-variant facts and remedy. Exhaustive over [`ErrorKind`] on purpose — see the test.
fn advise(kind: &ErrorKind, ctx: &RequestCtx) -> Advice {
    use ErrorKind::*;
    let a = Advice::new();
    match kind {
        // ------------------------------------------------------------------- transport
        Dns { host } => a
            .fact("host", host)
            .todo(Line::text("check the hostname and your DNS connection."))
            .todo(Line::text("1. check the hostname and port"))
            .todo(Line::step(2, "fjo auth status").and_text("  (configured hosts)"))
            .todo(
                Line::text(
                    "3. if the instance is only reachable on a private network, connect to it \
                     first",
                )
                .hang(3),
            ),

        Connect { host, port, cause, scheme } => {
            let a = a
                .fact("host", host)
                .fact("port", if *port == 0 { String::new() } else { port.to_string() })
                .fact("cause", cause);
            let with_port =
                if *port == 0 { host.clone() } else { format!("{host}:{port}") };
            a.todo(Line::text(
                "the hostname resolved, but the connection failed.",
            ))
            // Both commands repeat the scheme the request used rather than asserting
            // https. Asserting it was wrong twice over for a plain-HTTP instance: the curl
            // went to a URL the server does not serve, and the login suggestion dropped the
            // scheme entirely — and a bare host makes `scheme_for` guess https for anything
            // non-loopback, so taking the advice moved the reader from this failure into the
            // plaintext one.
            // Step 1 curls the address fjo actually used, port and all, rather than a
            // guessed default. It answers the question the reader has — "is it really
            // refused, or is this fjo?" — with an independent tool, and a definitive
            // answer about the right address beats a hint about a different one.
            .todo(Line::text("1. test the same address with curl:").hang(3))
            .todo(Line::text("   ").and_cmd(format!(
                "curl -sS -o /dev/null -w '%{{http_code}}\\n' {}",
                crate::dry_run::shell_word(&format!("{}/api/v1/version", moved_root(ctx, scheme, host, &with_port)))
            )))
            .todo(
                Line::text("2. if the port is wrong, log in with the correct port (example: 3000):")
                    .hang(3),
            )
            .todo(
                Line::text("   ")
                    .and_cmd(login_at(&moved_root(ctx, scheme, host, &format!("{host}:3000")))),
            )
            .todo(Line::note("check whether a firewall or VPN is blocking the connection."))
        }

        TlsElsewhere { host, cause, problem } => {
            let a = a.fact("host", host).fact("cause", cause).todo(Line::text(
                "fjo reaches a host other than the instance with the system's CAs alone and no \
                 client certificate: the instance's ca_file and client_cert stay with the instance.",
            ));
            let a = match problem {
                TlsProblem::UntrustedIssuer => a.todo(Line::text(
                    "add the CA that signed its certificate to the system trust store, then retry",
                )),
                TlsProblem::ClientCertificate => a.todo(Line::text(
                    "it asks for a client certificate; ask its administrator to serve this \
                     content without one",
                )),
                TlsProblem::Certificate | TlsProblem::Plaintext | TlsProblem::Handshake => a,
            };
            a.todo(Line::text("inspect what it serves: ").and_cmd(s_client_command(host)))
        }
        Tls { host, cause, problem } => {
            let a = a.fact("host", host).fact("cause", cause);
            match problem {
                TlsProblem::UntrustedIssuer => a
                    .todo(Line::text(
                        "this machine does not trust the server's certificate authority (CA).",
                    ))
                    .todo(Line::text(
                        "1. add the CA certificate to the system trust store, then retry",
                    ))
                    .todo(reach_with(
                        ctx,
                        host,
                        "2. or trust it for this instance only: ",
                        InstanceKey::CaFile,
                    ))
                    .todo(Line::note(
                        "use a trusted CA certificate. Disabling verification leaves the connection unverified.",
                    )),
                TlsProblem::Certificate => a
                    .todo(Line::text(
                        "check for an expired certificate or a hostname mismatch.",
                    ))
                    .todo(Line::text("1. inspect the server certificate:").hang(3))
                    .todo(Line::text("   ").and_cmd(s_client_command(host)))
                    .todo(
                        Line::text(
                            "2. ask the server administrator to renew or correct the certificate",
                        )
                        .hang(3),
                    ),
                TlsProblem::ClientCertificate => a
                    .todo(Line::text(
                        "the server asks for a client certificate (mutual TLS), and was sent none it accepts.",
                    ))
                    .todo(
                        Line::text("1. see which CAs the server accepts client certificates from:")
                            .hang(3),
                    )
                    .todo(Line::text("   ").and_cmd(client_ca_command(host)))
                    .todo(reach_with(
                        ctx,
                        host,
                        "2. have fjo present one: ",
                        InstanceKey::ClientCert,
                    ))
                    .todo(Line::note(if ctx.logging_in {
                        "if the key is not in the same file, name the one it is in with --client-key, unencrypted."
                    } else {
                        "if the key is not in the same file, set client_key to the one it is in, unencrypted."
                    })),
                // The port answered — it just answered in HTTP. Telling the reader to check the
                // port here would send them to change the one thing that is already correct.
                TlsProblem::Plaintext => a
                    .todo(Line::text("the server replied with HTTP, but fjo used HTTPS."))
                    .todo(Line::text("1. use an explicit HTTP address:").hang(3))
                    .todo(Line::text("   ").and_cmd(login_at(&moved_root(ctx, "http", host, host))))
                    .todo(Line::text("2. check the server response:").hang(3))
                    .todo(Line::text("   ").and_cmd(format!(
                        "curl -sS -o /dev/null -w '%{{http_code}}\\n' {}",
                        crate::dry_run::shell_word(&format!("{}/api/v1/version", moved_root(ctx, "http", host, host)))
                    )))
                    .todo(Line::note(
                        "non-loopback hosts default to HTTPS. Use http:// only if the server requires it.",
                    )),
                TlsProblem::Handshake => a
                    .todo(Line::text(
                        "fjo and the server could not agree on a TLS handshake (protocol version or cipher).",
                    ))
                    .todo(Line::text("1. see what the server offers:").hang(3))
                    .todo(Line::text("   ").and_cmd(s_client_command(host)))
                    .todo(
                        Line::text(
                            "2. ask the server administrator to enable TLS 1.2 or 1.3",
                        )
                        .hang(3),
                    ),
            }
        }

        Timeout { host, after, phase, stalled } => a
            .fact("host", host)
            .fact(
                "phase",
                match phase {
                    Phase::Connect => "opening the connection",
                    Phase::Send => "sending the request",
                    Phase::Headers => "waiting for a response",
                    Phase::Body => "reading the response body",
                },
            )
            .fact(
                "waited",
                match (after.is_zero(), stalled) {
                    (true, _) => String::new(),
                    (false, false) => format!("{after:.1?}"),
                    (false, true) => {
                        format!("{}, the http_timeout set for it", HttpTimeout::after(*after))
                    }
                },
            )
            .todo(Line::text("the request timed out during the phase shown above."))
            .todo(Line::step(1, is_up(ctx, Some(host))).and_text("  (check server availability)"))
            .todo(
                Line::text(
                    "2. check the server status before retrying a long-running operation",
                )
                .hang(3),
            )
            .todos(stalled.then(|| {
                let longer = HttpTimeout::after(after.saturating_mul(2)).to_string();
                let set = here_command(ctx, Some(host), "config set", None)
                    .operand("http_timeout")
                    .operand(&longer);
                Line::step(3, set).and_text("  (if the server only needs longer)")
            }))
            // What is known about the request decides whether a retry can repeat a write, so each
            // phase says exactly that and nothing more.
            .todos((!ctx.says_arrival || *phase == Phase::Connect).then(|| Line::note(match phase {
                Phase::Connect => "the connection never opened, so nothing was sent. Retrying is safe.",
                Phase::Send => "part of the request was sent. Check the result before retrying a write.",
                Phase::Headers => "the request was sent, so a write may have completed. Read-only requests are safe to retry.",
                Phase::Body => "the response had started. Check the result before retrying a write.",
            }))),

        BodyCut { host, cause } => a
            .fact("host", host)
            .fact("cause", cause)
            // For a `POST`, a note of its own says what to check ([`advised`]).
            .todo(Line::text(match ctx.says_arrival || ctx.method.as_deref() == Some("POST") {
                true => "the answer is incomplete.",
                false => "the answer is incomplete. A request that only reads can be repeated. \
                          Check the result before retrying a write.",
            }))
            .todo(
                Line::step(1, is_up(ctx, Some(host)))
                    .and_text("  (check server availability)"),
            )
            .todo(
                Line::text(
                    "2. if a large file always stops partway, a proxy in front of the server may \
                     limit how long or how large an answer can be",
                )
                .hang(3),
            ),

        Proxy { proxy, cause } => a
            .fact("proxy", proxy)
            .fact("cause", cause)
            .todo(Line::text("check the proxy settings and access requirements."))
            .todo(Line::step(1, "env | grep -i proxy").and_text("  (proxy settings)"))
            .todo(
                Line::text("2. exclude this host from the proxy: ")
                    .and_cmd(format!(
                        "NO_PROXY={} fjo auth status",
                        crate::dry_run::shell_word(ctx.host.as_deref().unwrap_or("git.example.org"))
                    ))
                    .hang(3),
            ),

        // -------------------------------------------------------------- config and auth
        NoHostConfigured => a
            .todo(Line::text("log in to your Forgejo server:"))
            .todo(Line::step(1, "fjo auth login --host git.example.org"))
            .todo(Line::note(
                "use the server address without /api/v1.",
            )),

        UnknownHost { given, known } => a
            .fact("asked for", given)
            .fact("configured", if known.is_empty() { "(none)".to_owned() } else { known.join(", ") })
            .todo(Line::step(1, login_at(given)).and_text("  (add it)"))
            .todo(Line::step(2, "fjo auth status").and_text("  (list configured hosts)"))
            .todo(
                Line::text("3. ").and_again("or run the command again with ")
                    .and_cmd(format!("--host {}", host_word(given)))
                    .and_text(" and a token in FJO_TOKEN or FORGEJO_TOKEN"),
            )
            .todo(Line::text("   (used there just this once, and not saved)"))
            .todo(Line::note(
                "git.example.org and www.git.example.org are separate hosts. A host named only by \
                 -R or a pasted URL is never sent the token in the environment.",
            )),

        UnknownLogin { host, login, var, known } => a
            .fact("logins", if known.is_empty() { "none".to_owned() } else { known.join(", ") })
            .todos(var.map(|var| {
                Line::text(format!(
                    "use another login with --login, or the active one: clear ${var} in your shell"
                ))
            }))
            .todo(Line::text(format!("{} as {login}:", if var.is_some() { "or log in" } else { "log in" })))
            .todo(Line::step(1, sign_in(ctx, host).with_login(login)))
            .todo(Line::note("or pick one of the logins above with --login.")),

        NotAuthenticated { host } => a
            .fact("host", host)
            .todo(Line::text("this endpoint requires authentication."))
            .todo(
                Line::text("1. create a token at ")
                    .and_url(settings_hint(ctx))
                    .hang(3),
            )
            .todo(Line::step(2, sign_in(ctx, host)))
            .todo(Line::note(
                "in CI, set FJO_TOKEN or FORGEJO_TOKEN instead of logging in.",
            )),

        JobTokenElsewhere { host, instance } => a
            .fact("asked for", host)
            .fact("the job runs on", instance.as_deref().unwrap_or("(FORGEJO_SERVER_URL is not set)"))
            .todo(Line::text(
                "the runner made the token in FORGEJO_TOKEN for this job, and fjo sends it to the \
                 job's own instance only. For another one:",
            ))
            .todo(Line::step(1, format!("create a token on {host} and save it as a secret")))
            .todo(Line::step(2, "set FJO_TOKEN to that secret in the step's env"))
            .todo(Line::note("a GITHUB_TOKEN equal to FORGEJO_TOKEN is how fjo knows it is the job's.")),

        // ------------------------------------------------------------------ web session
        //
        // Deliberately not folded into NotAuthenticated. That error's whole remedy is a token,
        // and a token cannot reach these routes at all — Forgejo answers one with the same 303
        // to /user/login that it gives an anonymous request. Sending someone to create a token
        // would be sending them to do work that cannot possibly help.
        WebSessionMissing { host } => a
            .fact("host", host)
            .todo(Line::text(
                "this is a web-only route, which needs a signed-in session rather than a token.",
            ))
            .todo(Line::step(1, sign_in(ctx, host).flag("--with-password")))
            .todo(Line::note(
                "in CI, set FJO_WEB_SESSION to a session document instead of logging in.",
            )),

        WebSessionExpired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "the sign-in that renews it has lapsed, been revoked, or followed a password \
                 change.",
            ))
            .todo(Line::step(1, sign_in(ctx, host).flag("--with-password")))
            .todo(Line::note(
                "web sessions are renewed automatically; this means the remember token itself \
                 is gone.",
            )),

        WebRefused { path, status, answer } => {
            let a = a.fact("path", path).fact("status", status.to_string());
            let nothing = if reads(ctx) { "nothing was read." } else { "nothing was changed." };
            match answer {
                WebAnswer::Moved { from, to, by_url: true } => a
                    .todo(Line::text(format!("{nothing} Name it by its new name:")))
                    .todo(
                        Line::text(format!(
                            "1. repeat the command with {to} in place of {from} in the URL"
                        ))
                        .hang(3),
                    )
                    .todo(
                        Line::step(2, api_words(ctx, &format!("repos/{to}"), None))
                            .and_text("  (is it the one you mean?)"),
                    ),
                WebAnswer::Moved { to, by_url: false, .. } => {
                    let flag = if to.contains('/') { "-R" } else { "--owner" };
                    a.todo(Line::text(format!("{nothing} Name it by its new name:")))
                        .todo(Line::text("1. repeat the command with ").and_cmd(format!(
                            "{flag} {}",
                            crate::dry_run::shell_word(to)
                        )))
                        .todo(Line::note(
                            "a checkout whose remote has the old name can be pointed at the new \
                             one with git remote set-url.",
                        ))
                }
                WebAnswer::Redirected { account: false, .. } => a
                    .todo(Line::text(format!(
                        "{nothing} The server has another page for this than fjo expects."
                    )))
                    .todo(
                        Line::text("1. see what the page says in a browser: ")
                            .and_url(format!("{}/{path}", web_base(ctx, None)))
                            .hang(3),
                    )
                    .todo(
                        Line::step(2, here(ctx, None, "auth status", None))
                            .and_text("  (which account is it?)"),
                    ),
                WebAnswer::Redirected { account: true, .. } => a
                    .todo(Line::text(format!(
                        "{nothing} The server wants something done in the browser first, such as \
                         a new password or two-factor authentication."
                    )))
                    .todo(Line::text("1. sign in to the web interface and do what it asks"))
                    .todo(Line::step(2, here(ctx, None, "auth login --with-password", None)))
                    .todo(Line::text("3. repeat the command")),
                WebAnswer::Said(_) | WebAnswer::Silent if *status >= 500 => a
                    .todo(Line::text(
                        "the server failed. Whether anything was changed is not known.",
                    ))
                    .todo(
                        Line::step(1, is_up(ctx, None))
                            .and_text("  (is the instance up?)"),
                    )
                    .todo(
                        Line::text(
                            "2. if it persists, ask the server administrator to check the logs",
                        )
                        .hang(3),
                    ),
                WebAnswer::Said(_) | WebAnswer::Silent => a
                    .todo(Line::text(
                        "check that it exists, that its feature is turned on in the repository, \
                         and that the account of the web session may do this.",
                    ))
                    .todo(
                        Line::step(1, here(ctx, None, "auth status", None))
                            .and_text("  (which account is it?)"),
                    ),
            }
        }

        WebLoginFailed { host, reason } => {
            let a = a.fact("host", host);
            // The server's own words when it gave any, because Forgejo distinguishes a wrong
            // password from a disabled account from a login source that forbids passwords, and
            // re-deriving that here would be guessing at which one happened.
            let a = match reason {
                Some(r) => a.fact("server said", r),
                None => a,
            };
            a.todo(Line::text("check the username and password, then try again."))
                .todo(Line::step(1, sign_in(ctx, host).flag("--with-password")))
                .todo(Line::note(
                    "a token is not a password here; this route wants the one you type into the \
                     web UI.",
                ))
        }

        WebAuthnRequired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "WebAuthn cannot be completed without a browser, so this account cannot sign in \
                 from the command line. Enrol TOTP alongside it, then:",
            ))
            .todo(Line::step(1, sign_in(ctx, host).flag("--with-password").flag("--otp 123456")))
            .todo(Line::note(
                "or use a dedicated account for automation, with TOTP or no second factor.",
            ))
            .todo(Line::note(format!(
                "both are configured at {}/user/settings/security",
                web_base(ctx, Some(host))
            ))),

        // The same 401, from the same place, with two different remedies. Which one depends on
        // what was actually presented, which is why `RequestCtx` carries the credential kind.
        // Sending someone whose OAuth session lapsed to the token settings page is sending them
        // to the wrong screen, and they will do what it says before discovering that.
        TokenRejected { host, login, settings_url } => {
            let a = a.fact("host", host).fact("login", login.as_deref().unwrap_or_default());
            match ctx.credential_kind {
                Some(CredentialKind::Oauth2) => a
                    .todo(Line::text(
                        "your OAuth session has expired or been revoked.",
                    ))
                    .todo(Line::step(1, sign_in(ctx, host).flag("--web")))
                    .todo(Line::step(2, sign_in(ctx, host)))
                    .todo(Line::note(
                        "OAuth sessions lapse after about 30 days; a token made in the web UI does not.",
                    )),
                _ => a
                    .todo(Line::text(
                        "the token may be expired, revoked, or from another server.",
                    ))
                    .todo(
                        Line::text("1. create a new token at ")
                            .and_url(settings_url.clone())
                            .hang(3),
                    )
                    .todo(Line::step(2, sign_in(ctx, host)))
                    .todo(Line::note(
                        "replacing a token requires creating a new one.",
                    )),
            }
        }

        OauthNotSupported { host, tried } => a
            .fact("host", host)
            .fact("tried", tried.join(", "))
            .todo(Line::text(
                "this instance answered nothing at its OAuth2 endpoints.",
            ))
            .todo(Line::step(1, sign_in(ctx, host)))
            .todo(Line::step(2, is_up(ctx, Some(host))))
            .todo(Line::note(
                "an administrator can switch the built-in OAuth applications off with [oauth2] DEFAULT_APPLICATIONS.",
            )),

        OauthAuthorizationDenied { host, error, description } => a
            .fact("reason", oauth_reason(error, description))
            .fact("code", error)
            .todo(Line::text("the browser came back without authorizing fjo."))
            .todo(Line::step(1, sign_in(ctx, host).flag("--web")))
            .todo(Line::step(2, sign_in(ctx, host)))
            .todo(Line::note(
                "access_denied usually means the Authorize button was not clicked.",
            )),

        OauthStateMismatch { host } => a
            .fact("host", host)
            .todo(Line::text(
                "the reply did not carry the value fjo sent, so no code was exchanged.",
            ))
            .todo(Line::step(1, sign_in(ctx, host).flag("--web")))
            .todo(Line::note(
                "this can mean two logins were running at once; run one at a time.",
            )),

        OauthCallbackUnavailable { host, port, reason } => {
            let a = match reason {
                CallbackFailure::Timeout(_) => a
                    .fact(
                        "listening on",
                        port.map_or_else(
                            || "127.0.0.1".to_owned(),
                            |p| format!("http://127.0.0.1:{p}"),
                        ),
                    )
                    .todo(Line::text("the browser never reached fjo.")),
                CallbackFailure::Bind(cause) => {
                    a.fact("cause", cause).todo(Line::text(
                        "fjo could not open a socket on 127.0.0.1 to receive the reply.",
                    ))
                }
            };
            a.todo(Line::step(
                1,
                sign_in(ctx, host).flag("--web").flag("--no-browser"),
            ))
            .todo(Line::step(2, sign_in(ctx, host).flag("--with-token")))
            .todo(Line::note(
                "over SSH, forward the port with ssh -L, or use --no-browser and paste the reply back.",
            ))
        }

        OauthTokenExchangeFailed { host, error, description } => a
            .fact("reason", oauth_reason(error, description))
            .fact("code", error)
            .todo(Line::text("the authorization code was refused."))
            .todo(Line::step(1, sign_in(ctx, host).flag("--web")))
            .todo(Line::step(2, sign_in(ctx, host)))
            .todo(Line::note(
                "if this instance registers its own application, pass its --client-id.",
            )),

        OauthRefreshFailed { host, login, reason } => a
            .fact("login", login)
            .fact(
                "reason",
                reason.clone().unwrap_or_else(|| "the refresh token was not accepted".to_owned()),
            )
            .todo(Line::text(
                "OAuth sessions last about 30 days and cannot be renewed once they lapse.",
            ))
            .todo(Line::step(1, sign_in(ctx, host).flag("--web")))
            .todo(Line::step(2, sign_in(ctx, host)))
            .todo(Line::note(
                "a token created in the web UI never expires, which is what CI should use.",
            )),

        OauthEntropyUnavailable { cause } => a
            .fact("cause", cause)
            .todo(Line::text(
                "a browser login needs unguessable values, and the OS random source refused.",
            ))
            .todo(Line::step(1, here_command(ctx, None, "auth login", None).flag("--with-token")))
            .todo(Line::note(
                "this usually means a restricted sandbox or a seccomp filter blocking getrandom.",
            )),

        // Reproduces the worked example in the plan, because the wording is the design.
        InsufficientScope { host, needed, have, settings_url } => a
            .fact("needs", scopes_or_unknown(needed))
            .fact(
                "token has",
                match have {
                    Some(h) if !h.is_empty() => join_scopes(h),
                    // Honest beats guessing: Forgejo genuinely does not report a token's scopes.
                    _ => "unknown (Forgejo does not report a token's scopes)".to_owned(),
                },
            )
            .todo(Line::text(
                "create a token with the required scopes; existing token scopes cannot be changed.",
            ))
            .todo(
                Line::text(format!(
                    "1. create a token with {} at",
                    scopes_or_unknown(needed)
                ))
                .hang(3),
            )
            .todo(Line::text("   ").and_url(settings_url.clone()))
            .todo(Line::step(2, sign_in(ctx, host)))
            .todo(Line::note(
                "Forgejo scopes use read:<area> and write:<area>.",
            )),

        // A newer Forgejo asks it of other routes too (adding an SSH key), which fjo has no
        // password for.
        PasswordRequired { host } if ctx.path.as_deref().is_some_and(|p| !p.contains("/tokens")) => {
            a.fact("host", host).todo(Line::text(
                "your login is fine. Forgejo takes only the account's password for this, and fjo \
                 has a token: make the change in the account's settings on the web.",
            ))
            .todo(Line::text("address: ").and_url(format!("{}/user/settings", web_base(ctx, Some(host)))))
            .todo(Line::text("account: ").and_cmd(here(ctx, Some(host), "auth status", None)))
        }

        PasswordRequired { host } => a.fact("host", host).todo(Line::text(
            "your login is fine. Forgejo takes only the account's password for access tokens; \
             the user token commands ask for it:",
        ))
        .todo(Line::step(1, "fjo user token --help")),

        BasicAuthRefused { host, reason, server_message } => {
            let a = a
                .fact("host", host)
                .fact("server says", server_message.as_deref().unwrap_or_default());
            let (first, a) = match reason {
                BasicRefusal::InvalidOtp => {
                    return a.todo(Line::text(
                        "a code lasts 30 seconds: run it again with the current one in --otp.",
                    ));
                }
                BasicRefusal::NotAccepted => (
                    2,
                    a.todo(Line::text(
                        "1. check the login (or the account's email address) and the password",
                    ).hang(3)),
                ),
                BasicRefusal::SecurityKeyEnrolled | BasicRefusal::Disabled => {
                    (1, a.todo(Line::text("log in another way:")))
                }
            };
            a.todo(
                Line::step(first, sign_in(ctx, host).flag("--web")).and_text("  (in your browser)"),
            )
            .todo(
                Line::text(format!("{}. or create a token at ", first + 1))
                    .and_url(settings_hint(ctx))
                    .hang(3),
            )
        }

        SignatureNotAccepted { host, login } => a
            .fact("host", host)
            .fact("login", login.as_deref().unwrap_or_default())
            .todo(Line::text(
                "the key is not on an account there, this machine's clock is more than a few \
                 seconds off, or a proxy in front of the server changes the Host header or the path.",
            ))
            .todo(
                Line::text("1. check that the public key is listed at ")
                    .and_url(format!("{}/user/settings/keys", web_base(ctx, Some(host))))
                    .hang(3),
            )
            .todo(
                Line::step(2, sign_in(ctx, host).flag("--with-token"))
                    .and_text("  (use a token instead)"),
            ),

        SshSigning { host, key, failure } => {
            let a = a.fact("host", host).fact("key", key);
            let key_login = |key: &str| sign_in(ctx, host).flag_value("--ssh-agent-key", key);
            let file_login = || sign_in(ctx, host).flag("--ssh-key ~/.ssh/id_ed25519");
            let add = format!("ssh-add {}", crate::dry_run::shell_word(key));
            match failure {
                SignFailure::AgentUnavailable => a
                    .todo(Line::text("start ssh-agent and add the key, then retry:"))
                    .todo(Line::step(1, "eval \"$(ssh-agent)\""))
                    .todo(Line::step(2, "ssh-add")),
                SignFailure::AgentUnsupported => a
                    .todo(Line::text("sign with an ed25519 key file instead:"))
                    .todo(Line::step(1, file_login())),
                SignFailure::AgentRefused => a
                    .todo(Line::text("check that the agent is unlocked and still holds the key:"))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::AgentNoAnswer => a
                    .todo(Line::text(
                        "a key added with ssh-add -c waits for you to confirm each signature; \
                         confirm it when asked, or check the agent answers at all:",
                    ))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::AgentTooSlow => a
                    .todo(Line::text(
                        "a signature is good for a few seconds. A key added with ssh-add -c waits \
                         for you to confirm each one; confirm it at once, or add the key without -c:",
                    ))
                    .todo(Line::step(1, "ssh-add -l")),
                SignFailure::AgentNoRsaSha512 => a
                    .todo(Line::text(
                        "the agent cannot sign RSA with SHA-512; upgrade it (OpenSSH 7.2 or later), or use an ed25519 key:",
                    ))
                    .todo(Line::step(1, file_login())),
                SignFailure::KeyNotInAgent => a
                    .todo(Line::text("add the key to the agent, or log in with one it holds:"))
                    .todo(Line::step(1, "ssh-add -l").and_text("  (the keys it holds)"))
                    .todo(Line::step(2, "ssh-add FILE")),
                SignFailure::AgentKeyAmbiguous(ids) => {
                    let mut a = a;
                    for (i, id) in ids.iter().enumerate() {
                        a = if i == 0 { a.fact("agent keys", id) } else { a.cont(id.clone()) };
                    }
                    let first = ids.first().map_or("SHA256:", String::as_str);
                    a.todo(Line::text("name the key to sign with, for example:"))
                        .todo(Line::step(1, key_login(first)))
                }
                SignFailure::EncryptedKeyNoPrompt | SignFailure::RsaFile => a
                    .todo(Line::text("let ssh-agent hold the key, and sign through it:"))
                    .todo(Line::step(1, add))
                    .todo(Line::step(2, sign_in(ctx, host).flag("--ssh-agent-key"))),
                SignFailure::UnsupportedKeyType(_) => a.todo(Line::text(
                    "Forgejo verifies only ed25519 and RSA signatures; log in with an ed25519 key, \
                     or with an RSA key through ssh-agent.",
                )),
                SignFailure::Unreadable(reason) => a
                    .fact("reason", reason)
                    .todo(Line::text("check the file, or log in again with another key:"))
                    .todo(Line::step(1, file_login())),
            }
        }

        SignatureClock { host, .. } => {
            let write = ctx.method.as_deref().is_some_and(|m| !matches!(m, "GET" | "HEAD"));
            let a = a
                .fact("host", host)
                .todo(Line::text(
                    "Forgejo takes a request signed with an SSH key for about twenty seconds, and \
                     answers any other as if there were no login, so its answer was not used. \
                     Set the clock that is wrong, this machine's or the server's, then retry:",
                ))
                .todo(Line::step(1, "date -u").and_text("  (what this machine thinks)"))
                .todo(Line::step(2, here(ctx, Some(host), "auth status", None)))
                .todo(
                    Line::step(3, sign_in(ctx, host).flag("--with-token"))
                        .and_text("  (a token does not depend on the clock)"),
                );
            if write {
                a.todo(Line::note(
                    "the server may have carried this request out, or refused it as nobody's. \
                     Check before you repeat it.",
                ))
            } else {
                a
            }
        }

        TwoFactorRequired { host } => a
            .fact("host", host)
            .todo(Line::text(
                "password authentication requires a two-factor code for this account.",
            ))
            .todo(
                Line::text("1. ").and_again("run the command again with ")
                    .and_cmd("--otp 123456")
                    .and_text("  (the current code)"),
            )
            .todo(Line::step(2, sign_in(ctx, host)).and_text("  (store a token instead)"))
            .todo(Line::note("API tokens do not require a two-factor code.")),

        ConfigNotSaved { why: NotSaved::Locked { by, .. }, .. } => {
            let a = a.todo(Line::text(
                "nothing was saved. Find the other one, stop it if it hangs, and run this again:",
            ));
            match by {
                Some(pid) => a.todo(Line::step(1, format!("ps -p {pid}"))),
                None => a.todo(Line::step(1, "ps -C fjo")),
            }
        }

        ConfigNotSaved { path, why: NotSaved::Managed { .. } } => a
            .todo(Line::text(
                "nothing was saved, and the link was left as it is. Something else writes this \
                 file (a secrets or dotfiles manager): make the change there.",
            ))
            .todo(Line::step(
                1,
                format!("ls -lL {}", crate::dry_run::shell_word(&path.display().to_string())),
            ).and_text("  (who may write it)")),

        KeyringUnavailable { cause } => a
            .fact(
                "cause",
                match cause {
                    KeyringCause::NoBackend => {
                        "no credential backend answered (on Linux, usually no D-Bus session)".to_owned()
                    }
                    KeyringCause::Locked => "the keyring is locked".to_owned(),
                    KeyringCause::Denied => "access was denied".to_owned(),
                    KeyringCause::Timeout => "the keyring did not answer in time".to_owned(),
                    KeyringCause::Other(m) => m.clone(),
                },
            )
            .todo(Line::text(
                "unlock or enable the keyring, or use one of these alternatives:",
            ))
            .todo(
                Line::step(1, here_command(ctx, None, "auth login", None).flag("--insecure-storage"))
                    .and_text("  (a 0600 file)")
                    .hang(3),
            )
            .todo(Line::text("2. set FJO_TOKEN to the token in the environment, and save nothing"))
            .todo(Line::note(
                "set FJO_CREDENTIAL_STORE to env, file, or keyring to select a storage backend.",
            )),

        CredFilePermissions { path, mode } => a
            .fact("file", path.display().to_string())
            .fact("mode", format!("{mode:04o}"))
            .todo(Line::text("restrict the token file to your account:"))
            .todo(Line::step(1, format!(
                "chmod 600 {}",
                crate::dry_run::shell_word(&path.display().to_string())
            )))
            .todo(Line::note("fjo will not read the file until its permissions are restricted.")),

        // The headline says what is wrong; the remedy is specific to it, never the generic
        // `fjo --help`, which clears no warning.
        Warning { fix: WarningFix::RemoveCredentials { masked, host, path }, .. } => a
            .todo(
                Line::text(format!("remove the credentials from `{masked}` in "))
                    .and_literal(path.display().to_string()),
            )
            .todo(
                Line::text("a token belongs in ")
                    .and_cmd(login_at(host)),
            ),
        Warning {
            fix: WarningFix::RemoveCredentialsOrEntry { masked, path, logout }, ..
        } => {
            let a = a.todo(
                Line::text(format!("remove the credentials from `{masked}` in "))
                    .and_literal(path.display().to_string()),
            );
            logout.iter().enumerate().fold(a, |a, (i, command)| {
                let lead = if i == 0 { "or remove the entry with " } else { "and " };
                a.todo(Line::text(lead).and_cmd(command.clone()))
            })
        }
        Warning { fix: WarningFix::LogOut(commands), .. } => {
            commands.iter().enumerate().fold(a, |a, (i, command)| {
                let lead = if i == 0 { "rename or remove the entry with " } else { "and " };
                a.todo(Line::text(lead).and_cmd(command.clone()))
            })
        }
        // Stdin is read once: importing `-` again reads nothing, so the input goes to a file.
        Warning { fix: WarningFix::ReplaceAlias { file }, .. } if file == "-" => a
            .todo(Line::text(
                "stdin is read once: save the same input to a file, then replace it with",
            ))
            .todo(Line::text("").and_cmd("fjo alias import --clobber aliases.toml")),
        Warning { fix: WarningFix::ReplaceAlias { file }, .. } => a.todo(
            Line::text("replace it with ")
                .and_cmd(command_with("alias import --clobber", &[file], None, None)),
        ),
        Warning { fix: WarningFix::RenameAlias { name, to, expansion }, .. } => a
            .todo(Line::text("save it under another name, then remove this one:"))
            .todo(Line::step(1, command_with("alias set", &[to, expansion], None, None)))
            .todo(Line::step(2, command_with("alias delete", &[name], None, None))),
        Warning { fix: WarningFix::CorrectAlias { name, file }, .. } => {
            // `-` is stdin, which `alias import` takes as its operand, not a flag to put `--`
            // ahead of. What was read from it is gone, so it has to be piped in again.
            a.todo(if file == "-" {
                Line::text(format!("correct {name}, then pipe the aliases to "))
                    .and_cmd(command("alias import -", None, None))
            } else {
                Line::text(format!("correct {name} in "))
                    .and_literal(file.clone())
                    .and_text(", then ")
                    .and_cmd(command_with("alias import", &[file], None, None).to_string())
            })
        }
        Warning { fix: WarningFix::LogInAs { asked, host, with }, .. } => {
            let login = Command::new("auth login").with_host(host);
            match with {
                Proof::Token => a
                    .todo(Line::text(format!(
                        "to save a token as {asked}, log in with one {asked} created:"
                    )))
                    .todo(Line::text("").and_cmd(login)),
                Proof::SshKey => a
                    .todo(Line::text(format!("to log in as {asked}, sign with a key on {asked}'s account:")))
                    .todo(Line::text("").and_cmd(login.flag("--ssh-key FILE"))),
            }
        }
        Warning { fix: WarningFix::Unset(vars), .. } => a.todo(
            Line::text(format!("clear {} in the shell that set it", vars.join(" and "))),
        ),
        Warning { fix: WarningFix::SetOneOf { var, values }, .. } => a.todo(
            Line::text(format!("set it to one of the values fjo reads ({}): ", values.join(", ")))
                .and_cmd(format!("export {var}=VALUE")),
        ),
        Warning { fix: WarningFix::UpgradeOrDelete { path }, .. } => a
            .todo(Line::text("a newer fjo applies them: ").and_cmd("fjo upgrade"))
            .todo(Line::text("or delete them from ").and_literal(path.display().to_string())),
        Warning { fix: WarningFix::SetForHost { section, commands, path }, .. } => {
            let a = commands.iter().enumerate().fold(a, |a, (i, command)| {
                let lead = if i == 0 { "to apply them, run " } else { "and " };
                a.todo(Line::text(lead).and_cmd(command.clone()))
            });
            a.todo(
                Line::text(format!("then delete the section `{section}` from "))
                    .and_literal(path.display().to_string()),
            )
        }
        Warning { fix: WarningFix::SetAgain { key, host }, .. } => {
            let set = Line::text("set it again, if you want it: ")
                .and_cmd(command(&format!("config set {key} VALUE"), Some(host), None));
            a.todo(set).todo(Line::text("or remove it: ").and_cmd(command(
                &format!("config unset {key}"),
                Some(host),
                None,
            )))
        }
        Warning { fix: WarningFix::SetPref { edit: Some(path), .. }, .. } => a.todo(
            Line::text("correct it in, or delete it from, ")
                .and_literal(path.display().to_string()),
        ),
        Warning { fix: WarningFix::SetPref { key, host, edit: None }, .. } => a
            .todo(Line::text("set it again: ").and_cmd(command(
                &format!("config set {key} VALUE"),
                host.as_deref(),
                None,
            )))
            .todo(Line::text("or remove it: ").and_cmd(command(
                &format!("config unset {key}"),
                host.as_deref(),
                None,
            ))),
        Warning { fix: WarningFix::SetCertFirst { host }, .. } => a
            .todo(Line::text("set the certificate first, then its key, if you want them:"))
            .todo(Line::step(1, command("config set client_cert FILE", Some(host), None)))
            .todo(Line::step(2, command("config set client_key FILE", Some(host), None))),
        // `unset headers` would take the working ones too.
        Warning { fix: WarningFix::RemoveHeader { header, host, again }, .. } => a
            .todos(again.then(|| {
                let set = command_with(
                    "config set headers",
                    &[&format!("{header}: VALUE")],
                    Some(host),
                    None,
                );
                Line::text("set it again, if you want it: ").and_cmd(set.to_string())
            }))
            .todo(
                Line::text(if *again { "or remove it: " } else { "it cannot be configured. Remove it: " })
                    .and_cmd(drop_header(header, host)),
            ),
        Warning { fix: WarningFix::SetOrDropHeader { var, header, host }, .. } => a
            .todo(Line::text(format!("export {var} before running fjo, or stop sending the header:")))
            .todo(Line::text("").and_cmd(drop_header(header, host))),
        InsecureRedirectRefused { from, to } => a
            .fact("from", from)
            .fact("to", to)
            .todo(Line::text(
                "the instance sent this request to another host — usually object storage or a \
                 CDN serving the file directly (Forgejo's SERVE_DIRECT). Under \
                 --insecure-skip-tls-verify that host's certificate cannot be checked, so the \
                 redirect is not followed. Add the instance's CA certificate to the system trust \
                 store and drop the flag, so every host is verified.",
            ))
            .todo(
                Line::step(1, api_words(ctx, "version", None))
                    .and_text("  (check it connects without the flag)"),
            )
            .todo(Line::note(
                "if that address is the instance itself, confirm it with whoever runs the \
                 instance before using it: this answer was not verified.",
            )),

        RedirectNotFollowed { from, to, write } => a
            .fact("from", from)
            .fact("to", to)
            .todo(Line::text(if *write {
                "fjo sends a change on only to the same place on the instance. This was a redirect, not a \
                 result, so nothing says that the change was made."
            } else {
                "an answer from another server is not the instance's, so fjo does not use it."
            }))
            .todo(Line::text(
                "if the instance has moved, log in there. If not, whoever runs it can say why it, \
                 or a proxy in front of it, sends requests to that address. What it answers \
                 without a login:",
            ))
            .todo(
                Line::text("1. ")
                    .and_cmd(format!("curl -sSI {}", crate::dry_run::shell_word(from))),
            ),

        RedirectRefused { reason: RedirectRefusal::TooMany { limit }, location } => a
            .fact("last to", location)
            .todo(Line::text(
                "the server kept redirecting. That is usually a loop between the instance and a \
                 reverse proxy in front of it: a proxy that forces https while ROOT_URL in the \
                 instance's app.ini says http, or the other way round.",
            ))
            .todo(Line::text("1. see every hop the server sends:").hang(3))
            .todo(Line::text("   ").and_cmd(format!(
                "curl -sSIL --max-redirs {limit} {}",
                crate::dry_run::shell_word(location)
            )))
            .todo(
                Line::text(
                    "2. make ROOT_URL match the address the proxy serves (the instance's \
                     administrator can), then retry",
                )
                .hang(3),
            ),

        RedirectRefused { reason: RedirectRefusal::NotHttp { scheme }, location } => a
            .fact("location", location)
            .todo(Line::text(format!(
                "the server answered with a redirect to a {scheme}: URL. fjo follows only http \
                 and https redirects: another scheme could read a local file or start another \
                 program."
            )))
            .todo(
                Line::text(format!(
                    "1. if you expected it, open the location with a program that handles \
                     {scheme}: URLs"
                ))
                .hang(3),
            )
            .todo(
                Line::step(2, is_up(ctx, None))
                    .and_text("  (check the instance answers without one)"),
            )
            .todo(Line::note(
                "the instance or a proxy in front of it sets a redirect like this; its \
                 administrator can say why.",
            )),

        RedirectRefused { reason: RedirectRefusal::SignedUpgrade { root }, .. } => a
            .todo(Line::text(
                "nothing was done: this login signs its requests with an SSH key, for the address \
                 it was made at. Log in at the new one:",
            ))
            .todo(Line::step(1, login_at(root))),

        RedirectRefused { reason: RedirectRefusal::Signed { renamed: Some(to) }, location } => a
            .fact("redirected to", location)
            .todo(Line::text(
                "nothing was done: this login signs its requests with an SSH key, and fjo signs \
                 only for the address you gave. Use the new name:",
            ))
            .todo(Line::step(1, here(ctx, None, "repo view", Some(to))))
            .todo(
                Line::text("2. in a checkout, change the remote's address with ")
                    .and_cmd("git remote set-url")
                    .hang(3),
            ),

        RedirectRefused { reason: RedirectRefusal::Signed { renamed: None }, location } => a
            .fact("redirected to", location)
            .todo(Line::text(
                "this login signs its requests with an SSH key. A server that chose what is \
                 signed could use the signature on another instance that has the same key, so fjo \
                 follows a redirect only to the same path.",
            ))
            .todo(
                Line::step(1, is_up(ctx, None))
                    .and_text("  (check the instance answers without one)"),
            )
            .todo(
                Line::text(
                    "2. if the address is the instance's own, for something renamed or moved, \
                     run the command again for the new name",
                )
                .hang(3),
            ),

        TlsVerificationDisabled { source: InsecureSource::Setting { host } } => a
            .fact("host", host.to_string())
            .fact("risk", "anything on the network path can read your token")
            .todo(Line::text("trust the instance's CA certificate instead, then turn the setting off:"))
            .todo(Line::step(1, command("config set ca_file /path/to/ca.pem", Some(host.as_str()), None)))
            .todo(Line::step(2, command("config unset insecure", Some(host.as_str()), None))),

        ConnectionSetting { host, key, header, path, reason } => {
            let a = a.fact("host", host).fact("setting", key.as_str());
            let a = match header {
                Some(h) => a.fact("header", h),
                None => a,
            };
            let a = match path {
                Some(p) => a.fact("file", p.display().to_string()),
                None => a,
            };
            let a = a.fact("reason", reason);
            match (key, header) {
                // `unset headers` would take every header with it, the working ones too.
                (InstanceKey::Headers, Some(header)) => a.todo(
                    Line::text("fix its value, or stop sending it: ")
                        .and_cmd(drop_header(header, host)),
                ),
                (InstanceKey::Headers
                | InstanceKey::CaFile
                | InstanceKey::ClientCert
                | InstanceKey::ClientKey
                | InstanceKey::Insecure
                | InstanceKey::SshHost, _) => a.todo(
                    Line::text("fix the file, or remove the setting: ")
                        .and_cmd(command(&format!("config unset {key}"), Some(host), None)),
                ),
            }
        }

        TlsVerificationDisabled { source: InsecureSource::Flag } => a
            .fact("risk", "anything on the network path can read your token")
            .fact("covers", "the instance, and a proxy with an https:// address")
            .todo(Line::text(
                "add the instance's CA certificate to your operating system's trust store, then \
                 drop --insecure-skip-tls-verify.",
            ))
            .todo(Line::step(1, is_up(ctx, None)).and_text("  (check it connects without the flag)"))
            .todo(Line::note("fjo reads the operating system's trust store.")),

        // ------------------------------------------------------------------ git context
        // Raised only where a clone itself is needed, so naming a repository does not help.
        NotAGitRepo => a
            .todo(Line::text("1. cd into a clone of the repository and run it there"))
            .todo(
                Line::step(2, here(ctx, None, "repo clone OWNER/NAME", None))
                    .and_text("  (make one first)"),
            ),

        RepoNotResolved { tried } => attempts(a, tried)
            .todo(Line::text("specify a repository or save a default for this checkout."))
            .todo(again_with(1, "-R OWNER/NAME"))
            .todo(Line::step(2, "fjo repo set-default").and_text("  (remember it for this checkout)"))
            .todo(Line::note("-R also accepts host/owner/name and a full URL.")),

        AmbiguousRemote { candidates, saved } => {
            let mut a = a;
            for (i, RemoteCandidate { remote, host, slug }) in candidates.iter().enumerate() {
                let text = format!("{remote} → {host}/{slug}");
                a = if i == 0 { a.fact("remotes", text) } else { a.cont(text) };
            }
            let a = match saved {
                Some(slug) => a
                    .fact("default", format!("{slug}, saved without its host"))
                    .todo(Line::text("say which instance the default is on.")),
                None => a.todo(Line::text("choose which remote repository to use.")),
            };
            match candidates.first() {
                // A repository without its host is looked up on the checkout's, which is the
                // question, and `repo set-default` offers what is on one host.
                Some(first) if kind.tie().is_some() => {
                    let once = format!("--host {}", crate::dry_run::shell_word(&first.host));
                    let mut save: Vec<Command> = Vec::new();
                    for c in candidates {
                        let slug = saved.as_deref().unwrap_or(&c.slug);
                        let one = Command::new("repo set-default").operand(slug).with_host(&c.host);
                        if !save.contains(&one) {
                            save.push(one);
                        }
                    }
                    let save = save.into_iter().enumerate().map(|(i, c)| Line::step(i + 2, c));
                    a.todo(again_with(1, &once).and_text("  (for one command)"))
                        .todo(Line::text("or save the choice in Git config, with one of these:"))
                        .todos(save)
                }
                _ => a
                    .todo(
                        Line::step(1, "fjo repo set-default")
                            .and_text("  (save the choice in Git config)"),
                    )
                    .todo(again_with(2, "-R OWNER/NAME").and_text("  (choose for one command)")),
            }
        }

        RemoteOnSeveralHosts(SharedName { remote, name, hosts, aliased, settle }) => {
            let a = a.fact("remote", remote).fact("host", name);
            let first = hosts.first().map_or("HOST", String::as_str);
            let a = a
                .todo(Line::text("say which one is meant:"))
                .todo(again_with(1, &format!("--host {}", crate::dry_run::shell_word(first)))
                    .and_text("  (for one command)"));
            let lead = if *aliased {
                "or take the name from one of them, with one of these:"
            } else {
                "or say for good whose SSH remotes these are, with one of these:"
            };
            a.todo(Line::text(lead))
                .todos(settle.iter().enumerate().map(|(i, cmd)| Line::step(i + 2, cmd.clone())))
        }

        RemoteHostUnknown { remote, host, ssh_alias_for: Some(configured) } => a
            .fact("remote", remote)
            .fact("host", host)
            .todo(Line::text("name the SSH alias, log in to the remote host, or select another repository."))
            .todo(
                Line::step(
                    1,
                    Command::new("config set ssh_host").operand(host).with_host(configured),
                )
                .and_text(format!("  (if {host} is an SSH alias for {configured})")),
            )
            .todo(Line::step(2, login_at(host)))
            .todo(Line::step(3, "fjo repo set-default").and_text("  (select a repository explicitly)"))
            .todo(Line::note("~/.ssh/config is not read; ssh_host names an alias for fjo.")),

        RemoteHostUnknown { remote, host, ssh_alias_for: None } => a
            .fact("remote", remote)
            .fact("host", host)
            .todo(Line::text("log in to the remote host, or select another repository."))
            .todo(Line::step(1, login_at(host)))
            .todo(Line::step(2, "fjo repo set-default").and_text("  (select a repository explicitly)"))
            .todo(Line::note(
                "an SSH alias resolves once the instance's ssh_host setting names it; see `fjo config --help`.",
            )),

        // --------------------------------------------------------------- API semantics
        // The probe was never run, so the one thing this rendering must not do is list the three
        // causes of a missing repository as though the repository had been ruled out. The
        // remedy is the check itself: `fjo api repos/{slug}` is literally the request
        // `probe_404` would have made, and running it collapses the ambiguity the same way.
        RepoNotFound { slug, host, login, probed: false, server_message } => a
            .fact("repository", format!("{slug}  (not checked)"))
            .fact("host", host)
            .fact("logged in as", login.clone().unwrap_or_else(|| "(not logged in)".to_owned()))
            .fact("server says", server_message.as_deref().unwrap_or_default())
            .todo(Line::text(
                "the repository check was disabled or failed. The repository or a referenced resource may be missing.",
            ))
            .todo(Line::step(1, here(ctx, Some(host), &format!("api repos/{slug}"), None)).and_text("  (check repository access)"))
            .todo(Line::text("2. another 404 may mean the repository is missing, private with a token").hang(3))
            .todo(Line::text("   that lacks read:repository, or on another server. Check: ").and_cmd("fjo auth status"))
            .todo(Line::text("3. if it succeeds, check the resources referenced by the request:").hang(3))
            .todo(Line::text("   branch, tag, or user names")),

        // A 404 really is ambiguous. Naming one cause would send most people down the wrong path.
        RepoNotFound { slug, host, login, server_message, .. } => {
            let private = if ctx.credential_kind == Some(CredentialKind::SshSignature) {
                // Forgejo answers a signature it does not accept as if there were none.
                [
                    Line::text("2. for a private repository, check account access, and that your SSH key").hang(3),
                    Line::text("   is still accepted: ").and_cmd("fjo auth status"),
                ]
                .to_vec()
            } else {
                [
                    Line::text("2. for a private repository, check account access and read:repository.").hang(3),
                    Line::text("   if the scope is missing, create a new token at"),
                    Line::text("   ").and_url(settings_hint(ctx)),
                ]
                .to_vec()
            };
            let a = a
            .fact("repository", slug)
            .fact("host", host)
            .fact("logged in as", login.clone().unwrap_or_else(|| "(not logged in)".to_owned()))
            // Present only when the probe was skipped or failed and the body said more than
            // "not found" — but when it is there it usually outranks all three guesses below.
            .fact("server says", server_message.as_deref().unwrap_or_default())
            .todo(Line::text("check these possible causes:"))
            .todo(
                Line::text("1. check the owner and repository name; the repository may have been")
                    .hang(3),
            )
            .todo(Line::text("   renamed, transferred, or deleted"));
            private
                .into_iter()
                .fold(a, Advice::todo)
                .todo(Line::text("3. check the configured server: ").and_cmd("fjo auth status").hang(3))
                .todo(Line::text("check repository access: ").and_cmd(here(ctx, Some(host), &format!("api repos/{slug}"), None)))
        }

        // The collection case: the path ended on `…/pulls`, with no identifier after it. See
        // `headline` above — and note that neither remedy below is the other's with a word
        // changed. "Go and list the pull requests" is the answer when an identifier is wrong and
        // exactly the wrong answer when the user was creating one.
        ResourceNotFound { kind, slug, server_message, id, .. } if id.is_empty() => {
            let a = a
                .fact(
                    "repository",
                    slug.clone().map(|s| format!("{s}  (found)")).unwrap_or_default(),
                )
                .fact("server says", server_message.as_deref().unwrap_or_default());
            let a = a.todo(Line::text(format!(
                "this request has no {kind} identifier. Check referenced branch, tag, or user names.",
            )));
            let a = match server_message {
                Some(_) => a.todo(
                    Line::text(
                        "1. correct the value named in the server message, then retry",
                    )
                    .hang(3),
                ),
                None => a.todo(
                    Line::text(
                        "1. check branch, tag, and user names in the request body",
                    )
                    .hang(3),
                ),
            };
            match slug {
                Some(s) => a
                    .todo(Line::step(2, here(ctx, None, &format!("api repos/{s}/branches --jq '.[].name'"), None)))
                    .todo(Line::step(3, here(ctx, None, &format!("api repos/{s}/tags --jq '.[].name'"), None)))
                    .todo(Line::note(
                        "when creating a pull request, check --head and --base.",
                    )),
                None => a.todo(
                    Line::step(2, "fjo auth status")
                        .and_text("  (check the selected server)"),
                ),
            }
        }

        ResourceNotFound { kind, id, slug, org, server_message } => {
            let a = a
                .fact("repository", slug.clone().map(|s| format!("{s}  (found)")).unwrap_or_default())
                .fact("organization", org.clone().unwrap_or_default())
                .fact(kind.name(), id)
                .fact("server says", server_message.as_deref().unwrap_or_default());
            if hint_is_the_advice(ctx) {
                return a;
            }
            let list = |kind| list_command(kind, slug.as_ref(), org.as_deref(), ctx);
            let a = a.todo(Line::text(format!(
                "check the {kind} identifier and list the available resources:"
            )));
            // A ref is a branch or a tag, and it is not known which was meant.
            let a = match kind {
                Resource::Ref if slug.is_some() => a
                    .todo(Line::step(1, list(Resource::Branch)))
                    .todo(Line::step(2, list(Resource::Tag))),
                _ => a.todo(Line::step(1, list(*kind))),
            };
            a.todo(Line::note(
                "most issue and pull request paths use the number shown in the web UI, not the database ID.",
            ))
        }

        RouteNotFound { method, path, instance } => a
            // Only when it is not already the `request:` line above; repeating it verbatim makes
            // the reader look for a difference that is not there.
            .fact(
                "endpoint",
                match request_line(ctx) {
                    Some(r) if r == format!("{method} {path}") => String::new(),
                    _ => format!("{method} {path}"),
                },
            )
            .fact(
                "instance",
                instance.clone().unwrap_or_else(|| "unknown (/nodeinfo did not answer)".to_owned()),
            )
            .todo(Line::text(
                "the server does not support this endpoint or HTTP method.",
            ))
            .todo(Line::step(1, here(ctx, None, "api settings/api", None)).and_text("  (server API settings)"))
            .todo(Line::text("2. try the web interface at ").and_url(web_base(ctx, None)).hang(3))
            .todo(Line::note(
                "check whether the server version supports this operation.",
            )),

        Conflict { server_message } => a
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "resolve the conflict described in the server message before retrying.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read the current state)"))
            .todo(Line::text("2. correct the reported conflict, then retry")),

        Validation { fields, server_message, .. } => {
            let a = fields_facts(a, fields);
            let a = match server_message {
                Some(m) => a.fact("server says", quoted(m)),
                None => a,
            };
            a.todo(Line::text("correct the rejected values listed above."))
                .todo(Line::text("1. correct the values and retry"))
                .todo(Line::step(2, "fjo raw search issue").and_text("  (find the endpoint and its flags)"))
                .todo(Line::note(
                    "the server may require a field that the API specification marks optional.",
                ))
        }

        QuotaExceeded { server_message, uploading } => a
            .fact("uploading", uploading.as_deref().unwrap_or_default())
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "check storage usage, including LFS objects, packages, and release assets.",
            ))
            .todo(Line::step(1, here(ctx, None, "quota", None)).and_text("  (what is using the space)"))
            .todo(
                Line::text(
                    "2. delete old release assets or package versions, or ask an admin to raise \
                     the quota",
                )
                .hang(3),
            )
            .todo(Line::note("check which quota rule applies before removing data.")),

        // The reads go to the archived repository on its instance: the one the command ran
        // against, or until that is recorded the host the error names. A repository with no
        // name to give `-R` gets no such step rather than `-R ''`.
        Archived { slug, host } => {
            let a = a
                .fact("repository", slug)
                .todo(Line::text("archived repositories are read-only."))
                .todo(
                    Line::text("1. unarchive it at ")
                        .and_url(format!("{}/{slug}/settings", web_base(ctx, Some(host))))
                        .hang(3),
                )
                .todo(Line::text("2. ").and_again("then run the command again"));
            let host = Some(host.as_str());
            match slug.trim() {
                "" => a,
                named => a.todo(Line::text("reads still work: ").and_cmd(
                    match named.parse::<RepoSlug>() {
                        Ok(s) => here(ctx, host, "issue list", Some(&s)),
                        Err(_) => here_command(ctx, host, "issue list", None)
                            .flag_value("-R", named)
                            .to_string(),
                    },
                )),
            }
        }

        // Forgejo answers a refused operation with 405 as readily as with 409, so the status is
        // not the signal here — the message is, and it is the whole point of the variant.
        StateConflict { resource, state, server_message } => a
            .fact("resource", resource.as_deref().unwrap_or_default())
            .fact("state", state.as_deref().unwrap_or_default())
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "the current state prevents this operation. Check the server message above.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read the current state)"))
            .todo(
                Line::text(
                    "2. resolve the reported state conflict, then retry",
                )
                .hang(3),
            )
            .todo(Line::note(
                "changing token scopes does not resolve a state conflict.",
            )),

        // As with `Usage`, the message is the whole explanation. What is left is where to look.
        NotMade { look, .. } => {
            let a = a.todo(Line::text(
                "Forgejo answered with success, so whatever else was asked for is done.",
            ));
            match look {
                Some(look) => a
                    .todo(Line::text("see how it is now before running the command again:"))
                    .todo(Line::step(1, reaching(ctx, look))),
                None => a,
            }
        }

        ChecksPending { repo, subject, pending } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let a = subject_fact(a, subject)
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "still running",
                    if pending.is_empty() { String::new() } else { pending.join(", ") },
                );
            let a = a
                .todo(Line::text(
                    "wait for the pending checks to finish.",
                ))
                .todo(Line::step(1, recheck(subject, host, slug)).and_text("  (run it again in a minute)"));
            // Only a pull request has a merge to automate.
            let a = match subject {
                CheckSubject::PullRequest { index } => a.todo(
                    Line::text("2. or enable automatic merge: ")
                        .and_cmd(command_with("pr merge", &[index], host, slug).flag("--auto"))
                        .hang(3),
                ),
                CheckSubject::Commit { .. } => a,
            };
            a.todo(Line::note(
                "pending checks return exit code 8. Rate limits also use this code.",
            ))
        }

        // No invented remedy. The checks table printed directly above already names the check
        // that failed, and fjo does not know why it failed — a status check is a name, a state
        // and a URL. So the advice is the URL, and the reason there is no `fjo run view` here.
        ChecksFailed { repo, subject, failed } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let mut a = subject_fact(a, subject).fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default());
            for (i, FailedCheck { name, url }) in failed.iter().enumerate() {
                let text = match url.as_deref() {
                    Some(u) => format!("{name} — {u}"),
                    None => name.clone(),
                };
                a = if i == 0 { a.fact("failed", text) } else { a.cont(text) };
            }
            let published_a_url = failed.iter().any(|c| c.url.is_some());
            let a = a.todo(Line::text(
                "inspect the failed checks listed above.",
            ));
            let a = if published_a_url {
                a.todo(
                    Line::text(
                        "1. open each failed check's URL for details",
                    )
                    .hang(3),
                )
            } else {
                a.todo(
                    Line::text(
                        "1. no URL was published; check the logs in the service that runs these checks",
                    )
                    .hang(3),
                )
            };
            // Forgejo shows a commit's checks on no page of their own.
            let a = match subject {
                CheckSubject::PullRequest { .. } => a.todo(
                    Line::step(2, recheck(subject, host, slug).flag("--web"))
                        .and_text("  (the same checks in a browser)"),
                ),
                CheckSubject::Commit { .. } => a,
            };
            a.todo(Line::note(
                "checks may come from external services. For Forgejo Actions, this prints the failed \
                 jobs' logs:",
            ))
            .todo(Line::text("      ").and_cmd(ci_command("logs", Some(subject.ci_target()), None, host, slug)))
        }

        RunFailed { repo, run, conclusion, failed_jobs, url } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let a = a
                .fact("run", run)
                .fact("ended in", conclusion)
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "failed jobs",
                    if failed_jobs.is_empty() { String::new() } else { failed_jobs.join(", ") },
                )
                .fact("web", url.as_deref().unwrap_or_default());
            a.todo(Line::text(
                "inspect the workflow logs to find the cause.",
            ))
            .todo(
                Line::step(1, command_with(&format!("run view {run}"), &[], host, slug).flag("--log-failed"))
                    .and_text("  (only the steps that failed)"),
            )
            .todo(
                Line::step(2, command(&format!("run logs {run}"), host, slug))
                    .and_text("  (full logs)"),
            )
            .todo(Line::note(
                "cancelled or timed-out runs may not have started. Check runner availability:",
            ))
            .todo(Line::text("      ").and_cmd(command("run runners", host, slug)))
        }

        // Watching this run would report on another commit's CI. The run for the expected
        // commit may not exist yet (it was never pushed, or Forgejo has not started it).
        RunHeadMismatch { repo, run, run_sha, expected } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let list = command(&format!("run list --commit {}", expected.as_str()), host, slug);
            a.fact("run", run)
                .fact("run's commit", run_sha.as_str())
                .fact("expected", expected.as_str())
                .todo(Line::text("this run is not the one for your commit."))
                .todo(
                    Line::step(1, "git push")
                        .and_text("  (if the commit is not on the server yet)"),
                )
                .todo(
                    Line::step(2, list)
                        .and_text("  (find the run of the expected commit)"),
                )
        }

        // The commands are the whole remedy, and the first is a `fjo ci` one rather than one
        // `fjo run view` per run: the user asked about a commit, and `ci logs` acts on every
        // failed run of it at once. The target is repeated exactly as the user gave it
        // (or omitted for "here"), so the advice resolves to the same commit when pasted back.
        DoctorFailed { rerun, .. } => a
            .todo(Line::text("each failed check above names its fix, then:"))
            .todo(Line::step(1, rerun.clone())),

        CiFailed { repo, target, sha, failed, workflow } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let ci = |verb| ci_command(verb, target.as_deref(), workflow.as_deref(), host, slug);
            let mut a = a
                .fact("commit", sha.as_str())
                .fact("target", target.as_deref().unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default());
            for (i, run) in failed.iter().enumerate() {
                let text = failed_run_line(run);
                a = if i == 0 { a.fact("failed", text) } else { a.cont(text) };
            }
            // Step 2 needs Forgejo 17: `fjo ci rerun` drives its job rerun route.
            a.todo(Line::text("read the logs of the jobs that failed, then fix or rerun them."))
                .todo(Line::step(1, ci("logs")).and_text("  (only the failed jobs)"))
                .todo(Line::step(2, ci("rerun")).and_text("  (rerun only the failed jobs)"))
                .todo(Line::note(
                    "a failed CI run returns exit code 1, as fjo pr checks does for a failed check.",
                ))
        }

        CiPending { repo, target, sha, pending, workflow } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let host = host.as_deref();
            let ci = |verb| ci_command(verb, target.as_deref(), workflow.as_deref(), host, slug);
            a.fact("commit", sha.as_str())
                .fact("target", target.as_deref().unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .fact(
                    "still running",
                    if pending.is_empty() { String::new() } else { pending.join(", ") },
                )
                .todo(Line::text("nothing has failed yet; wait for the runs to finish."))
                .todo(
                    Line::step(1, ci("watch"))
                        .and_text("  (follow them to the end)"),
                )
                .todo(Line::note(
                    "pending CI returns exit code 8. Rate limits also use this code.",
                ))
        }

        // Why there is none is in the note printed above this.
        CiNoRuns { repo, target, sha, workflow } => {
            let (host, slug) = addressed(repo.as_ref(), ctx);
            let (target, workflow) = (target.as_deref(), workflow.as_deref());
            let longer = ci_command("watch", target, workflow, host.as_deref(), slug);
            a.fact("commit", sha.as_str())
                .fact("target", target.unwrap_or_default())
                .fact("repository", repo.as_ref().map(ToString::to_string).unwrap_or_default())
                .todo(
                    Line::step(1, longer.flag("--appear-timeout 300"))
                        .and_text("  (wait longer for a run to appear)"),
                )
                .todo(Line::note("no CI result returns exit code 8, as pending CI does."))
        }
        // The loop knows how to resume. What failed may pass, or it would have ended the wait.
        StillPending { resume, failed, .. } => a
            .todo(Line::text(match failed {
                Some(_) => "the server has not answered yet; it may need more time.",
                None => "nothing has failed yet; it needs more time.",
            }))
            .todo(Line::step(1, reaching(ctx, resume)).and_text("  (keep waiting)"))
            .todo(Line::note("still pending returns exit code 8. Rate limits also use this code.")),

        // The content of this advice is load-bearing: `http::paginate`'s rule-(f) test asserts
        // that the rendering names the page count, a `?page`-ignoring instance, a
        // header-stripping proxy, and something actionable. That is the contract, not decoration.
        PaginationDidNotTerminate { pages, items } => {
            let a = a
                .fact("pages fetched", pages.to_string())
                .fact("items so far", items.to_string())
                .todo(Line::text(
                    "the page limit was reached before the server indicated the end of the results.",
                ))
                .todo(Line::text(
                    "check whether the server ignores ?page or a proxy strips the Link and X-Total-Count headers.",
                ));
            let report = "report unexpected pagination behavior to the server or proxy administrator";
            let a = match api_request(ctx) {
                Some(cmd) => a
                    .todo(Line::text("1. inspect the response headers: ").and_step(cmd.clone().with_api_flags("-i")).hang(3))
                    .todo(
                        Line::text("2. request a limited number of items: ")
                            .and_step(cmd.with_api_flags("--paginate --limit 500"))
                            .hang(3),
                    )
                    .todo(Line::text(format!("3. {report}"))),
                None => a
                    .todo(Line::text("1. ").and_again("run the command again with --limit, to cap how many items it fetches"))
                    .todo(Line::text(format!("2. {report}"))),
            };
            a.todo(Line::note("the request failed because the result may be incomplete."))
        }

        RateLimited { host, retry_after } => a
            .fact("host", host)
            .fact(
                "retry after",
                match retry_after {
                    Some(d) => format!("{}s (reported by the server)", d.as_secs()),
                    None => "not stated".to_owned(),
                },
            )
            .todo(Line::text("wait before sending more requests."))
            .todo(Line::step(1, format!("sleep {}", retry_after.map_or(60, |d| d.as_secs().max(1)))).and_again("  then run it again"))
            .todo(
                Line::text(
                    "2. reduce the request rate in scripts; server limits may be shared",
                )
                .hang(3),
            ),

        Forbidden { server_message } if hint_is_the_advice(ctx) => {
            a.fact("server says", quoted(server_message))
        }

        Forbidden { server_message } => a
            .fact("server says", quoted(server_message))
            .todo(Line::text(
                "the server denied this action. Check the message and your account permissions.",
            ))
            .todo(if ctx.logging_in {
                Line::text("1. check what the account may do on this instance")
            } else {
                Line::step(1, here(ctx, None, "api user --jq .login", None))
                    .and_text("  (confirm who you are)")
            })
            .todo(
                Line::text("2. ask for the access you need, or, as an instance admin, act as")
                    .hang(3),
            )
            .todo(Line::text("   someone who has it with --sudo")),

        ServerError { status, server_message } => a
            .fact("status", status.to_string())
            .fact("server says", quoted(server_message))
            .todo(Line::text("the server returned an error. Check its availability and logs."))
            .todo(Line::step(1, is_up(ctx, None)).and_text("  (is the instance up?)"))
            .todo(
                Line::text(
                    "2. if the error persists, ask the server administrator to check the logs",
                )
                .hang(3),
            ),

        UnexpectedStatus { status, body_excerpt } => a
            .fact("status", status.to_string())
            .fact("body", quoted(body_excerpt))
            .todo(Line::text("inspect the response for details."))
            .todo(match api_command(ctx) {
                // No request to read: the repository it was about, whose `repo view` shows no
                // headers.
                view @ Step::Fjo(_) => Line::step(1, view),
                read => Line::step(1, read.with_api_flags("-i")).and_text("  (read it, headers included)"),
            })
            .todo(
                Line::text(
                    "2. check the server and reverse proxy logs",
                )
                .hang(3),
            ),

        // -------------------------------------------------------------------- local
        Decode { pointer, expected, body_excerpt } => a
            .fact("at", pointer)
            .fact("expected", expected)
            .fact("body", quoted(body_excerpt))
            .todo(Line::text(
                "the response does not match the expected API format.",
            ))
            .todo(Line::step(1, api_command(ctx)).and_text("  (read what the server holds now)"))
            .todo(Line::text("2. report the error with the field path shown above"))
            .todos((!ctx.says_arrival).then(|| {
                Line::note("a write may have succeeded before response decoding failed. Check before retrying.")
            })),

        // No `problem` fact: the message is already the headline, and repeating it verbatim two
        // lines later reads like a bug. And no "that is not a shape fjo accepts" either — it is
        // not always true. `Usage` also carries "not implemented yet" and "this flag is not
        // supported by this build", where that sentence is simply wrong.
        //
        // The consequence is that a `Usage` message must be self-sufficient: it is the entire
        // explanation the user gets, so write it as advice rather than as a complaint.
        Usage(_) => a
            .todo(Line::step(1, "fjo --help"))
            .todo(Line::step(2, "fjo raw search issue").and_text("  (find an API operation by its words)")),

        UnknownJsonField { given, available, suggest } => {
            let a = a.fact("asked for", given).fact("did you mean", suggest.as_deref().unwrap_or_default());
            let a = if available.is_empty() {
                a
            } else {
                a.fact("available", available.join(", "))
            };
            a.todo(Line::text("use --json for top-level fields and --jq for nested fields."))
                .todo(Line::step(1, here(ctx, None, "pr list --json", None)).and_text("  (list available fields)"))
                .todo(Line::step(2, here(ctx, None, "pr list --jq '.[].head.ref'", None)).and_text("  (select a nested field)"))
        }

        JqCompile { expr, message, col } => {
            let a = a.fact("expr", expr);
            let a = match col {
                // A caret under the offending column, aligned with the expression above it.
                Some(c) => a.cont(format!("{}^", " ".repeat(*c))),
                None => a,
            };
            a.fact("message", message)
                .todo(Line::text("correct the jq expression using the error above."))
                .todo(
                    Line::step(1, format!("{} > /tmp/p.json", here(ctx, None, "api repos/OWNER/REPO/pulls", None)))
                        .and_text("  then iterate with jq locally")
                        .hang(3),
                )
                .todo(Line::text("2. reference: ").and_url("https://jqlang.github.io/jq/manual/").hang(3))
        }

        Template { message, line } => a
            .fact("line", line.to_string())
            .fact("message", message)
            .todo(Line::text(
                "helpers are: tablerow, tablerender, timeago, timefmt, truncate, color, autocolor, \
                 join, pluck, hyperlink.",
            ))
            .todo(Line::text("1. try this template:").hang(3))
            .todo(Line::text("   ").and_cmd(
                here(ctx, None, "pr list --template '{{range .}}{{tablerow .number .title}}{{end}}{{tablerender}}'", None),
            ))
            .todo(Line::note("tablerender prints buffered rows; remaining rows are printed automatically at the end.")),

        // git's stderr goes in whole, one physical line per physical line, rather than being
        // summarised. It is the only account of what happened, and the same rule that forbids
        // discarding a server message forbids discarding this.
        GitFailed { command, stderr, status, redirects_off } => {
            let mut a = a.fact("ran", command).fact(
                "exit",
                status.map(|s| s.to_string()).unwrap_or_else(|| "killed by a signal".to_owned()),
            );
            for (i, line) in
                stderr.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).enumerate()
            {
                a = if i == 0 { a.fact("git says", line) } else { a.cont(line) };
            }
            git_remedy(a, Some(command), *redirects_off)
        }

        // git worked; the *server* declined. Which is why the remedy is not git advice, and why
        // the stderr goes in whole: Forgejo's entire reply arrives as `remote:` lines, and there
        // is no response body anywhere else to read it from.
        AgitRefused { refspec, remedy, stderr } => {
            let mut a = a.fact("refspec", refspec);
            for (i, line) in
                stderr.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).enumerate()
            {
                a = if i == 0 { a.fact("git says", line) } else { a.cont(line) };
            }
            match remedy {
                AgitRemedy::ForcePush => a
                    .todo(Line::text(
                        "amended or rebased commits require a force push to update the AGit pull request.",
                    ))
                    .todo(Line::step(1, here(ctx, None, "pr create --agit --force-push", None)))
                    .todo(Line::note(
                        "keep the same topic to update this pull request; a new topic creates another.",
                    )),

                AgitRemedy::PushOptionsDisabled => a
                    .todo(Line::text(
                        "AGit requires Git push options, which this server has disabled.",
                    ))
                    .todo(
                        Line::text("1. ask the server administrator to enable Git push options")
                            .hang(3),
                    )
                    .todo(
                        Line::text("2. or push a branch and create the pull request from it: ")
                            .and_cmd(here(ctx, None, "pr create", None))
                            .hang(3),
                    ),

                AgitRemedy::TopicRequired => a
                    .todo(Line::text(
                        "AGit requires a topic. Reuse it when updating the same pull request.",
                    ))
                    .todo(again_with(1, "--topic").and_text(" and a name for it"))
                    .todo(Line::note(
                        "--topic defaults to the current branch name.",
                    )),

                AgitRemedy::Unrecognised => a
                    .todo(Line::text(
                        "check the server response above for the reason.",
                    ))
                    .todo(
                        Line::text("1. if you can push a branch, create it from that: ")
                            .and_cmd(here(ctx, None, "pr create", None))
                            .hang(3),
                    )
                    .todo(Line::note(
                        "if AGit is unavailable, create a pull request from a branch you can push.",
                    )),
            }
        }

        UpdateAvailable { current, latest } => a
            .fact("installed", current)
            .fact("available", latest)
            .todo(Line::text("nothing was changed. To install it:"))
            .todo(Line::step(1, "fjo upgrade"))
            .todo(Line::note(
                "an available update returns exit code 3; 0 means this is the newest release.",
            )),

        AnsweredNo => a.todo(
            Line::text("0 means yes, and 1 means no; every exit code: ")
                .and_cmd("fjo help exit-codes".to_owned()),
        ),

        Upgrade(problem) => advise_upgrade(a, problem),

        Io(e) => a
            .fact("cause", e.to_string())
            .todo(Line::text("check the local path, permissions, and available disk space."))
            .todo(Line::step(1, "df -h .").and_text("  (out of space?)"))
            .todo(Line::text("2. check that the path exists and is writable by you")),

        // Each target's own reason, then the retry. A failed check changed nothing, so the
        // retry is the whole command: running only the failed targets would never act on the
        // ones that passed. A failure while acting left the rest done, and acting on them again
        // is not a no-op for every verb (a second delete is a 404), so the retry is only what
        // failed, or a command that redoes only what is undone.
        TargetsFailed { phase, failed, total, retry } => {
            let a = failures(a, failed);
            // Said only when there are any.
            let fix = if failed.len() < *total {
                "the other targets are done. Fix what each failure names, then run"
            } else {
                "fix what each failure names, then run"
            };
            // One that is partly done has what is left of it to run instead.
            let whole: Vec<&str> = failed
                .iter()
                .filter(|(_, why)| why.finish.is_empty())
                .map(|(target, _)| target.as_str())
                .collect();
            let names = || {
                let quoted: Vec<String> =
                    whole.iter().map(|target| crate::dry_run::shell_word(target)).collect();
                let dashed = whole.iter().any(|target| target.starts_with('-'));
                format!("{}{}", if dashed { "-- " } else { "" }, quoted.join(" "))
            };
            let steps = |a: Advice| {
                a.todos(retry.iter().enumerate().map(|(i, c)| Line::step(i + 1, reaching(ctx, c))))
            };
            let finish = |a: Advice| {
                let left = failed.iter().flat_map(|(_, why)| &why.finish).enumerate();
                left.fold(a, |a, (i, cmd)| a.todo(Line::step(i + 1, reaching_carried(ctx, cmd))))
            };
            match phase {
                TargetsPhase::Check if !retry.is_empty() => steps(a.todo(Line::text(
                    "nothing was changed. Fix what each failure names, then run the whole \
                     command again:",
                ))),
                TargetsPhase::Check => a.todo(Line::text(
                    "nothing was changed. Fix what each failure names, then run the whole \
                     command again, every target included.",
                )),
                // The caller's retry: only the failed targets, or a command that redoes only
                // what is still undone (`fjo ci rerun` for the same commit), so the wording
                // promises neither.
                TargetsPhase::Act if !retry.is_empty() => {
                    steps(a.todo(Line::text(format!("{fix}:"))))
                }
                TargetsPhase::Act if whole.is_empty() => {
                    finish(a.todo(Line::text(format!("{fix}:"))))
                }
                TargetsPhase::Act => {
                    let a = a
                        .todo(Line::text(format!(
                            "{fix} the command again naming only these targets:"
                        )))
                        .todo(Line::text("  ").and_literal(names()));
                    if whole.len() == failed.len() {
                        return a;
                    }
                    finish(a.todo(Line::text("the rest was done in part. Finish it with:")))
                }
            }
        }

        // What ran, what failed and why, then the commands that finish the job, in order.
        PartlyDone { done, failed, retry, .. } => {
            let mut a = a;
            for (i, step) in done.iter().enumerate() {
                a = if i == 0 { a.fact("done", step.clone()) } else { a.cont(step.clone()) };
            }
            a = failures(a, failed);
            // First what stands in the way of the rest.
            for (i, (_, why)) in failed.iter().enumerate() {
                if !failed[..i].iter().any(|(_, before)| before.remedy == why.remedy) {
                    a = why.remedy.0.iter().cloned().fold(a, Advice::todo);
                }
            }
            if retry.is_empty() {
                return a.todo(Line::text(
                    "what is done stays done: running the whole command again would repeat it.",
                ));
            }
            let lead = if a.todo.is_empty() { "" } else { "then " };
            a = a.todo(Line::text(format!("{lead}finish the rest with:")));
            for (i, cmd) in retry.iter().enumerate() {
                a = a.todo(Line::step(i + 1, reaching_carried(ctx, cmd)));
            }
            a
        }

        Cancelled { after_write: false } => {
            a.todo(Line::text("no write was sent. Run the command again to go on with it."))
        }
        Cancelled { after_write: true } => a
            .todo(Line::text("check the operation's result before retrying."))
            .todo(Line::step(1, api_command(ctx)).and_text("  (check whether the request went through)"))
            .todo(Line::note("a request already sent may still have completed on the server.")),

        // Git's command is the one that would have run, verbatim, so it is a step of its own. A
        // request is shown as the dry run recorded it, as data: a `fjo api` command rebuilt from
        // it would be a different request wherever the rebuild falls short (a query, a web
        // route, a masked value), and it is the user's own command that sends it for real.
        DryRunWithheld { what } => {
            let a = a.todo(Line::text("no write was sent. Run the command again without --dry-run to send it."));
            let a = if what.starts_with("git ") {
                a.todo(Line::text("or run this step on its own:")).todo(Line::step(1, what.clone()))
            } else {
                withheld_request(a, what, ctx.withheld_body.as_ref())
            };
            a.todo(Line::note("a dry run stops at its first write, because later steps depend on its result."))
        }
    }
}

/// What to do about a failed git command, with `command` itself as the first step.
fn git_remedy(a: Advice, command: Option<&str>, redirects_off: Option<RedirectsOff>) -> Advice {
    let a = a.todo(Line::text(
        "check Git's error above. Your Git configuration and credential helpers apply.",
    ));
    let credentials = "for authentication failures, check Git's credential configuration";
    let a = match command {
        Some(command) => a
            .todo(Line::step(1, command).and_text("  (run Git directly)"))
            .todo(Line::text(format!("2. {credentials}")).hang(3)),
        None => a.todo(Line::text(credentials)),
    }
    .todo(Line::note("fjo auth setup-git makes git use the same credential fjo does."));
    let why = match redirects_off {
        None => return a,
        Some(RedirectsOff::Unverified) => {
            "certificate checks are off, so git follows no redirects: if the repository moved, use \
             its current address."
        }
        Some(RedirectsOff::OwnTls) => {
            "the instance's ca_file and client_cert are for it alone, so git follows no redirects: \
             if the repository moved, use its current address."
        }
    };
    a.todo(Line::note(why)).todo(Line::note("git remote set-url changes a remote's address."))
    .todo(Line::note(
        "a host other than the instance's is still verified; add its CA certificate to the system \
         trust store.",
    ))
}

/// The remedy's view of a withheld request: its redacted body, as the dry-run report shows it,
/// under a line that says it is not a command. The method and whole redacted URL (query
/// included) are `what`, which the headline already shows, so they are not repeated here. A
/// masked value, whole or part of a string, in either is pointed out.
fn withheld_request(a: Advice, what: &str, body: Option<&crate::dry_run::WithheldBody>) -> Advice {
    use crate::http::redact::MASK;
    let body = body.map(crate::dry_run::WithheldBody::lines).unwrap_or_default();
    let masked = what.contains(MASK) || body.iter().any(|l| l.contains(MASK));
    let a = if body.is_empty() {
        a
    } else {
        let a = a.todo(Line::text("the body it would have sent, as data (not a command to run):"));
        body.into_iter().fold(a, |a, l| a.todo(Line::text("  ").and_literal(defanged(&l))))
    };
    if masked { a.todo(masked_note()) } else { a }
}

/// The note under a remedy that shows a value masked as [`MASK`](crate::http::redact::MASK):
/// the real value is the one the user's own command was given.
fn masked_note() -> Line {
    Line::note(format!(
        "where it shows {}, the real value is not shown here; use the one your command was given.",
        crate::http::redact::MASK
    ))
}

/// `s` with every control character written in caret notation (`ESC` as `^[`, a newline as
/// `^J`, `DEL` as `^?`) or, past the C0 range, as `\u{…}`: text from a request body is shown
/// as data, and a raw escape sequence in it would reprogram the terminal reading the remedy.
fn defanged(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match u32::from(c) {
            n @ 0..=0x1f => {
                out.push('^');
                out.push(char::from(b'@' + u8::try_from(n).unwrap_or(0)));
            }
            0x7f => out.push_str("^?"),
            n if c.is_control() => {
                let _ = write!(out, "\\u{{{n:x}}}");
            }
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

const RELEASES_URL: &str = "https://github.com/perfectra1n/fjo/releases";
const INSTALL_SH: &str = "https://raw.githubusercontent.com/perfectra1n/fjo/main/install.sh";
const INSTALL_PS1: &str = "https://raw.githubusercontent.com/perfectra1n/fjo/main/install.ps1";

/// The installer command for one version, replacing the copy in `dir`.
///
/// Spelled for the platform this binary was built for, because the advice is read on the machine
/// that printed it. `dir` is `None` when the installer's own default location is the point.
fn installer_command(tag: Option<&str>, dir: Option<&std::path::Path>, windows: bool) -> String {
    if windows {
        let mut vars = String::new();
        if let Some(t) = tag {
            let _ = write!(vars, "$env:FJO_VERSION='{t}'; ");
        }
        if let Some(d) = dir {
            let d = crate::dry_run::powershell_quoted(&d.display().to_string());
            let _ = write!(vars, "$env:FJO_INSTALL_DIR={d}; ");
        }
        return format!("{vars}irm {INSTALL_PS1} | iex");
    }
    let mut vars = String::new();
    if let Some(t) = tag {
        let _ = write!(vars, "FJO_VERSION={t} ");
    }
    if let Some(d) = dir {
        let _ = write!(
            vars,
            "FJO_INSTALL_DIR={} ",
            crate::dry_run::shell_word(&d.display().to_string())
        );
    }
    format!("curl -fsSL {INSTALL_SH} | {vars}sh")
}

/// The remedy for each way `fjo upgrade` can stop.
///
/// Two things hold for every arm. None suggests `sudo`: the installer never uses it, and a
/// binary somebody else's tooling put in place should be updated by that tooling. And none
/// leaves the reader wondering what state they are in — every failure here happens before the
/// installed binary is touched, which the `unchanged` note says wherever a download had begun.
fn advise_upgrade(a: Advice, problem: &UpgradeProblem) -> Advice {
    use UpgradeProblem::*;
    let windows = cfg!(windows);
    let unchanged = || Line::note("the installed binary was not changed.");
    match problem {
        ReleaseList { url, cause, failure } => {
            let a = a.fact("url", url).fact("cause", cause);
            let a = match failure {
                FetchFailure::RateLimited => a.todo(Line::text(
                    "GitHub allows 60 unauthenticated requests an hour per address, and fjo \
                     sends no token. Wait, or skip the list by naming a version:",
                )),
                FetchFailure::Network => a.todo(Line::text(
                    "check that api.github.com is reachable from here, or skip the list by \
                     naming a version:",
                )),
                _ => a.todo(Line::text(
                    "the answer was not a list of releases. Try again, or skip the list by \
                     naming a version:",
                )),
            };
            a.todo(
                Line::text("1. pass its tag, vX.Y.Z, to ")
                    .and_cmd("fjo upgrade")
                    .and_text("  (asks github.com, not the API)"),
            )
                .todo(Line::text("2. find the newest version at ").and_url(RELEASES_URL).hang(3))
                .todo(Line::note("this is a failed check, not an answer: fjo may or may not be current."))
        }

        NoRelease { url, listed } => a
            .fact("url", url)
            .fact("releases listed", listed.to_string())
            .todo(Line::text(
                "no entry is tagged vX.Y.Z and published, so there is nothing to compare \
                 against. Name a version instead:",
            ))
            .todo(Line::text("1. pass its tag, vX.Y.Z, to ").and_cmd("fjo upgrade"))
            .todo(Line::text("2. find one at ").and_url(RELEASES_URL).hang(3)),

        Download { url, cause, failure } => {
            let a = a.fact("url", url).fact("cause", cause);
            let a = match failure {
                FetchFailure::RateLimited => a.todo(Line::text("wait a few minutes, then run it again.")),
                FetchFailure::Network => {
                    a.todo(Line::text("check that github.com is reachable from here, then run it again."))
                }
                _ => a.todo(Line::text("run it again; if it keeps failing, install from the release page.")),
            };
            a.todo(Line::step(1, "fjo upgrade"))
                .todo(Line::text("2. or download by hand from ").and_url(RELEASES_URL).hang(3))
                .todo(unchanged())
        }

        UnsupportedPlatform { os, arch } => a
            .fact("platform", format!("{arch} {os}"))
            .todo(Line::text(
                "releases are built for Linux (x86_64, aarch64; glibc and musl), macOS \
                 (x86_64, aarch64) and Windows (x86_64). Build this one from source:",
            ))
            .todo(Line::step(
                1,
                "cargo install --git https://github.com/perfectra1n/fjo --locked fjo",
            )),

        PredatesSelfUpdate { tag, target, install_dir } => a
            .fact("release", tag)
            .fact("platform", target)
            .todo(Line::text(
                "that release publishes archives only, which `fjo upgrade` does not unpack. \
                 The installer does:",
            ))
            .todo(Line::step(1, installer_command(Some(tag), Some(install_dir), windows)))
            .todo(Line::note(
                "FJO_INSTALL_DIR points the installer at this copy; without it the installer \
                 uses its own default directory.",
            ))
            .todo(unchanged()),

        NoSuchRelease { tag, target } => a
            .fact("release", tag)
            .fact("platform", target)
            .todo(Line::text(
                "either that version was never released or it has no build for this platform.",
            ))
            .todo(Line::step(1, "fjo upgrade --check").and_text("  (what the newest release is)"))
            .todo(Line::text("2. every release is listed at ").and_url(RELEASES_URL).hang(3))
            .todo(unchanged()),

        ChecksumMismatch { asset, expected, actual } => a
            .fact("file", asset)
            .fact("published", expected)
            .fact("downloaded", actual)
            .todo(Line::text(
                "the bytes that arrived are not the bytes that were released, so nothing was \
                 installed. A truncated or corrupted download is the usual cause:",
            ))
            .todo(Line::step(1, "fjo upgrade").and_text("  (download it again)"))
            .todo(
                Line::text("2. if it keeps happening, compare against ").and_url(RELEASES_URL).hang(3),
            )
            .todo(unchanged()),

        Unusable { asset, expected_version, cause } => a
            .fact("file", asset)
            .fact("expected", format!("fjo {expected_version}"))
            .fact("cause", cause)
            .todo(Line::text(
                "the download passed its checksum but `--version` did not answer as that \
                 release should, so it was not installed.",
            ))
            .todo(Line::step(1, "fjo upgrade").and_text("  (try again)"))
            .todo(Line::text("2. report it at ").and_url("https://github.com/perfectra1n/fjo/issues").hang(3))
            .todo(unchanged()),

        NotWritable { dir, cause } => a
            .fact("directory", dir.display().to_string())
            .fact("cause", cause)
            .todo(Line::text(
                "whatever installed fjo there should update it: a system package, a \
                 configuration manager, an administrator. To have a copy of your own instead:",
            ))
            .todo(Line::step(1, installer_command(None, None, windows)).and_text("  (installs for this user only)"))
            .todo(Line::note(
                "the installer's directory must come before this one on PATH for the new copy to be used.",
            )),

        CargoManaged { path } => a
            .fact("binary", path.display().to_string())
            .todo(Line::text(
                "cargo keeps its own record of what it installed, and replacing the file \
                 underneath it would leave that record wrong. Update through cargo:",
            ))
            .todo(Line::step(
                1,
                "cargo install --git https://github.com/perfectra1n/fjo --locked fjo",
            )),

        ContainerImage { path } => a
            .fact("binary", path.display().to_string())
            .todo(Line::text(
                "a change made inside a container is gone when the container exits. Pull a \
                 newer image instead:",
            ))
            .todo(Line::step(1, "docker pull ghcr.io/perfectra1n/fjo:latest"))
            .todo(Line::note(
                "the image sets FJO_CONTAINER=1, which is how fjo knows. `fjo upgrade --check` still works here.",
            )),

        Replace { path, cause } => a
            .fact("binary", path.display().to_string())
            .fact("cause", cause)
            .todo(Line::text(
                "the new version was downloaded and verified, and the last step — moving it \
                 into place — failed.",
            ))
            .todo(Line::step(1, "fjo --version").and_text("  (confirm which version is installed)"))
            .todo(Line::step(2, "fjo upgrade").and_text("  (try again)")),
    }
}

/// `openssl s_client` aimed at the server's TLS endpoint. `host` is the authority the request
/// went to, so it may already carry a port: `localhost:8443` must not become
/// `localhost:8443:443`, and `-servername` takes the bare name. An IP literal gets no
/// `-servername` at all: SNI carries host names only, and `-servername [::1]` is not one.
fn s_client_command(host: &str) -> String {
    format!("{} </dev/null | head -20", s_client(host))
}

/// [`s_client_command`], filtered to the certificate authorities whose client certificates the
/// server accepts: the list OpenSSL prints, under `Acceptable client certificate CA names`, when
/// the server asks for a client certificate.
fn client_ca_command(host: &str) -> String {
    format!(
        "{} </dev/null 2>/dev/null | grep -A5 'Acceptable client certificate CA names'",
        s_client(host)
    )
}

/// `openssl s_client -connect …` for `host`, as [`s_client_command`] describes.
fn s_client(host: &str) -> String {
    let (name, port) = match crate::config::hosts::split_port(host) {
        Ok((name, Some(port))) => (name, port),
        Ok((name, None)) => (name, 443),
        Err(_) => (host, 443),
    };
    let is_ip = name.starts_with('[') || name.parse::<std::net::IpAddr>().is_ok();
    let sni = if is_ip { String::new() } else { format!(" -servername {name}") };
    let address = crate::dry_run::shell_word(&format!("{name}:{port}"));
    format!("openssl s_client -connect {address}{sni}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn ctx() -> RequestCtx {
        RequestCtx {
            host: Some("git.example.org".into()),
            web_root: Some("https://git.example.org".into()),
            login: Some("perf3ct".into()),
            method: Some("POST".into()),
            path: Some("/api/v1/repos/perf3ct/fjo/issues".into()),
            repo: Some("perf3ct/fjo".into()),
            status: Some(403),
            token_source: Some(TokenSource::Keyring { entry: "fjo:git.example.org".into() }),
            credential_kind: Some(CredentialKind::Pat),
            instance: None,
            hint: None,
            withheld_body: None,
            batch: None,
            unsent: false,
            logging_in: false,
            says_arrival: false,
            advises: false,
            retry_after: None,
            route: crate::error::Route::Api,
        }
    }

    /// Bug this prevents: "a request already sent may still have completed on the server" after
    /// answering no to a confirmation, before which nothing was sent.
    #[test]
    fn a_cancelled_command_speaks_of_a_sent_request_only_after_one() {
        let text =
            |after_write| render(&Error::new(ErrorKind::Cancelled { after_write }), Color::Never);
        assert_eq!(
            text(false),
            "error: cancelled\n\nwhat to do:\n  no write was sent. Run the command again to go on \
             with it."
        );
        assert!(text(true).contains("already sent may still have completed"), "{}", text(true));
    }

    /// Bug this prevents: "the other targets are done" said of a command whose every target
    /// failed.
    #[test]
    fn the_other_targets_are_done_only_when_there_are_others() {
        let text = |total, retry: Vec<Command>| {
            let failed = vec![("4".to_owned(), "gone".into()), ("5".to_owned(), "gone".into())];
            let phase = TargetsPhase::Act;
            let kind = ErrorKind::TargetsFailed { phase, failed, total, retry };
            render(&Error::new(kind), Color::Never)
        };
        for retry in [vec![], vec![Command::new("ci rerun")]] {
            let some = text(3, retry.clone());
            assert!(some.contains("the other targets are done"), "{some}");
            let all = text(2, retry);
            assert!(!all.contains("other targets"), "{all}");
            assert!(all.contains("fix what each failure names, then run"), "{all}");
        }
    }

    /// Bug this prevents: `fjo pr checkout 5 -R o/r` broken over two lines of a note, which pastes
    /// as two commands. Prose still wraps, and a stray backtick does not stop it.
    #[test]
    fn a_command_in_backticks_is_not_broken_over_two_lines() {
        assert_eq!(
            wrap("see what is there with `fjo raw search issue`, then try it again", 30),
            ["see what is there with", "`fjo raw search issue`, then", "try it again"]
        );
        assert_eq!(wrap("a `b c d e f` g", 5), ["a", "`b c d e f`", "g"]);
        assert_eq!(wrap("one ` two three", 8), ["one `", "two", "three"]);
        assert_eq!(wrap("`a` b c ` d e", 5), ["`a` b", "c ` d", "e"]);
    }

    /// Names every variant, and is **exhaustive on purpose**: adding an `ErrorKind` variant makes
    /// this match fail to compile, which forces you to add it to `all_variants` below, which makes
    /// the "every variant has a remedy" test cover it. That chain is the mechanism that stops a
    /// variant shipping with no advice.
    fn variant_name(k: &ErrorKind) -> &'static str {
        use ErrorKind::*;
        match k {
            Dns { .. } => "Dns",
            Connect { .. } => "Connect",
            Tls { .. } => "Tls",
            TlsElsewhere { .. } => "TlsElsewhere",
            Timeout { .. } => "Timeout",
            BodyCut { .. } => "BodyCut",
            Proxy { .. } => "Proxy",
            NoHostConfigured => "NoHostConfigured",
            UnknownHost { .. } => "UnknownHost",
            NotAuthenticated { .. } => "NotAuthenticated",
            JobTokenElsewhere { .. } => "JobTokenElsewhere",
            UnknownLogin { .. } => "UnknownLogin",
            WebSessionMissing { .. } => "WebSessionMissing",
            WebSessionExpired { .. } => "WebSessionExpired",
            WebRefused { .. } => "WebRefused",
            WebLoginFailed { .. } => "WebLoginFailed",
            WebAuthnRequired { .. } => "WebAuthnRequired",
            TokenRejected { .. } => "TokenRejected",
            OauthNotSupported { .. } => "OauthNotSupported",
            OauthAuthorizationDenied { .. } => "OauthAuthorizationDenied",
            OauthStateMismatch { .. } => "OauthStateMismatch",
            OauthCallbackUnavailable { .. } => "OauthCallbackUnavailable",
            OauthTokenExchangeFailed { .. } => "OauthTokenExchangeFailed",
            OauthRefreshFailed { .. } => "OauthRefreshFailed",
            OauthEntropyUnavailable { .. } => "OauthEntropyUnavailable",
            InsufficientScope { .. } => "InsufficientScope",
            TwoFactorRequired { .. } => "TwoFactorRequired",
            BasicAuthRefused { .. } => "BasicAuthRefused",
            PasswordRequired { .. } => "PasswordRequired",
            SignatureNotAccepted { .. } => "SignatureNotAccepted",
            SshSigning { .. } => "SshSigning",
            SignatureClock { .. } => "SignatureClock",
            KeyringUnavailable { .. } => "KeyringUnavailable",
            ConfigNotSaved { .. } => "ConfigNotSaved",
            CredFilePermissions { .. } => "CredFilePermissions",
            Warning { .. } => "Warning",
            TlsVerificationDisabled { .. } => "TlsVerificationDisabled",
            ConnectionSetting { .. } => "ConnectionSetting",
            InsecureRedirectRefused { .. } => "InsecureRedirectRefused",
            RedirectNotFollowed { .. } => "RedirectNotFollowed",
            RedirectRefused { .. } => "RedirectRefused",
            NotAGitRepo => "NotAGitRepo",
            RepoNotResolved { .. } => "RepoNotResolved",
            AmbiguousRemote { .. } => "AmbiguousRemote",
            RemoteOnSeveralHosts(_) => "RemoteOnSeveralHosts",
            RemoteHostUnknown { .. } => "RemoteHostUnknown",
            RepoNotFound { .. } => "RepoNotFound",
            ResourceNotFound { .. } => "ResourceNotFound",
            RouteNotFound { .. } => "RouteNotFound",
            Conflict { .. } => "Conflict",
            Validation { .. } => "Validation",
            QuotaExceeded { .. } => "QuotaExceeded",
            Archived { .. } => "Archived",
            PaginationDidNotTerminate { .. } => "PaginationDidNotTerminate",
            StateConflict { .. } => "StateConflict",
            NotMade { .. } => "NotMade",
            ChecksPending { .. } => "ChecksPending",
            ChecksFailed { .. } => "ChecksFailed",
            RunFailed { .. } => "RunFailed",
            RunHeadMismatch { .. } => "RunHeadMismatch",
            CiFailed { .. } => "CiFailed",
            DoctorFailed { .. } => "DoctorFailed",
            CiPending { .. } => "CiPending",
            CiNoRuns { .. } => "CiNoRuns",
            StillPending { .. } => "StillPending",
            RateLimited { .. } => "RateLimited",
            Forbidden { .. } => "Forbidden",
            ServerError { .. } => "ServerError",
            UnexpectedStatus { .. } => "UnexpectedStatus",
            Decode { .. } => "Decode",
            Usage(_) => "Usage",
            UnknownJsonField { .. } => "UnknownJsonField",
            JqCompile { .. } => "JqCompile",
            Template { .. } => "Template",
            GitFailed { .. } => "GitFailed",
            AgitRefused { .. } => "AgitRefused",
            UpdateAvailable { .. } => "UpdateAvailable",
            AnsweredNo => "AnsweredNo",
            Upgrade(_) => "Upgrade",
            Io(_) => "Io",
            TargetsFailed { .. } => "TargetsFailed",
            PartlyDone { .. } => "PartlyDone",
            Cancelled { .. } => "Cancelled",
            DryRunWithheld { .. } => "DryRunWithheld",
        }
    }

    /// One of every [`UpgradeProblem`], named. Exhaustive on purpose, for the reason
    /// `variant_name` is: a new problem fails to compile here until it is added to
    /// `all_upgrade_problems`, which is what puts it in front of the remedy test.
    fn upgrade_problem_name(p: &UpgradeProblem) -> &'static str {
        use UpgradeProblem::*;
        match p {
            ReleaseList { .. } => "ReleaseList",
            NoRelease { .. } => "NoRelease",
            Download { .. } => "Download",
            UnsupportedPlatform { .. } => "UnsupportedPlatform",
            PredatesSelfUpdate { .. } => "PredatesSelfUpdate",
            NoSuchRelease { .. } => "NoSuchRelease",
            ChecksumMismatch { .. } => "ChecksumMismatch",
            Unusable { .. } => "Unusable",
            NotWritable { .. } => "NotWritable",
            CargoManaged { .. } => "CargoManaged",
            ContainerImage { .. } => "ContainerImage",
            Replace { .. } => "Replace",
        }
    }

    fn all_upgrade_problems() -> Vec<UpgradeProblem> {
        use UpgradeProblem::*;
        let api = "https://api.github.com/repos/perfectra1n/fjo/releases?per_page=100";
        let asset = "fjo-v0.3.5-x86_64-unknown-linux-gnu";
        let url = format!("https://github.com/perfectra1n/fjo/releases/download/v0.3.5/{asset}");
        vec![
            ReleaseList {
                url: api.into(),
                cause: "cannot resolve hostname api.github.com".into(),
                failure: FetchFailure::Network,
            },
            ReleaseList {
                url: api.into(),
                cause: "HTTP 403: API rate limit exceeded".into(),
                failure: FetchFailure::RateLimited,
            },
            ReleaseList {
                url: api.into(),
                cause: "the body is not a JSON list of releases".into(),
                failure: FetchFailure::Other,
            },
            NoRelease { url: api.into(), listed: 2 },
            Download { url: url.clone(), cause: "HTTP 502".into(), failure: FetchFailure::Other },
            Download {
                url: url.clone(),
                cause: "timed out waiting for github.com".into(),
                failure: FetchFailure::Network,
            },
            Download { url, cause: "HTTP 429".into(), failure: FetchFailure::RateLimited },
            UnsupportedPlatform { os: "freebsd".into(), arch: "x86_64".into() },
            PredatesSelfUpdate {
                tag: "v0.3.4".into(),
                target: "x86_64-unknown-linux-gnu".into(),
                install_dir: PathBuf::from("/home/perf3ct/.local/bin"),
            },
            NoSuchRelease { tag: "v9.9.9".into(), target: "x86_64-unknown-linux-gnu".into() },
            ChecksumMismatch {
                asset: asset.into(),
                expected: "aa".repeat(32),
                actual: "bb".repeat(32),
            },
            Unusable {
                asset: asset.into(),
                expected_version: "0.3.5".into(),
                cause: "it reported `fjo 0.3.4 (Forgejo API 17.0.3)`".into(),
            },
            NotWritable {
                dir: PathBuf::from("/usr/local/bin"),
                cause: "Permission denied (os error 13)".into(),
            },
            CargoManaged { path: PathBuf::from("/home/perf3ct/.cargo/bin/fjo") },
            ContainerImage { path: PathBuf::from("/usr/local/bin/fjo") },
            Replace {
                path: PathBuf::from("/home/perf3ct/.local/bin/fjo"),
                cause: "Text file busy (os error 26)".into(),
            },
        ]
    }

    /// Every variant, with plausible data. Keep in step with `variant_name`.
    fn all_variants() -> Vec<ErrorKind> {
        use ErrorKind::*;
        vec![
            Dns { host: "git.exmaple.org".into() },
            Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            // A refused connection and plain HTTP on a TLS port, because they give OPPOSITE
            // advice and the gate below only guarantees a runnable command for variants it is
            // actually handed.
            Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            // Every other fixture here speaks https, which is exactly why the hardcoded
            // `https://` in the refused-connection advice went unnoticed. This is the case that
            // exposes it: a plain-HTTP instance on a private address, refused.
            Connect {
                host: "192.168.1.5".into(),
                port: 8080,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "http".into(),
            },
            Tls {
                host: "git.example.org".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "invalid peer certificate: Expired".into(),
                problem: TlsProblem::Certificate,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificate,
            },
            Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: ProtocolVersion".into(),
                problem: TlsProblem::Handshake,
            },
            TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificate,
            },
            Timeout {
                host: "git.example.org".into(),
                after: Duration::from_secs(30),
                phase: Phase::Headers,
                stalled: false,
            },
            BodyCut {
                host: "git.example.org".into(),
                cause: "unexpected EOF during chunk size line".into(),
            },
            Proxy {
                proxy: "proxy.corp:3128".into(),
                cause: "407 Proxy Authentication Required".into(),
            },
            NoHostConfigured,
            UnknownHost { given: "codeberg.org".into(), known: vec!["git.example.org".into()] },
            NotAuthenticated { host: "git.example.org".into() },
            JobTokenElsewhere {
                host: "codeberg.org".into(),
                instance: Some("https://git.example.org".into()),
            },
            UnknownLogin {
                host: "git.example.org".into(),
                login: "bob".into(),
                var: None,
                known: vec!["perf3ct".into()],
            },
            UnknownLogin {
                host: "git.example.org".into(),
                login: "bob".into(),
                var: Some("FJO_USER"),
                known: vec!["perf3ct".into()],
            },
            WebSessionMissing { host: "git.example.org".into() },
            WebSessionExpired { host: "git.example.org".into() },
            WebRefused {
                path: "o/r/projects/3".into(),
                status: 403,
                answer: WebAnswer::Said("Only allowed for writers.".into()),
            },
            WebRefused {
                path: "o/r/actions/disable".into(),
                status: 404,
                answer: WebAnswer::Silent,
            },
            WebRefused {
                path: "o/r/projects/3/7".into(),
                status: 500,
                answer: WebAnswer::Silent,
            },
            WebRefused {
                path: "o/r/actions/disable".into(),
                status: 301,
                answer: WebAnswer::Moved { from: "o/r".into(), to: "new/name".into(), by_url: false },
            },
            WebRefused {
                path: "o/-/projects/new".into(),
                status: 307,
                answer: WebAnswer::Moved { from: "o".into(), to: "new".into(), by_url: false },
            },
            WebRefused {
                path: "o/r/actions/disable".into(),
                status: 303,
                answer: WebAnswer::Redirected {
                    to: "/user/settings/change_password".into(),
                    account: true,
                },
            },
            WebRefused {
                path: "o/r/actions/disable".into(),
                status: 301,
                answer: WebAnswer::Moved {
                    from: "o/r".into(),
                    to: "new/name".into(),
                    by_url: true,
                },
            },
            WebRefused {
                path: "o/r/issues/3".into(),
                status: 303,
                answer: WebAnswer::Redirected { to: "/o/r".into(), account: false },
            },
            // Both shapes: the server's message is the useful half when there is one, and its
            // absence must not produce advice with an empty fact line.
            WebLoginFailed {
                host: "git.example.org".into(),
                reason: Some("Username or password is incorrect.".into()),
            },
            WebLoginFailed { host: "git.example.org".into(), reason: None },
            WebAuthnRequired { host: "git.example.org".into() },
            TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            OauthNotSupported {
                host: "git.example.org".into(),
                tried: vec![
                    "/.well-known/openid-configuration".into(),
                    "/login/oauth/access_token".into(),
                ],
            },
            OauthAuthorizationDenied {
                host: "git.example.org".into(),
                error: "access_denied".into(),
                description: Some("the user denied the request".into()),
            },
            OauthStateMismatch { host: "git.example.org".into() },
            // Both shapes: they render different headlines and different facts, and the gate
            // below only guarantees a runnable command for what it is actually handed.
            OauthCallbackUnavailable {
                host: "git.example.org".into(),
                port: Some(45231),
                reason: CallbackFailure::Timeout(120),
            },
            OauthCallbackUnavailable {
                host: "git.example.org".into(),
                port: None,
                reason: CallbackFailure::Bind("permission denied".into()),
            },
            OauthTokenExchangeFailed {
                host: "git.example.org".into(),
                error: "invalid_request".into(),
                description: Some("PKCE is required for public clients".into()),
            },
            OauthRefreshFailed {
                host: "git.example.org".into(),
                login: "perf3ct".into(),
                reason: Some("invalid_grant".into()),
            },
            OauthEntropyUnavailable { cause: "Operation not permitted (os error 1)".into() },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: Some(vec!["read:repository".into(), "read:issue".into()]),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            InsufficientScope {
                host: "git.example.org".into(),
                needed: vec![],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            TwoFactorRequired { host: "git.example.org".into() },
            BasicAuthRefused {
                host: "git.example.org".into(),
                reason: BasicRefusal::NotAccepted,
                server_message: None,
            },
            PasswordRequired { host: "git.example.org".into() },
            SignatureNotAccepted { host: "git.example.org".into(), login: Some("perf3ct".into()) },
            SshSigning {
                host: "git.example.org".into(),
                key: "/home/me/.ssh/id_rsa".into(),
                failure: SignFailure::RsaFile,
            },
            SshSigning {
                host: "git.example.org".into(),
                key: "SHA256:abc".into(),
                failure: SignFailure::AgentNoAnswer,
            },
            SignatureClock { host: "git.example.org".into(), ahead_secs: 3_725 },
            KeyringUnavailable { cause: KeyringCause::NoBackend },
            KeyringUnavailable { cause: KeyringCause::Timeout },
            ConfigNotSaved {
                path: "/home/me/.config/fjo/hosts.toml".into(),
                why: NotSaved::Locked { by: Some(4711), waited: Duration::from_secs(5) },
            },
            ConfigNotSaved {
                path: "/home/me/.config/fjo/hosts.toml".into(),
                why: NotSaved::Managed { target: "/run/secrets/fjo/hosts.toml".into() },
            },
            CredFilePermissions {
                path: PathBuf::from("/home/u/.config/fjo/hosts.toml"),
                mode: 0o644,
            },
            TlsVerificationDisabled { source: InsecureSource::Flag },
            TlsVerificationDisabled {
                source: InsecureSource::Setting {
                    host: crate::config::HostKey::parse("git.example.org").unwrap(),
                },
            },
            ConnectionSetting {
                host: "git.example.org".into(),
                key: InstanceKey::CaFile,
                header: None,
                path: Some(PathBuf::from("/etc/ca.pem")),
                reason: "cannot read it: No such file or directory (os error 2)".into(),
            },
            InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
            },
            RedirectNotFollowed {
                from: "https://git.example.org/sub/api/v1/repos/o/r/issues".into(),
                to: "https://elsewhere.example/api/v1/repos/o/r/issues".into(),
                write: true,
            },
            RedirectRefused {
                reason: RedirectRefusal::TooMany { limit: 10 },
                location: "https://git.example.org/user/login?redirect_to=%2F".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::NotHttp { scheme: "file".into() },
                location: "file:///etc/forgejo/app.ini".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::SignedUpgrade { root: "https://git.example.org/sub".into() },
                location: "https://git.example.org/sub/api/v1/user/emails".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::Signed { renamed: None },
                location: "https://git.example.org/api/v1/user/emails".into(),
            },
            RedirectRefused {
                reason: RedirectRefusal::Signed { renamed: Some("perf3ct/new".parse().unwrap()) },
                location: "https://git.example.org/api/v1/repos/perf3ct/new".into(),
            },
            NotAGitRepo,
            RepoNotResolved {
                tried: vec![
                    Attempt::new("-R/--repo", "not given"),
                    Attempt::new("FJO_REPO", "not set"),
                    Attempt::new("git remotes", "none configured"),
                ],
            },
            AmbiguousRemote {
                candidates: vec![
                    RemoteCandidate {
                        remote: "fork".into(),
                        host: "git.example.org".into(),
                        slug: "me/fjo".into(),
                    },
                    RemoteCandidate {
                        remote: "mirror".into(),
                        host: "codeberg.org".into(),
                        slug: "perf3ct/fjo".into(),
                    },
                ],
                saved: Some("o/r".into()),
            },
            RemoteOnSeveralHosts(SharedName {
                remote: "origin".into(),
                name: "git.example.org".into(),
                hosts: vec!["git.example.org:3000".into(), "git.example.org:4000".into()],
                aliased: false,
                settle: vec![
                    Command::new("config set ssh_host git.example.org")
                        .with_host("git.example.org:3000"),
                    Command::new("config set ssh_host git.example.org")
                        .with_host("git.example.org:4000"),
                ],
            }),
            RemoteOnSeveralHosts(SharedName {
                remote: "origin".into(),
                name: "work-forge".into(),
                hosts: vec!["git.example.org".into(), "other.example".into()],
                aliased: true,
                settle: vec![
                    Command::new("config unset ssh_host").with_host("git.example.org"),
                    Command::new("config unset ssh_host").with_host("other.example"),
                ],
            }),
            RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: None,
            },
            RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: Some("git.example.org".into()),
            },
            RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: true,
                server_message: None,
            },
            // The probe was off, so a body that named the missing thing landed here instead of
            // on `ResourceNotFound`. It must still reach the user — and the headline must not
            // announce a repository nobody looked for.
            RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            // The same unchecked case with a silent server: the remedy is still the check that
            // was skipped, not a list of causes for a repository nobody ruled out.
            RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: None,
            },
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: "4212".into(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: None,
            },
            // The collection: no identifier in the path, and the server said why.
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            // The same, with a server that said nothing usable — the remedy must not claim a
            // message is printed above when none is.
            ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: None,
            },
            ResourceNotFound {
                kind: Resource::Package,
                id: String::new(),
                slug: None,
                org: None,
                server_message: None,
            },
            RouteNotFound {
                method: "POST".into(),
                path: "/api/v1/repos/perf3ct/fjo/actions/runs/12/rerun".into(),
                instance: Some("forgejo 7.0.0".into()),
            },
            Conflict {
                server_message: "The pull request is not mergeable: base branch has been updated"
                    .into(),
            },
            Validation {
                status: 422,
                fields: vec![FieldError {
                    field: Some("title".into()),
                    message: "can't be blank".into(),
                }],
                server_message: None,
            },
            Validation {
                status: 422,
                fields: vec![],
                server_message: Some("user does not exist [name: nope]".into()),
            },
            QuotaExceeded {
                server_message: "quota exceeded for size:assets".into(),
                uploading: Some("fjo-v1.2.3-linux.tar.gz".into()),
            },
            Archived { slug: "perf3ct/fjo".into(), host: "git.example.org".into() },
            StateConflict {
                resource: Some("pull request 4212".into()),
                state: None,
                server_message: "The head branch is behind the base branch".into(),
            },
            // The porcelain path: the command already fetched the pull request, so it knows the
            // state and there is no server message to quote.
            StateConflict {
                resource: Some("pull request 4212".into()),
                state: Some("closed".into()),
                server_message: String::new(),
            },
            ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                pending: vec!["build / test (pull_request)".into()],
            },
            ChecksPending { repo: None, subject: CheckSubject::PullRequest { index: "4212".into() }, pending: vec![] },
            ChecksFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new(
                    "build / test (pull_request)",
                    Some("https://ci.example.org/runs/9".into()),
                )],
            },
            // A check that published no URL: the advice must not tell the reader to open one.
            ChecksFailed {
                repo: None,
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new("lint", None)],
            },
            ChecksFailed { repo: None, subject: CheckSubject::PullRequest { index: "4212".into() }, failed: vec![] },
            RunFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                run: "918".into(),
                conclusion: "failure".into(),
                failed_jobs: vec!["test (ubuntu-latest)".into()],
                url: Some("https://git.example.org/perf3ct/fjo/actions/runs/918".into()),
            },
            RunFailed {
                repo: None,
                run: "918".into(),
                conclusion: String::new(),
                failed_jobs: vec![],
                url: None,
            },
            RunHeadMismatch {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                run: "918".into(),
                run_sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".into(),
                expected: "0000000c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
            },
            CiFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("2626".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                failed: vec![FailedRun::new(
                    6442,
                    "ci.yml",
                    "failure",
                    vec!["Fast Checks".into()],
                    Some("https://git.example.org/perf3ct/fjo/actions/runs/6442".into()),
                )],
            },
            // "Here": no target, so the advice must not print a stray positional.
            CiFailed {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                failed: vec![],
            },
            CiPending {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                pending: vec!["ci.yml".into(), "release.yml".into()],
            },
            CiPending {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                pending: vec![],
            },
            CiNoRuns {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: Some("ci.yml".into()),
            },
            StillPending {
                what: "the first check".into(),
                waited: Duration::from_secs(600),
                failed: None,
                resume: Command::new("notification watch --timeout 10m"),
            },
            PaginationDidNotTerminate { pages: 10_000, items: 500_000 },
            RateLimited {
                host: "git.example.org".into(),
                retry_after: Some(Duration::from_secs(30)),
            },
            Forbidden { server_message: "user is not a collaborator on this repository".into() },
            ServerError { status: 502, server_message: "upstream connect error".into() },
            UnexpectedStatus { status: 418, body_excerpt: "I'm a teapot".into() },
            Decode {
                pointer: "/items/3/head/repo/owner".into(),
                expected: "invalid type: null, expected a string".into(),
                body_excerpt: r#"[{"head":{"repo":{"owner":null}}}]"#.into(),
            },
            NotMade {
                message: "the milestone did not change".into(),
                look: Some(Command::new("issue view").operand("5")),
            },
            Usage("--limit expects a positive integer".into()),
            UnknownJsonField {
                given: "titel".into(),
                available: vec!["number".into(), "title".into(), "state".into()],
                suggest: Some("title".into()),
            },
            JqCompile {
                expr: ".[] | .titel".into(),
                message: "undefined variable".into(),
                col: Some(6),
            },
            Template { message: "unknown helper \"tablerowx\"".into(), line: 3 },
            GitFailed {
                command: "git push origin HEAD:refs/for/main/my-topic".into(),
                stderr: "remote: Permission to perf3ct/fjo.git denied.\nfatal: unable to access 'https://git.example.org/perf3ct/fjo.git/': The requested URL returned error: 403"
                    .into(),
                status: Some(128),
                redirects_off: None,
            },
            GitFailed {
                command: "git rev-parse --abbrev-ref HEAD".into(),
                stderr: String::new(),
                status: None,
                redirects_off: None,
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::ForcePush,
                stderr: "! [remote rejected] HEAD -> refs/for/main/fix-parser (non-fast-forward)"
                    .into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::PushOptionsDisabled,
                stderr: "fatal: the receiving end does not support push options".into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::TopicRequired,
                stderr: "remote: Forgejo: topic is required".into(),
            },
            AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::Unrecognised,
                stderr: String::new(),
            },
            DoctorFailed { failed: 1, total: 11, rerun: command_with("doctor", &[], None, None) },
            UpdateAvailable { current: "0.3.4".into(), latest: "0.3.5".into() },
            AnsweredNo,
            Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied")),
            TargetsFailed {
                phase: TargetsPhase::Act,
                failed: vec![
                    ("4".into(), crate::error::StepFailure::from("issue #4 was not found in perf3ct/fjo")),
                    ("7".into(), crate::error::StepFailure::from("the server answered 403: permission denied")),
                ],
                total: 3,
                retry: vec![],
            },
            TargetsFailed {
                phase: TargetsPhase::Check,
                failed: vec![("4".into(), crate::error::StepFailure::from("issue #4 was not found in perf3ct/fjo"))],
                total: 3,
                retry: vec![Command::new("issue delete 1 4 7")],
            },
            PartlyDone {
                what: "acme/x was created".into(),
                done: vec!["clone it into x".into()],
                failed: vec![("give team devs access".into(), "the server answered 403".into())],
                retry: vec![Command::new("raw repo add-team acme x devs").into()],
            },
            Cancelled { after_write: true },
            DryRunWithheld { what: "POST https://git.example.org/api/v1/repos/o/r/issues".into() },
        ]
        .into_iter()
        .chain(all_upgrade_problems().into_iter().map(Upgrade))
        .chain(
            all_warning_fixes()
                .into_iter()
                .map(|fix| Warning { problem: format!("{} needs fixing", fix_name(&fix)), fix }),
        )
        .collect()
    }

    /// One of every [`WarningFix`], named. Exhaustive on purpose, for the reason `variant_name`
    /// is: a new fix fails to compile here until it is added to `all_warning_fixes`, which is
    /// what puts it in front of the remedy test and the generic-help test.
    fn fix_name(f: &WarningFix) -> &'static str {
        use WarningFix::*;
        match f {
            RemoveCredentials { .. } => "RemoveCredentials",
            LogOut(_) => "LogOut",
            RemoveCredentialsOrEntry { .. } => "RemoveCredentialsOrEntry",
            ReplaceAlias { .. } => "ReplaceAlias",
            RenameAlias { .. } => "RenameAlias",
            CorrectAlias { .. } => "CorrectAlias",
            LogInAs { .. } => "LogInAs",
            Unset(_) => "Unset",
            SetOneOf { .. } => "SetOneOf",
            UpgradeOrDelete { .. } => "UpgradeOrDelete",
            SetOrDropHeader { .. } => "SetOrDropHeader",
            SetAgain { .. } => "SetAgain",
            SetPref { .. } => "SetPref",
            SetCertFirst { .. } => "SetCertFirst",
            RemoveHeader { .. } => "RemoveHeader",
            SetForHost { .. } => "SetForHost",
        }
    }

    fn all_warning_fixes() -> Vec<WarningFix> {
        use WarningFix::*;
        vec![
            RemoveCredentials {
                masked: "https://<redacted>@git.example.org".into(),
                host: "git.example.org".into(),
                path: PathBuf::from("/home/u/.config/fjo/hosts.toml"),
            },
            LogOut(vec![
                "fjo auth logout --host 'not a host' --login alice".into(),
                "fjo auth logout --host 'not a host' --login bob".into(),
            ]),
            RemoveCredentialsOrEntry {
                masked: "https://<redacted>@git.example.org".into(),
                path: PathBuf::from("/home/u/.config/fjo/hosts.toml"),
                logout: vec![
                    "fjo auth logout --host 'https://<redacted>@git.example.org' --login a".into(),
                ],
            },
            ReplaceAlias { file: "my aliases.toml".into() },
            RenameAlias {
                name: "doctor".into(),
                to: "doctor-alias".into(),
                expansion: "pr list".into(),
            },
            CorrectAlias { name: "co".into(), file: "-".into() },
            LogInAs { asked: "alice".into(), host: "git.example.org".into(), with: Proof::Token },
            Unset(vec!["FJO_TOKEN".into(), "FORGEJO_TOKEN".into()]),
            SetOneOf {
                var: "FJO_CREDENTIAL_STORE".into(),
                values: vec!["keyring".into(), "file".into(), "env".into()],
            },
            UpgradeOrDelete { path: PathBuf::from("/home/u/.config/fjo/config.toml") },
            SetAgain { key: InstanceKey::CaFile, host: "git.example.org".into() },
            SetPref {
                key: crate::config::PrefKey::HttpTimeout,
                host: Some("git.example.org".into()),
                edit: None,
            },
            SetCertFirst { host: "git.example.org".into() },
            RemoveHeader {
                header: "authorization".into(),
                host: "git.example.org".into(),
                again: false,
            },
            SetOrDropHeader {
                var: "PROXY_TOKEN".into(),
                header: "x-proxy".into(),
                host: "git.example.org".into(),
            },
            SetForHost {
                section: "http://git.example.org".into(),
                commands: vec!["fjo config set pager cat --host git.example.org".into()],
                path: PathBuf::from("/home/u/.config/fjo/config.toml"),
            },
        ]
    }

    /// Bug this prevents: a [`WarningFix`] added without a fixture, which the remedy test would
    /// then never render.
    #[test]
    fn every_warning_fix_is_put_in_front_of_the_remedy_test() {
        let named: std::collections::BTreeSet<&str> =
            all_warning_fixes().iter().map(fix_name).collect();
        assert_eq!(named.len(), 16, "a fix has no fixture in all_warning_fixes: {named:?}");
    }

    /// Every command a report gives as a failure's `fix`, by kind; a kind that is not here has
    /// none. `fjo`'s own tests parse each one from this snapshot, so it has to run as it stands.
    #[test]
    fn every_remedy_is_a_complete_command() {
        let warnings = all_warning_fixes()
            .into_iter()
            .map(|fix| (fix_name(&fix), ErrorKind::Warning { problem: "p".into(), fix }));
        let kinds = all_variants().into_iter().map(|kind| (variant_name(&kind), kind));
        let mut said = Vec::new();
        for (name, kind) in kinds.filter(|(name, _)| *name != "Warning").chain(warnings) {
            let fix = crate::error::remedy::remedy(&Error::new(kind));
            said.extend(fix.map(|fix| format!("{name}: {fix}")));
        }
        insta::assert_snapshot!(said.join("\n"));
        let of = |kind| crate::error::remedy::remedy(&Error::new(kind));
        let hostile = of(ErrorKind::NotAuthenticated { host: "$(id)".into() });
        assert_eq!(hostile.unwrap(), "fjo auth login --host '$(id)'");
        let no_host = ErrorKind::UnknownHost { given: "a b; $(id)".into(), known: vec![] };
        assert_eq!(of(no_host), None);
    }

    /// Bug this prevents: "check the result before retrying a write" beside "the request may have
    /// arrived: check …", and either of them once more after the command has said so itself.
    #[test]
    fn that_a_write_may_have_arrived_is_said_once() {
        let host = || "git.example.org".to_owned();
        let timeout = |phase| ErrorKind::Timeout {
            host: host(),
            after: Duration::from_secs(1),
            phase,
            stalled: false,
        };
        let decode = || ErrorKind::Decode {
            pointer: "/id".into(),
            expected: "a number".into(),
            body_excerpt: "{}".into(),
        };
        for kind in [
            timeout(Phase::Send),
            timeout(Phase::Headers),
            timeout(Phase::Body),
            decode(),
            ErrorKind::BodyCut { host: host(), cause: "eof".into() },
            ErrorKind::ServerError { status: 502, server_message: String::new() },
        ] {
            let ctx = RequestCtx {
                method: Some("POST".into()),
                path: Some("/api/v1/repos/o/r/issues".into()),
                ..RequestCtx::default()
            };
            let e = Error::new(kind).with_ctx(ctx);
            let times = |e: &Error| {
                let said = render(e, Color::Never);
                let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
                let words = [
                    "may have arrived",
                    "may have completed",
                    "may have succeeded",
                    "before retrying a write",
                ];
                (words.iter().map(|w| said.matches(w).count()).sum::<usize>(), said)
            };
            let (once, said) = times(&e);
            assert_eq!(once, 1, "{said}");
            let (never, said) = times(&e.having_said_arrival());
            assert_eq!(never, 0, "{said}");
        }
    }

    /// Bug this prevents: a problem whose remedy is the generic `fjo --help`, which names no fix.
    /// Only a usage error, the one variant about how fjo was invoked, may offer it; a warning
    /// built as one is rendered without it (see the warning writer in the binary).
    #[test]
    fn only_a_usage_error_offers_the_generic_help() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let usage = matches!(kind, ErrorKind::Usage(_));
            let text = render(&Error::new(kind), Color::Never);
            assert_eq!(text.contains("fjo --help"), usage, "{name}: {text}");
        }
    }

    /// Bug this prevents: an [`UpgradeProblem`] added without a fixture. `Upgrade(_)` is one
    /// `ErrorKind` variant, so the remedy test would stay green having rendered only the
    /// problems somebody remembered to list.
    #[test]
    fn every_upgrade_problem_is_put_in_front_of_the_remedy_test() {
        let named: std::collections::BTreeSet<&str> =
            all_upgrade_problems().iter().map(upgrade_problem_name).collect();
        assert_eq!(named.len(), 12, "a problem has no fixture in all_upgrade_problems: {named:?}");
    }

    /// Bug this prevents: advice that reaches for root. The installer never uses `sudo`, and a
    /// binary in a directory this user cannot write was put there by something that should be
    /// the one to update it.
    #[test]
    fn no_upgrade_advice_suggests_sudo() {
        for problem in all_upgrade_problems() {
            let name = upgrade_problem_name(&problem);
            let text = snap(ErrorKind::Upgrade(problem), RequestCtx::default());
            assert!(!text.contains("sudo"), "{name}: {text}");
        }
    }

    /// Bug this prevents: a failed check being read as an answer. Whatever stopped the release
    /// list from being read, the message has to offer the route that does not need the list.
    #[test]
    fn a_failed_release_list_always_offers_an_explicit_version() {
        for problem in all_upgrade_problems() {
            if !matches!(
                problem,
                UpgradeProblem::ReleaseList { .. } | UpgradeProblem::NoRelease { .. }
            ) {
                continue;
            }
            let text = snap(ErrorKind::Upgrade(problem), RequestCtx::default());
            assert!(text.contains("1. pass its tag, vX.Y.Z, to fjo upgrade"), "{text}");
            assert!(!text.contains("up to date"), "{text}");
        }
    }

    /// The installer line has to replace the copy that is running, which is not necessarily in
    /// the installer's default directory, and has to survive a directory with a space in it.
    #[test]
    fn the_installer_command_pins_the_version_and_the_directory() {
        let dir = PathBuf::from("/opt/my tools/bin");
        assert_eq!(
            installer_command(Some("v0.3.4"), Some(&dir), false),
            format!(
                "curl -fsSL {INSTALL_SH} | FJO_VERSION=v0.3.4 FJO_INSTALL_DIR='/opt/my tools/bin' sh"
            )
        );
        assert_eq!(installer_command(None, None, false), format!("curl -fsSL {INSTALL_SH} | sh"));
        let win = installer_command(Some("v0.3.4"), None, true);
        assert_eq!(win, format!("$env:FJO_VERSION='v0.3.4'; irm {INSTALL_PS1} | iex"));
        let win =
            installer_command(None, Some(std::path::Path::new(r"C:\Users\O'Brien\bin")), true);
        assert_eq!(
            win,
            format!(r"$env:FJO_INSTALL_DIR='C:\Users\O''Brien\bin'; irm {INSTALL_PS1} | iex")
        );
    }

    /// Bug this prevents: `chmod 600` advice that, pasted, changes the mode of other files,
    /// because the configuration directory has a space in its name.
    #[test]
    fn the_chmod_advice_is_one_word_for_the_path() {
        let path = PathBuf::from("/home/u/my dir's/hosts.toml");
        let e = ErrorKind::CredFilePermissions { path, mode: 0o644 };
        let text = snap(e, RequestCtx::default());
        assert!(text.contains(r"chmod 600 '/home/u/my dir'\''s/hosts.toml'"), "{text}");
    }

    /// With one host configured, an unknown SSH host is most likely an alias for it, and the
    /// first remedy is the line that names it.
    #[test]
    fn remote_host_unknown_suggests_ssh_host_with_one_host() {
        let text = snap(
            ErrorKind::RemoteHostUnknown {
                remote: "origin".into(),
                host: "work-forge".into(),
                ssh_alias_for: Some("git.example.org".into()),
            },
            RequestCtx::default(),
        );
        let ssh_host = text.find("fjo config set ssh_host work-forge --host git.example.org");
        let set_default = text.find("fjo repo set-default");
        assert!(ssh_host.is_some() && ssh_host < set_default, "{text}");
        insta::assert_snapshot!(text);
    }

    #[test]
    fn snapshot_update_available() {
        insta::assert_snapshot!(snap(
            ErrorKind::UpdateAvailable { current: "0.3.4".into(), latest: "0.3.5".into() },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_upgrade_release_list_rate_limited() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::ReleaseList {
                url: "https://api.github.com/repos/perfectra1n/fjo/releases?per_page=100".into(),
                cause: "HTTP 403: API rate limit exceeded for 203.0.113.7".into(),
                failure: FetchFailure::RateLimited,
            }),
            RequestCtx::default()
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn snapshot_upgrade_predates_self_update() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::PredatesSelfUpdate {
                tag: "v0.3.4".into(),
                target: "x86_64-unknown-linux-gnu".into(),
                install_dir: PathBuf::from("/home/perf3ct/.local/bin"),
            }),
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_upgrade_checksum_mismatch() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::ChecksumMismatch {
                asset: "fjo-v0.3.5-x86_64-unknown-linux-gnu".into(),
                expected: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
                actual: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            }),
            RequestCtx::default()
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn snapshot_upgrade_not_writable() {
        insta::assert_snapshot!(snap(
            ErrorKind::Upgrade(UpgradeProblem::NotWritable {
                dir: PathBuf::from("/usr/local/bin"),
                cause: "Permission denied (os error 13)".into(),
            }),
            RequestCtx::default()
        ));
    }

    /// Every variant's exit code, as one table a reviewer can read in a diff.
    ///
    /// `exit_code` has no catch-all arm, so a new variant does not compile until it is placed in
    /// a bucket; this snapshot is where that placement becomes visible, next to every other.
    #[test]
    fn every_variant_has_a_pinned_exit_code() {
        let mut table = String::new();
        for kind in all_variants() {
            let name = match &kind {
                // One variant, many codes: name the problem, which is what decides it.
                ErrorKind::Upgrade(problem) => {
                    let debug = format!("{problem:?}");
                    let inner = debug.split([' ', '{', '(']).next().unwrap_or_default().to_owned();
                    format!("Upgrade({inner})")
                }
                other => variant_name(other).to_owned(),
            };
            table.push_str(&format!("{name:<28} {}\n", kind.exit_code()));
        }
        insta::assert_snapshot!(table);
    }

    /// **The test that stops a variant shipping without a remedy.**
    ///
    /// Every `ErrorKind` must render a "what to do:" section containing at least one literal
    /// runnable command. Without this, the natural failure mode of adding a variant is a message
    /// that describes a problem and offers nothing.
    ///
    /// Run twice: once for an error about a request, and once with no request path at all, as
    /// for a conflict fjo found itself, where a step about "the request" would name nothing.
    #[test]
    fn every_variant_renders_a_what_to_do_section_with_a_runnable_command() {
        let unsent = RequestCtx { path: None, method: None, status: None, ..ctx() };
        for (kind, ctx) in all_variants()
            .into_iter()
            .map(|k| (k, ctx()))
            .chain(all_variants().into_iter().map(|k| (k, unsent.clone())))
        {
            let name = variant_name(&kind);
            let advice = advise(&kind, &ctx);
            assert!(!advice.todo.is_empty(), "{name}: no 'what to do' section");
            // The one exception: a dry run's withheld request. Its remedy is the user's own
            // command without --dry-run, which fjo does not have verbatim, and the request is
            // shown as data because a command rebuilt from it would be a different request.
            // So too a listing that never ended with no request to name: its remedy is the
            // user's own command with --limit.
            // So too a command cancelled before it sent anything.
            // So too a variable to clear: the command is one of the reader's shell, which fjo does
            // not know.
            // So too several targets' failure when the command could not be named: its remedy is
            // the user's own command, whole or with only the failed targets, said in words.
            let own_command = matches!(
                kind,
                ErrorKind::DryRunWithheld { .. }
                    | ErrorKind::Cancelled { after_write: false }
                    | ErrorKind::Warning { fix: WarningFix::Unset(_), .. }
            ) || matches!(&kind, ErrorKind::TargetsFailed { retry, .. } if retry.is_empty())
                || (ctx.path.is_none()
                    && matches!(kind, ErrorKind::PaginationDidNotTerminate { .. }));
            if !own_command {
                assert!(
                    advice.todo.iter().any(Line::has_command),
                    "{name}: 'what to do' has no literal runnable command"
                );
            }

            let err = Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) };
            let text = render(&err, Color::Never);
            assert!(text.starts_with("error: "), "{name}: {text}");
            assert!(text.contains("what to do:"), "{name}: {text}");
            if ctx.path.is_none() {
                assert!(!text.contains("the request acted on"), "{name}: {text}");
            }
        }
    }

    /// Bug this prevents: a warning ending in the generic `fjo --help`, which clears none of
    /// them. Each names its own fix: the file to remove a saved name's credentials from, every
    /// logout that removes an entry, the import to run again, the login to make, the variables
    /// to unset, the upgrade that applies unknown keys.
    #[test]
    fn a_warning_renders_its_own_fix() {
        let render_fix = |fix: WarningFix| {
            let kind = ErrorKind::Warning { problem: "p".into(), fix };
            let text = render(&Error::new(kind), Color::Never);
            assert!(!text.contains("fjo --help"), "{text}");
            text
        };
        let text = render_fix(WarningFix::RemoveCredentials {
            masked: "https://<redacted>@git.example.org".into(),
            host: "git.example.org".into(),
            path: PathBuf::from(
                "/a/long/enough/path/to/push/this/line/past/eighty/columns/hosts.toml",
            ),
        });
        assert!(!text.contains("fjo --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  remove the credentials from `https://<redacted>@git.example.org` \
                 in /a/long/enough/path/to/push/this/line/past/eighty/columns/hosts.toml\n  \
                 a token belongs in fjo auth login --host git.example.org"
            ),
            "{text}"
        );
        // The host is a word of a command, quoted as one: an IPv6 literal's brackets are a glob.
        let text = render_fix(WarningFix::RemoveCredentials {
            masked: "https://<redacted>@[::1]:3000".into(),
            host: "[::1]:3000".into(),
            path: PathBuf::from("/h/hosts.toml"),
        });
        assert!(text.ends_with("fjo auth login --host '[::1]:3000'"), "{text}");
        let text = render_fix(WarningFix::RemoveCredentialsOrEntry {
            masked: "https://<redacted>@git.example.org".into(),
            path: PathBuf::from("/h/hosts.toml"),
            logout: vec![
                "fjo auth logout --host 'https://<redacted>@git.example.org' --login a".into(),
                "fjo auth logout --host 'https://<redacted>@git.example.org' --login b".into(),
            ],
        });
        assert!(!text.contains("fjo --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  remove the credentials from `https://<redacted>@git.example.org` \
                 in /h/hosts.toml\n  or remove the entry with \
                 fjo auth logout --host 'https://<redacted>@git.example.org' --login a\n  \
                 and fjo auth logout --host 'https://<redacted>@git.example.org' --login b"
            ),
            "{text}"
        );
        let text = render_fix(WarningFix::LogOut(vec![
            "fjo auth logout --host 'not a host' --login alice".into(),
            "fjo auth logout --host 'not a host' --login bob".into(),
        ]));
        assert!(!text.contains("fjo --help"), "{text}");
        assert!(
            text.ends_with(
                "what to do:\n  rename or remove the entry with \
                 fjo auth logout --host 'not a host' --login alice\n  \
                 and fjo auth logout --host 'not a host' --login bob"
            ),
            "{text}"
        );
        let ends = |fix: WarningFix, todo: &str| {
            let text = render_fix(fix);
            assert!(text.ends_with(&format!("what to do:\n{todo}")), "{text}");
        };
        ends(
            WarningFix::ReplaceAlias { file: "my aliases.toml".into() },
            "  replace it with fjo alias import --clobber 'my aliases.toml'",
        );
        // Stdin was read once, so importing `-` again would read nothing: the input is saved
        // to a file first, and that file imported.
        ends(
            WarningFix::ReplaceAlias { file: "-".into() },
            "  stdin is read once: save the same input to a file, then replace it with\n  \
             fjo alias import --clobber aliases.toml",
        );
        ends(
            WarningFix::RenameAlias {
                name: "doctor".into(),
                to: "doctor-alias".into(),
                expansion: "pr list".into(),
            },
            "  save it under another name, then remove this one:\n  \
             1. fjo alias set doctor-alias 'pr list'\n  2. fjo alias delete doctor",
        );
        ends(
            WarningFix::CorrectAlias { name: "co".into(), file: "aliases.toml".into() },
            "  correct co in aliases.toml, then fjo alias import aliases.toml",
        );
        ends(
            WarningFix::CorrectAlias { name: "co".into(), file: "-".into() },
            "  correct co, then pipe the aliases to fjo alias import -",
        );
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org".into(),
                with: Proof::Token,
            },
            "  to save a token as alice, log in with one alice created:\n  \
             fjo auth login --host git.example.org",
        );
        // The host as one shell word, so the command pastes whatever the saved name is.
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org/my forgejo".into(),
                with: Proof::Token,
            },
            "  to save a token as alice, log in with one alice created:\n  \
             fjo auth login --host 'git.example.org/my forgejo'",
        );
        ends(
            WarningFix::LogInAs {
                asked: "alice".into(),
                host: "git.example.org".into(),
                with: Proof::SshKey,
            },
            "  to log in as alice, sign with a key on alice's account:\n  \
             fjo auth login --host git.example.org --ssh-key FILE",
        );
        ends(
            WarningFix::Unset(vec!["FJO_TOKEN".into(), "FORGEJO_TOKEN".into()]),
            "  clear FJO_TOKEN and FORGEJO_TOKEN in the shell that set it",
        );
        ends(
            WarningFix::SetOneOf {
                var: "FJO_CREDENTIAL_STORE".into(),
                values: vec!["keyring".into(), "file".into()],
            },
            "  set it to one of the values fjo reads (keyring, file): export FJO_CREDENTIAL_STORE=VALUE",
        );
        ends(
            WarningFix::UpgradeOrDelete { path: PathBuf::from("/home/u/config.toml") },
            "  a newer fjo applies them: fjo upgrade\n  or delete them from /home/u/config.toml",
        );
        ends(
            WarningFix::SetForHost {
                section: "http://h.example".into(),
                commands: vec![
                    "fjo config set editor ed --host h.example".into(),
                    "fjo config set pager more --host h.example".into(),
                ],
                path: PathBuf::from("/home/u/config.toml"),
            },
            "  to apply them, run fjo config set editor ed --host h.example\n  \
             and fjo config set pager more --host h.example\n  \
             then delete the section `http://h.example` from /home/u/config.toml",
        );
        ends(
            WarningFix::SetOrDropHeader {
                var: "PROXY_TOKEN".into(),
                header: "x-proxy".into(),
                host: "git.example.org".into(),
            },
            "  export PROXY_TOKEN before running fjo, or stop sending the header:\n  \
             fjo config set headers x-proxy: --host git.example.org",
        );
        ends(
            WarningFix::SetCertFirst { host: "git.example.org".into() },
            "  set the certificate first, then its key, if you want them:\n  \
             1. fjo config set client_cert FILE --host git.example.org\n  \
             2. fjo config set client_key FILE --host git.example.org",
        );
        ends(
            WarningFix::RemoveHeader {
                header: "x-ok".into(),
                host: "git.example.org".into(),
                again: true,
            },
            "  set it again, if you want it: fjo config set headers 'x-ok: VALUE' --host git.example.org\n  \
             or remove it: fjo config set headers x-ok: --host git.example.org",
        );
        ends(
            WarningFix::RemoveHeader {
                header: "authorization".into(),
                host: "git.example.org".into(),
                again: false,
            },
            "  it cannot be configured. Remove it: fjo config set headers authorization: --host git.example.org",
        );
    }

    /// Bug this prevents: one broken header answered with `config unset headers`, which takes
    /// the working ones (an access proxy's id and secret) with it.
    #[test]
    fn a_broken_header_is_removed_alone() {
        let kind = ErrorKind::ConnectionSetting {
            host: "git.example.org".into(),
            key: InstanceKey::Headers,
            header: Some("x-bad".into()),
            path: None,
            reason: "its value is not a valid header value".into(),
        };
        let text = snap(kind, ctx());
        assert!(!text.contains("config unset headers"), "{text}");
        assert!(text.contains("fjo config set headers x-bad: --host git.example.org"), "{text}");
    }

    /// Bug this prevents: a TLS failure on the host a redirect led to (object storage) blaming
    /// the instance and offering its `ca_file`/`client_cert`, which never reach that host.
    #[test]
    fn a_tls_failure_off_the_instance_names_that_host_and_not_the_instance_settings() {
        for problem in [TlsProblem::UntrustedIssuer, TlsProblem::ClientCertificate] {
            let kind = ErrorKind::TlsElsewhere {
                host: "objects.example.org".into(),
                cause: "x".into(),
                problem,
            };
            let text = snap(kind, ctx());
            assert!(text.contains("objects.example.org"), "{text}");
            assert!(!text.contains("fjo config set"), "{text}");
        }
    }

    #[test]
    fn snapshot_tls_verification_disabled_by_setting() {
        let host = crate::config::HostKey::parse("git.example.org").unwrap();
        insta::assert_snapshot!(snap(
            ErrorKind::TlsVerificationDisabled { source: InsecureSource::Setting { host } },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_connection_setting() {
        insta::assert_snapshot!(snap(
            ErrorKind::ConnectionSetting {
                host: "git.example.org".into(),
                key: InstanceKey::ClientKey,
                header: None,
                path: Some(PathBuf::from("/home/u/key.pem")),
                reason: "the key is encrypted, and rustls needs an unencrypted PEM key; convert \
                         it with: openssl pkey -in key.pem -out key-plain.pem"
                    .into(),
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: an expired OAuth session rendering the personal-access-token advice,
    /// which sends the user to /user/settings/applications to make a token they do not need and
    /// cannot use to fix the thing that broke.
    #[test]
    fn a_rejected_oauth_session_is_told_to_log_in_again_not_to_make_a_token() {
        let kind = ErrorKind::TokenRejected {
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            settings_url: "https://git.example.org/user/settings/applications".into(),
        };

        let mut oauth = ctx();
        oauth.credential_kind = Some(CredentialKind::Oauth2);
        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(oauth) }, Color::Never);
        assert!(text.contains("fjo auth login --host git.example.org --web"), "{text}");
        assert!(!text.contains("create a new token"), "{text}");

        let kind = ErrorKind::TokenRejected {
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            settings_url: "https://git.example.org/user/settings/applications".into(),
        };
        let pat = ctx();
        assert_eq!(pat.credential_kind, Some(CredentialKind::Pat));
        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(pat) }, Color::Never);
        assert!(text.contains("create a new token"), "{text}");
    }

    /// A headline is the one line a user reads first, and it has a house style: lowercase start,
    /// no trailing period, no Rust jargon leaking through a `Debug` impl.
    #[test]
    fn headlines_follow_the_house_style() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let h = headline(&kind);
            assert!(!h.is_empty(), "{name}: empty headline");
            assert!(!h.contains('\n'), "{name}: headline must be one line: {h}");
            assert!(!h.ends_with('.'), "{name}: no trailing period: {h}");
            for jargon in ["Err(", "ErrorKind", "unwrap", "None,", "Some(", "{:?}"] {
                assert!(!h.contains(jargon), "{name}: jargon {jargon:?} in {h}");
            }
        }
    }

    /// All variants must survive the styled path too — an `anstyle` sequence built from a
    /// malformed string would only show up here.
    #[test]
    fn every_variant_also_renders_with_colour() {
        for kind in all_variants() {
            let name = variant_name(&kind);
            let err = Error { kind: Box::new(kind), ctx: Box::new(ctx()) };
            let text = render(&err, Color::Always);
            assert!(text.contains("\u{1b}["), "{name}: no styling emitted");
            assert!(text.contains("what to do:"), "{name}");
        }
    }

    /// Colour must collapse to exactly the plain text, byte for byte, so that piping into a file
    /// or a test harness produces something diffable.
    #[test]
    fn plain_and_styled_renderings_differ_only_in_escape_sequences() {
        let err = Error {
            kind: Box::new(ErrorKind::NoHostConfigured),
            ctx: Box::new(RequestCtx::default()),
        };
        let plain = render(&err, Color::Never);
        let styled = render(&err, Color::Always);
        let stripped: String = strip_ansi(&styled);
        assert_eq!(plain, stripped);
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Facts must never contain a credential. The `token from:` line names *where* the credential
    /// lives, never what it is.
    #[test]
    fn no_rendering_can_contain_a_token() {
        let err = Error {
            kind: Box::new(ErrorKind::TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            }),
            ctx: Box::new(ctx()),
        };
        let text = render(&err, Color::Never);
        assert!(text.contains("the OS keyring, entry fjo:git.example.org"));
        assert!(!text.contains("token abc"), "{text}");
    }

    /// `Display for Error` is the headline, not the essay — log lines and `--json` want one line.
    #[test]
    fn display_is_the_headline_only() {
        let err = Error::new(ErrorKind::Cancelled { after_write: true });
        assert_eq!(err.to_string(), "cancelled");
    }

    /// A command's explanation of a 404 is added to the advice, and changes nothing else: the
    /// kind, the exit code and the request survive, whichever order they were attached in.
    #[test]
    fn a_hint_is_the_last_note_and_keeps_the_kind_and_the_request() {
        let kind = || ErrorKind::ResourceNotFound {
            kind: Resource::Issue,
            id: "42".into(),
            slug: Some(RepoSlug::new("perf3ct", "fjo")),
            org: None,
            server_message: None,
        };
        let hinted = Error::new(kind()).with_ctx(ctx()).with_hint("time tracking may be off.");
        assert_eq!(hinted.exit_code(), 5);
        assert_eq!(hinted.ctx.status, Some(403));
        let text = render(&hinted, Color::Never);
        assert!(text.ends_with("\n  note: time tracking may be off."), "{text}");

        let early = Error::new(kind()).with_hint("time tracking may be off.").with_ctx(ctx());
        assert_eq!(render(&early, Color::Never), text);
    }

    // ---------------------------------------------------------------------- snapshots

    fn snap(kind: ErrorKind, ctx: RequestCtx) -> String {
        render(&Error { kind: Box::new(kind), ctx: Box::new(ctx) }, Color::Never)
    }

    /// One accurate sentence per phase. Bug this prevents: a connect timeout warning that "a
    /// write may have completed" when the connection never opened, so nothing was sent — which
    /// sends the user to check for a change that cannot have happened.
    #[test]
    fn timeout_advice_matches_the_phase() {
        let mut report = String::new();
        for phase in [Phase::Connect, Phase::Send, Phase::Headers, Phase::Body] {
            let kind = ErrorKind::Timeout {
                host: "git.example.org".into(),
                after: Duration::from_secs(30),
                phase,
                stalled: false,
            };
            let text = snap(kind, ctx());
            if phase == Phase::Connect {
                assert!(!text.contains("may have completed"), "{text}");
            }
            report.push_str(&format!("== {phase:?}\n{text}\n"));
        }
        let kind = ErrorKind::Timeout {
            host: "git.example.org".into(),
            after: Duration::from_secs(30),
            phase: Phase::Headers,
            stalled: true,
        };
        report.push_str(&format!("== http_timeout\n{}\n", snap(kind, ctx())));
        insta::assert_snapshot!(report);
    }

    /// The worked example from the plan. This snapshot *is* the specification of the voice: if it
    /// changes, the change was to how the tool feels and wants reviewing as such.
    #[test]
    fn snapshot_insufficient_scope() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: Some(vec!["read:repository".into(), "read:issue".into()]),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_insufficient_scope_with_unknown_scopes() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsufficientScope {
                host: "git.example.org".into(),
                needed: vec!["write:issue".into()],
                have: None,
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_token_rejected() {
        let mut c = ctx();
        c.status = Some(401);
        c.method = Some("GET".into());
        c.path = Some("/api/v1/user".into());
        insta::assert_snapshot!(snap(
            ErrorKind::TokenRejected {
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                settings_url: "https://git.example.org/user/settings/applications".into(),
            },
            c
        ));
    }

    /// Both flavours of 404, side by side, because the whole point is that they read differently.
    #[test]
    fn snapshot_repo_not_found_is_honestly_ambiguous() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: true,
                server_message: None,
            },
            c
        ));
    }

    /// The same variant when the probe never ran — `Client::probe_404(false)`, which every bulk
    /// loop sets, or a probe that failed. The headline must not say the repository could not be
    /// found, because nobody looked; the remedy is the look itself.
    #[test]
    fn snapshot_repo_not_checked_does_not_claim_the_repository_is_missing() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: None,
            },
            c
        ));
    }

    /// Bug this pins: the headline asserting the repository was not found directly above a
    /// `server says:` line about a *branch*, with nothing having checked the repository at all.
    #[test]
    fn an_unchecked_404_does_not_announce_a_missing_repository() {
        let kind = ErrorKind::RepoNotFound {
            slug: "perf3ct/fjo".into(),
            host: "git.example.org".into(),
            login: Some("perf3ct".into()),
            probed: false,
            server_message: Some(
                "could not find 'no-such-branch' to be a commit, branch or tag".into(),
            ),
        };
        let h = headline(&kind);
        assert!(!h.contains("could not find the repository"), "{h}");
        assert!(h.contains("perf3ct/fjo"), "the slug is still named: {h}");

        let text = render(&Error { kind: Box::new(kind), ctx: Box::new(ctx()) }, Color::Never);
        assert!(text.contains("(not checked)"), "{text}");
        // The remedy is the request the probe would have made, spelled out and runnable.
        assert!(text.contains("fjo api repos/perf3ct/fjo"), "{text}");
    }

    #[test]
    fn snapshot_resource_not_found_is_definite() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls/4212".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: "4212".into(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: None,
            },
            c
        ));
    }

    /// The third flavour of 404, and the one that had no rendering of its own: a `POST` to a
    /// collection. There is no identifier in the path, so the diagnostic must not claim one is
    /// wrong — and the server's sentence is the only thing that knows what actually was.
    #[test]
    fn snapshot_resource_not_found_on_a_collection_blames_no_identifier() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            c
        ));
    }

    /// The same shape with a silent server. The remedy must change, not just lose a line: there
    /// is no "message above" to point at.
    #[test]
    fn snapshot_resource_not_found_on_a_collection_without_a_message() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::ResourceNotFound {
                kind: Resource::PullRequest,
                id: String::new(),
                slug: Some(RepoSlug::new("perf3ct", "fjo")),
                org: None,
                server_message: None,
            },
            c
        ));
    }

    /// With the disambiguation probe disabled, the *same* body arrives on `RepoNotFound`. The
    /// server's own sentence has to survive the trip — and it is exactly this pairing that made
    /// the old collapsed wording indefensible: "could not find the repository perf3ct/fjo" sat
    /// one line above a server message about a branch, having checked nothing.
    #[test]
    fn snapshot_repo_not_found_keeps_the_server_message_too() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotFound {
                slug: "perf3ct/fjo".into(),
                host: "git.example.org".into(),
                login: Some("perf3ct".into()),
                probed: false,
                server_message: Some(
                    "could not find 'no-such-branch' to be a commit, branch or tag".into(),
                ),
            },
            c
        ));
    }

    #[test]
    fn snapshot_route_not_found() {
        let mut c = ctx();
        c.path = Some("/api/v1/repos/perf3ct/fjo/actions/runs/12/rerun".into());
        c.status = Some(404);
        insta::assert_snapshot!(snap(
            ErrorKind::RouteNotFound {
                method: "POST".into(),
                path: "/api/v1/repos/perf3ct/fjo/actions/runs/12/rerun".into(),
                instance: Some("forgejo 7.0.0".into()),
            },
            c
        ));
    }

    #[test]
    fn snapshot_conflict_keeps_the_server_message() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls/12/merge".into());
        c.status = Some(409);
        insta::assert_snapshot!(snap(
            ErrorKind::Conflict {
                server_message: "The pull request is not mergeable: base branch has been updated"
                    .into(),
            },
            c
        ));
    }

    #[test]
    fn snapshot_validation() {
        let mut c = ctx();
        c.status = Some(422);
        insta::assert_snapshot!(snap(
            ErrorKind::Validation {
                status: 422,
                fields: vec![
                    FieldError { field: Some("title".into()), message: "can't be blank".into() },
                    FieldError {
                        field: Some("assignees".into()),
                        message: "user does not exist [name: nope]".into()
                    },
                ],
                server_message: None,
            },
            c
        ));
    }

    #[test]
    fn snapshot_quota_exceeded() {
        let mut c = ctx();
        c.path = Some("/api/v1/repos/perf3ct/fjo/releases/12/assets".into());
        c.status = Some(413);
        insta::assert_snapshot!(snap(
            ErrorKind::QuotaExceeded {
                server_message: "quota exceeded for size:assets".into(),
                uploading: Some("fjo-v1.2.3-linux.tar.gz".into()),
            },
            c
        ));
    }

    #[test]
    fn snapshot_archived() {
        let mut c = ctx();
        c.status = Some(423);
        insta::assert_snapshot!(snap(
            ErrorKind::Archived { slug: "perf3ct/fjo".into(), host: "git.example.org".into() },
            c
        ));
    }

    #[test]
    fn snapshot_state_conflict_from_a_405() {
        let mut c = ctx();
        c.method = Some("POST".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls/4212/merge".into());
        c.status = Some(405);
        insta::assert_snapshot!(snap(
            ErrorKind::StateConflict {
                resource: Some("pull request 4212".into()),
                state: None,
                server_message: "The head branch is behind the base branch".into(),
            },
            c
        ));
    }

    /// Bug this prevents: a failed download from the web root (a release asset) offered
    /// `fjo api o/r/releases/download/…`, which `fjo api` sends under `/api/v1/`, to a route
    /// that does not exist there. A path outside the API prefix gets prose and no command; one
    /// under it, on a subpath install too, keeps its read-back.
    #[test]
    fn a_web_route_gets_no_fjo_api_read_back() {
        let at = |path: &str| RequestCtx {
            path: Some(path.into()),
            method: Some("GET".into()),
            ..RequestCtx::default()
        };
        let unexpected =
            || ErrorKind::UnexpectedStatus { status: 418, body_excerpt: String::new() };
        let pages = || ErrorKind::PaginationDidNotTerminate { pages: 3, items: 9 };
        for kind in [unexpected(), pages()] {
            let err = Error::new(kind).with_ctx(at("/o/r/releases/download/v1/x.tgz"));
            let text = render(&err, Color::Never);
            assert!(!text.contains("fjo api"), "{text}");
        }
        let text = render(&Error::new(unexpected()).with_ctx(at("/o/r/raw/x")), Color::Never);
        assert!(text.contains("check the resource in the web interface"), "{text}");
        let text = render(
            &Error::new(unexpected()).with_ctx(at("/forgejo/api/v1/repos/o/r")),
            Color::Never,
        );
        assert!(text.contains("fjo api repos/o/r -i"), "{text}");
    }

    /// Bug this prevents: an unexpected status with no request to read back suggesting
    /// `fjo repo view o/r -i`, a flag `repo view` does not take. `-i` goes on a `fjo api` read
    /// alone.
    #[test]
    fn i_is_added_to_a_fjo_api_read_and_never_to_repo_view() {
        let unsent = RequestCtx { path: None, method: None, status: None, ..ctx() };
        let kind = || ErrorKind::UnexpectedStatus { status: 418, body_excerpt: String::new() };
        let text = render(&Error::new(kind()).with_ctx(unsent), Color::Never);
        assert!(text.contains("repo view"), "{text}");
        assert!(!text.contains(" -i"), "{text}");
        let text = render(&Error::new(kind()).with_ctx(ctx()), Color::Never);
        assert!(text.contains("fjo api repos/perf3ct/fjo/issues -i"), "{text}");
    }

    /// The porcelain shape: the command already knew the state, so there is no server message and
    /// the headline says the state outright.
    #[test]
    fn snapshot_state_conflict_known_locally() {
        insta::assert_snapshot!(snap(
            ErrorKind::StateConflict {
                resource: Some("pull request 4212".into()),
                state: Some("closed".into()),
                server_message: String::new(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_checks_pending() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/commits/abc123/status".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                pending: vec!["build / test (pull_request)".into(), "lint".into()],
            },
            c
        ));
    }

    /// The counterpart to `snapshot_checks_pending`, and the point of the pair: pending says
    /// "wait", failed says "here is the log". Neither invents a remedy the other's shape lacks.
    #[test]
    fn snapshot_checks_failed() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/commits/abc123/status".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![
                    FailedCheck::new(
                        "build / test (pull_request)",
                        Some("https://ci.example.org/runs/9".into())
                    ),
                    FailedCheck::new("lint", None),
                ],
            },
            c
        ));
    }

    /// Bug this prevents: `commit: ad` for branch `ad` whose tip is `ad41…`, hiding which commit
    /// the checks were on, and `commit: F36D1A7 (f36d1a7)` for an id typed in capitals. The full
    /// id shows unless the revision is that id, in any case.
    #[test]
    fn the_commit_fact_shows_the_full_id_unless_the_revision_is_it() {
        let sha: crate::types::CommitSha =
            "ad41a7c0ffee0ddba11f00dfeedface0b5e55ed0".parse().expect("a full id");
        let fact = |rev: &str| {
            let subject = CheckSubject::Commit { rev: rev.into(), sha: sha.clone() };
            let text = snap(
                ErrorKind::ChecksFailed { repo: None, subject, failed: vec![] },
                RequestCtx::default(),
            );
            text.lines().find(|l| l.trim_start().starts_with("commit:")).unwrap_or("").to_owned()
        };
        assert!(fact("ad").contains(&format!("ad ({sha})")));
        assert!(fact("AD41A7").contains(&format!("AD41A7 ({sha})")));
        let upper = sha.as_str().to_ascii_uppercase();
        let shown = fact(&upper);
        assert!(shown.contains(&upper) && !shown.contains('('), "{shown}");
    }

    /// A commit's checks: the advice re-runs `fjo commit status`, offers no automatic merge
    /// (there is no pull request to merge), and points `fjo ci` at the commit, not the branch.
    #[test]
    fn snapshot_checks_on_a_commit() {
        let sha: crate::types::CommitSha =
            "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a full id");
        let subject = CheckSubject::Commit { rev: "main".into(), sha };
        let pending = snap(
            ErrorKind::ChecksPending {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                subject: subject.clone(),
                pending: vec!["lint".into()],
            },
            RequestCtx::default(),
        );
        let failed = snap(
            ErrorKind::ChecksFailed {
                repo: None,
                subject,
                failed: vec![FailedCheck::new("lint", None)],
            },
            RequestCtx::default(),
        );
        insta::assert_snapshot!(format!("{pending}\n----\n{failed}"));
    }

    /// The whole reason this is not `Usage`: every check here published a URL and none of them
    /// is a Forgejo Actions run id, so the advice points at the URLs.
    #[test]
    fn snapshot_checks_failed_with_no_urls_does_not_offer_one() {
        insta::assert_snapshot!(snap(
            ErrorKind::ChecksFailed {
                repo: None,
                subject: CheckSubject::PullRequest { index: "4212".into() },
                failed: vec![FailedCheck::new("lint", None)],
            },
            RequestCtx::default()
        ));
    }

    /// An AGit refusal, which used to render as a multi-line `Usage` headline. The diagnosis is
    /// now a fact and the remedy is in the "what to do" block, where the three-part shape puts it.
    #[test]
    fn snapshot_agit_refused_needs_a_force_push() {
        insta::assert_snapshot!(snap(
            ErrorKind::AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::ForcePush,
                stderr: "remote: Gitea: user does not have permission\n\
                     ! [remote rejected] HEAD -> refs/for/main/fix-parser (non-fast-forward)"
                    .into(),
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: a target pasted back being read as a flag.
    #[test]
    fn a_failed_target_that_starts_with_a_dash_comes_after_a_double_dash() {
        let why = || crate::error::StepFailure::from("no");
        let text = snap(
            ErrorKind::TargetsFailed {
                phase: TargetsPhase::Act,
                failed: vec![("-x".into(), why()), ("b c".into(), why())],
                total: 3,
                retry: vec![],
            },
            RequestCtx::default(),
        );
        assert!(text.contains("-- -x 'b c'"), "{text}");
    }

    /// Several targets, two failed while acting: each reason on its own line under the
    /// headline's count, and a retry that names only the failed targets, because the rest are
    /// already done. Without a command to name, the targets are named, quoted for a shell.
    #[test]
    fn snapshot_targets_failed_lists_each_failure_and_retries_only_those() {
        insta::assert_snapshot!(snap(
            ErrorKind::TargetsFailed {
                phase: TargetsPhase::Act,
                failed: vec![
                    (
                        "4".into(),
                        crate::error::StepFailure::from("issue #4 was not found in perf3ct/fjo")
                    ),
                    (
                        "#7".into(),
                        crate::error::StepFailure {
                            reason: "the server rejected the values in this request (HTTP 422)"
                                .into(),
                            server_message: Some("issue is locked".into()),
                            request: Some("DELETE /api/v1/repos/perf3ct/fjo/issues/7".into()),
                            hint: Some("unlock it with `fjo issue unlock 7`".into()),
                            ..crate::error::StepFailure::from("")
                        }
                    ),
                ],
                total: 3,
                retry: vec![],
            },
            RequestCtx::default()
        ));
        insta::assert_snapshot!(
            "targets_failed_act_with_its_command",
            snap(
                ErrorKind::TargetsFailed {
                    phase: TargetsPhase::Act,
                    failed: vec![(
                        "4".into(),
                        crate::error::StepFailure::from(
                            "the server answered 403: permission denied"
                        )
                    )],
                    total: 3,
                    retry: vec![Command::new("issue delete 4")],
                },
                RequestCtx { instance: Some("git.example.org".into()), ..RequestCtx::default() }
            )
        );
    }

    /// Bug this prevents: a target that is partly done named for the command again, which would
    /// fail on what it has already done (a release that is deleted, its tag not).
    #[test]
    fn a_target_partly_done_is_finished_rather_than_run_again() {
        let partly = |tag: &str| {
            let retry = Command::new("api -X DELETE").operand(&format!("repos/o/r/tags/{tag}"));
            let failed = vec![(format!("delete the tag {tag}"), "HTTP 403".into())];
            let what = format!("release {tag} was deleted");
            let retry = vec![retry.into()];
            let e = Error::new(ErrorKind::PartlyDone { what, done: vec![], failed, retry });
            (tag.to_owned(), crate::error::StepFailure::from(&e))
        };
        let whole = |tag: &str| (tag.to_owned(), "HTTP 409".into());
        let said = |failed| {
            let phase = TargetsPhase::Act;
            let kind = ErrorKind::TargetsFailed { phase, failed, total: 4, retry: vec![] };
            let text = render(&Error::new(kind), Color::Never);
            text.split_once("what to do:\n").expect("advice").1.to_owned()
        };
        assert_eq!(
            said(vec![partly("v1"), partly("v2")]),
            "  the other targets are done. Fix what each failure names, then run:\n  \
             1. fjo api -X DELETE repos/o/r/tags/v1\n  2. fjo api -X DELETE repos/o/r/tags/v2"
        );
        assert_eq!(
            said(vec![partly("v1"), whole("v3")]),
            "  the other targets are done. Fix what each failure names, then run the command\n  \
             again naming only these targets:\n    v3\n  the rest was done in part. Finish it with:\n  \
             1. fjo api -X DELETE repos/o/r/tags/v1"
        );
    }

    /// Bug this prevents: `issue delete 1 2 3` with 2 missing advising a rerun of only `2`, so 1
    /// and 3, which passed their check but were never deleted because nothing is changed after
    /// a failed check, would never be deleted. A failed check retries the whole command.
    #[test]
    fn snapshot_a_failed_check_retries_the_whole_command() {
        insta::assert_snapshot!(snap(
            ErrorKind::TargetsFailed {
                phase: TargetsPhase::Check,
                failed: vec![(
                    "2".into(),
                    crate::error::StepFailure::from("issue #2 was not found in perf3ct/fjo")
                )],
                total: 3,
                retry: vec![Command::new("issue delete 1 2 3")],
            },
            RequestCtx { instance: Some("git.example.org".into()), ..RequestCtx::default() }
        ));
        insta::assert_snapshot!(
            "targets_failed_check_without_a_command",
            snap(
                ErrorKind::TargetsFailed {
                    phase: TargetsPhase::Check,
                    failed: vec![(
                        "2".into(),
                        crate::error::StepFailure::from("issue #2 was not found in perf3ct/fjo")
                    )],
                    total: 3,
                    retry: vec![],
                },
                RequestCtx::default()
            )
        );
    }

    /// The main write done, a later step failed: what ran, what failed, and the commands that
    /// finish the job, in order.
    #[test]
    fn snapshot_partly_done_lists_the_steps_and_the_retries_in_order() {
        insta::assert_snapshot!(snap(
            ErrorKind::PartlyDone {
                what: "acme/x was created".into(),
                done: vec!["clone it into x".into()],
                failed: vec![
                    (
                        "give team devs access".into(),
                        crate::error::StepFailure {
                            reason: "permission denied (HTTP 403)".into(),
                            server_message: Some("must be an owner".into()),
                            request: Some("PUT /api/v1/teams/7/repos/acme/x".into()),
                            hint: Some("the team needs an owner to grant it".into()),
                            exit: 4,
                            ..crate::error::StepFailure::from("")
                        },
                    ),
                    ("add remote origin in /src/x".into(), "origin points elsewhere".into()),
                ],
                retry: vec![
                    Command::new("raw repo add-team acme x devs").into(),
                    Carried::Other(
                        "git -C /src/x remote set-url origin https://h/acme/x.git".into()
                    ),
                    Carried::Other("git -C /src/x push -u origin HEAD".into()),
                ],
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: a step stopped by a token without the scope, or a session that is not
    /// there, reported as `403` and a command to repeat, without what the same error says when
    /// it is a command's own: which scope, where to make the token, how to sign in. What would
    /// run the whole command again is left out, since that repeats what was done.
    #[test]
    fn a_partly_done_command_says_what_its_failed_step_needs() {
        let report = |kind, ctx| {
            let e = Error::new(kind).with_ctx(ctx).on_instance("git.example.org");
            let why = crate::error::StepFailure::with_remedy(&e);
            let partly = ErrorKind::PartlyDone {
                what: "#5 was closed".into(),
                done: vec![],
                failed: vec![("delete branch fix".into(), why)],
                retry: vec![Command::new("api -X DELETE repos/o/r/branches/fix").into()],
            };
            snap(partly, RequestCtx::default())
        };
        let host = || "git.example.org".to_owned();
        let scope = ErrorKind::InsufficientScope {
            host: host(),
            needed: vec!["write:repository".into()],
            have: None,
            settings_url: "https://git.example.org/user/settings/applications".into(),
        };
        insta::assert_snapshot!(report(scope, ctx()));

        let git = ErrorKind::GitFailed {
            command: "git push -u origin HEAD".into(),
            stderr: "fatal: Authentication failed".into(),
            status: Some(128),
            redirects_off: None,
        };
        for (kind, says) in [
            (
                ErrorKind::WebSessionMissing { host: host() },
                "--host git.example.org --with-password",
            ),
            (git, "fjo auth setup-git"),
            (ErrorKind::TwoFactorRequired { host: host() }, "fjo auth login"),
            (ErrorKind::SignatureNotAccepted { host: host(), login: None }, "fjo auth login"),
            (ErrorKind::RateLimited { host: host(), retry_after: None }, "sleep 60"),
            (ErrorKind::Archived { slug: "o/r".into(), host: host() }, "1. unarchive it at"),
        ] {
            let out = report(kind, ctx());
            let (remedy, retry) = out.split_once("finish the rest with:").expect("the retry");
            assert!(remedy.contains(says), "{out}");
            assert!(retry.contains("1. fjo api -X DELETE"), "{out}");
            assert!(!out.contains("again") && !remedy.contains("run Git directly"), "{out}");
        }
    }

    /// Each refusal of a password with its own way out, none of them a new password or token when
    /// the account can have neither.
    #[test]
    fn a_refused_password_says_what_to_do_instead() {
        let host = || "git.example.org".to_owned();
        let refused = |reason, says: Option<&str>| ErrorKind::BasicAuthRefused {
            host: host(),
            reason,
            server_message: says.map(str::to_owned),
        };
        let kinds = [
            refused(BasicRefusal::NotAccepted, Some("user is not allowed login [name: ada]")),
            refused(BasicRefusal::InvalidOtp, None),
            refused(BasicRefusal::SecurityKeyEnrolled, None),
            refused(BasicRefusal::Disabled, None),
            ErrorKind::PasswordRequired { host: host() },
        ];
        let ctx = || RequestCtx {
            web_root: Some("https://git.example.org".into()),
            ..RequestCtx::default()
        };
        let mut out: Vec<String> = kinds
            .into_iter()
            .map(|k| render(&Error { kind: Box::new(k), ctx: Box::new(ctx()) }, Color::Never))
            .collect();
        let ctx = RequestCtx { path: Some("/api/v1/user/keys".into()), ..ctx() };
        let keys = ErrorKind::PasswordRequired { host: host() };
        let e = Error { kind: Box::new(keys), ctx: Box::new(ctx) };
        out.push(render(&e, Color::Never));
        insta::assert_snapshot!(out.join("\n"));
    }

    /// Bug this prevents: a signing login told to make a token, or to give one a scope, or a
    /// remedy that does not paste.
    #[test]
    fn a_signing_login_is_told_about_its_key() {
        let host = || "git.example.org".to_owned();
        let failures = [
            SignFailure::AgentUnavailable,
            SignFailure::AgentUnsupported,
            SignFailure::AgentRefused,
            SignFailure::AgentNoAnswer,
            SignFailure::AgentTooSlow,
            SignFailure::AgentNoRsaSha512,
            SignFailure::KeyNotInAgent,
            SignFailure::AgentKeyAmbiguous(vec!["SHA256:first".into(), "SHA256:second".into()]),
            SignFailure::EncryptedKeyNoPrompt,
            SignFailure::UnsupportedKeyType("ecdsa-sha2-nistp256".into()),
            SignFailure::RsaFile,
            SignFailure::Unreadable("the passphrase is wrong".into()),
        ];
        let mut kinds: Vec<ErrorKind> = failures
            .into_iter()
            .map(|failure| ErrorKind::SshSigning {
                host: host(),
                key: "/home/me/my keys/id".into(),
                failure,
            })
            .collect();
        kinds.push(ErrorKind::SignatureClock { host: host(), ahead_secs: -45 });
        kinds.push(ErrorKind::SignatureNotAccepted { host: host(), login: Some("me".into()) });
        kinds.push(ErrorKind::RepoNotFound {
            slug: "o/r".into(),
            host: host(),
            login: Some("me".into()),
            server_message: None,
            probed: true,
        });
        let ctx = || RequestCtx {
            credential_kind: Some(CredentialKind::SshSignature),
            web_root: Some("https://git.example.org".into()),
            ..RequestCtx::default()
        };
        let out: Vec<String> = kinds
            .into_iter()
            .map(|k| render(&Error { kind: Box::new(k), ctx: Box::new(ctx()) }, Color::Never))
            .collect();
        insta::assert_snapshot!(out.join("\n"));
    }

    /// The refusal nothing on the client side can fix, which is exactly why exit 2 was wrong:
    /// no command line could have avoided this.
    #[test]
    fn snapshot_agit_refused_without_push_options() {
        insta::assert_snapshot!(snap(
            ErrorKind::AgitRefused {
                refspec: "HEAD:refs/for/main/fix-parser".into(),
                remedy: AgitRemedy::PushOptionsDisabled,
                stderr: "fatal: the receiving end does not support push options".into(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_run_failed() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/actions/runs/918".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::RunFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                run: "918".into(),
                conclusion: "failure".into(),
                failed_jobs: vec!["test (ubuntu-latest)".into()],
                url: Some("https://git.example.org/perf3ct/fjo/actions/runs/918".into()),
            },
            c
        ));
    }

    /// `run watch --expect-head` on a run of another commit: both commits named, and the way to
    /// the right run.
    #[test]
    fn snapshot_run_head_mismatch() {
        let out = snap(
            ErrorKind::RunHeadMismatch {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                run: "918".into(),
                run_sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"
                    .parse()
                    .expect("a whole commit id"),
                expected: "0000000c0ffee0ddba11f00dfeedface0b5e55ed"
                    .parse()
                    .expect("a whole commit id"),
            },
            RequestCtx::default(),
        );
        assert!(
            out.contains(
                "fjo run list --commit 0000000c0ffee0ddba11f00dfeedface0b5e55ed -R perf3ct/fjo"
            ),
            "{out}"
        );
        insta::assert_snapshot!(out);
    }

    /// A red commit with two failed workflows: the headline counts them, each is a fact with its
    /// run id and failed jobs, and the advice is `fjo ci logs` with the target the user gave,
    /// pasted back verbatim, then `fjo ci rerun` with the same target.
    #[test]
    fn snapshot_ci_failed() {
        insta::assert_snapshot!(snap(
            ErrorKind::CiFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("2626".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                failed: vec![
                    FailedRun::new(
                        6442,
                        "ci.yml",
                        "failure",
                        vec!["Fast Checks (fmt + static lints)".into(), "Build - workspace".into()],
                        Some("https://git.example.org/perf3ct/fjo/actions/runs/6442".into()),
                    ),
                    FailedRun::new(6445, "release.yml", "cancelled", vec![], None),
                ],
            },
            RequestCtx::default()
        ));
    }

    /// "Here": `fjo ci` with no positional. Bug this prevents: advice reading `fjo ci logs  -R …`
    /// or `fjo ci logs None`, either of which is a different command from the one that failed.
    #[test]
    fn snapshot_ci_failed_here_omits_the_target() {
        let out = snap(
            ErrorKind::CiFailed {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                failed: vec![FailedRun::new(6442, "ci.yml", "failure", vec![], None)],
            },
            RequestCtx::default(),
        );
        assert!(out.contains("1. fjo ci logs  ("), "{out}");
        assert!(out.contains("2. fjo ci rerun  ("), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: `fjo ci -W ci.yml` failing and advising a `fjo ci rerun` without the
    /// filter, which would rerun every failed workflow of the commit rather than the one shown.
    #[test]
    fn ci_advice_keeps_the_workflow_filter() {
        let failed = snap(
            ErrorKind::CiFailed {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("2626".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: Some("ci.yml".into()),
                failed: vec![FailedRun::new(6442, "ci.yml", "failure", vec![], None)],
            },
            RequestCtx::default(),
        );
        assert!(failed.contains("1. fjo ci logs 2626 -R perf3ct/fjo -W ci.yml  ("), "{failed}");
        assert!(failed.contains("2. fjo ci rerun 2626 -R perf3ct/fjo -W ci.yml  ("), "{failed}");
        let pending = snap(
            ErrorKind::CiPending {
                repo: None,
                target: None,
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: Some("ci.yml".into()),
                pending: vec!["ci.yml".into()],
            },
            RequestCtx::default(),
        );
        assert!(pending.contains("fjo ci watch -W ci.yml"), "{pending}");
    }

    /// Pending says "wait" and names the watch command, never logs or a rerun.
    #[test]
    fn snapshot_ci_pending() {
        let out = snap(
            ErrorKind::CiPending {
                repo: Some(RepoSlug::new("perf3ct", "fjo").into()),
                target: Some("main".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
                pending: vec!["ci.yml".into(), "claude-code-review.yml".into()],
            },
            RequestCtx::default(),
        );
        assert!(out.contains("fjo ci watch main -R perf3ct/fjo"), "{out}");
        assert!(!out.contains("fjo ci logs"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Giving up on a commit without a run says so, and offers the same watch with more time.
    #[test]
    fn snapshot_ci_no_runs() {
        let out = snap(
            ErrorKind::CiNoRuns {
                repo: None,
                target: Some("feature/x".into()),
                sha: "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed".parse().expect("a whole commit id"),
                workflow: None,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("fjo ci watch feature/x --appear-timeout 300"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// A wait that reached its deadline: the headline says what and for how long, in the
    /// duration grammar, and the remedy is the command that resumes it.
    #[test]
    fn snapshot_still_pending() {
        let out = snap(
            ErrorKind::StillPending {
                what: "the first check".into(),
                waited: Duration::from_secs(3_900),
                failed: None,
                resume: Command::new("notification watch --timeout 1h5m"),
            },
            RequestCtx::default(),
        );
        assert!(out.contains("the first check is still pending after 1h5m"), "{out}");
        assert!(out.contains("fjo notification watch --timeout 1h5m"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: "nothing has failed yet" said of a wait whose every request failed.
    #[test]
    fn a_wait_that_only_saw_failures_names_the_last_one() {
        let e = Error::new(ErrorKind::StillPending {
            what: "the first check".into(),
            waited: Duration::from_secs(60),
            failed: Some("server error (HTTP 503)".into()),
            resume: Command::new("notification watch --timeout 2m"),
        });
        assert_eq!(
            error_headline(&e),
            "the first check is still pending after 1m; the latest request failed: server error \
             (HTTP 503)"
        );
        let out = render(&e, Color::Never);
        assert!(!out.contains("nothing has failed"), "{out}");
        assert!(out.contains("fjo notification watch --timeout 2m"), "{out}");
        assert_eq!(e.exit_code(), 8);
    }

    #[test]
    fn a_span_is_written_as_a_duration_flag_takes_it() {
        let secs = |n| span(Duration::from_secs(n));
        assert_eq!(secs(0), "0s");
        assert_eq!(secs(45), "45s");
        assert_eq!(secs(600), "10m");
        assert_eq!(secs(5_400), "1h30m");
        assert_eq!(secs(7_205), "2h5s");
    }

    /// A [`Command`] keeps its flags before the `--` that ends them and its operands after it, so
    /// a flag or a host added later never lands among the operands, and an operand that itself
    /// contains ` -- ` stays one quoted word.
    #[test]
    fn a_command_keeps_flags_before_its_operands() {
        let slug = RepoSlug::new("o", "r");
        let dashed = command_with("ci logs", &["-wip"], None, Some(&slug))
            .flag("--all")
            .with_host("h.example");
        assert_eq!(dashed.to_string(), "fjo ci logs --host h.example -R o/r --all -- -wip");
        let quoted = command_with("release view", &["v1 -- beta"], None, None).with_host("h");
        assert_eq!(quoted.to_string(), "fjo release view 'v1 -- beta' --host h");
        assert!(quoted.has_host());
        assert_eq!(
            quoted.clone().with_host("other").to_string(),
            "fjo release view 'v1 -- beta' --host other"
        );
        let flags = Command::new("run view 6442").flags(["--log-failed", "--verbose"]);
        assert_eq!(flags.to_string(), "fjo run view 6442 --log-failed --verbose");
        assert!(!flags.has_host());
    }

    /// Bug this prevents: a hint carrying a value the user named as `--head -x`, which a pasted
    /// command reads as `--head` with no value and a flag `-x`. A value that starts with `-` is
    /// joined to its flag with `=`; any value is quoted where a shell would split it.
    #[test]
    fn a_flag_value_that_starts_with_a_dash_is_joined_to_its_flag() {
        let at = |value: &str| {
            command_with("pr list", &[], Some("h"), None).flag_value("--head", value).to_string()
        };
        assert_eq!(at("feature"), "fjo pr list --host h --head feature");
        assert_eq!(at("a b"), "fjo pr list --host h --head 'a b'");
        assert_eq!(at("-x"), "fjo pr list --host h --head=-x");
        assert_eq!(at("-x y"), "fjo pr list --host h --head='-x y'");
        assert_eq!(at(""), "fjo pr list --host h --head ''");
        // Before the `--` that ends the flags, like any flag.
        let dashed = command_with("ci", &["-wip"], None, None).flag_value("-R", "-o/r");
        assert_eq!(dashed.to_string(), "fjo ci -R=-o/r -- -wip");
        // The repository a command is about is such a value too.
        let slug = RepoSlug::new("-o", "r");
        assert_eq!(command_with("ci", &[], None, Some(&slug)).to_string(), "fjo ci -R=-o/r");
        assert_eq!(command("ci", Some("h"), Some(&slug)), "fjo ci --host h -R=-o/r");
    }

    /// A wait that reached its deadline: the headline says what and for how long, in the
    /// duration grammar, and the remedy is the command that resumes it.
    /// Every line of git's stderr survives, one physical line each.
    #[test]
    fn snapshot_git_failed_keeps_every_line_of_stderr() {
        insta::assert_snapshot!(snap(
            ErrorKind::GitFailed {
                command: "git push origin HEAD:refs/for/main/my-topic".into(),
                stderr: "remote: Permission to perf3ct/fjo.git denied.\nfatal: unable to access 'https://git.example.org/perf3ct/fjo.git/': The requested URL returned error: 403"
                    .into(),
                status: Some(128),
                redirects_off: None,
            },
            RequestCtx::default()
        ));
    }

    /// `fetch` prints straight to the terminal, so there are no words of git's to go with this.
    #[test]
    fn snapshot_git_failed_with_certificate_checks_off() {
        insta::assert_snapshot!(snap(
            ErrorKind::GitFailed {
                command: "git fetch origin".into(),
                stderr: String::new(),
                status: Some(128),
                redirects_off: Some(RedirectsOff::Unverified),
            },
            RequestCtx::default()
        ));
    }

    /// With a CA or client certificate of the instance's own, the reason is another one, and it is
    /// not that checks are off.
    #[test]
    fn a_git_failure_under_the_instances_own_tls_says_why_redirects_are_refused() {
        let kind = ErrorKind::GitFailed {
            command: "git fetch origin".into(),
            stderr: String::new(),
            status: Some(128),
            redirects_off: Some(RedirectsOff::OwnTls),
        };
        let text = snap(kind, RequestCtx::default());
        assert!(text.contains("ca_file and client_cert are for it alone"), "{text}");
        assert!(!text.contains("checks are off"), "{text}");
    }

    /// The wording here is a contract with `http::paginate`'s rule-(f) test, which asserts on
    /// this rendering rather than on the variant.
    #[test]
    fn snapshot_pagination_did_not_terminate() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/issues".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 500_000 },
            c
        ));
    }

    /// The case that cost a round trip through CI: the port was right and the advice said to
    /// change it. A plain-HTTP instance on a container or LAN address hits this every time,
    /// because `scheme_for` assumes https for anything that is not loopback.
    #[test]
    fn snapshot_connect_to_a_plaintext_server() {
        insta::assert_snapshot!(snap(
            ErrorKind::Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            RequestCtx {
                host: Some("172.17.0.1".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/repos/fjotest/agit".into()),
                ..Default::default()
            },
        ));
    }

    /// Bug this prevents: a server that wants a client certificate (mutual TLS) reported as an
    /// expired or mismatched *server* certificate, with advice to renew it. The remedy is about
    /// the certificate this end did not present, and the command shows what the server asks for.
    #[test]
    fn a_missing_client_certificate_is_not_the_servers_certificate() {
        let out = snap(
            ErrorKind::Tls {
                host: "git.example.org".into(),
                cause: "received fatal alert: CertificateRequired".into(),
                problem: TlsProblem::ClientCertificate,
            },
            RequestCtx::default(),
        );
        assert!(out.contains("client certificate"), "{out}");
        assert!(!out.contains("renew"), "{out}");
        assert!(out.contains("Acceptable client certificate CA names"), "{out}");
        // Bug this prevents: steps that read "see which authorities the server takes client
        // certificates from" and "a proxy that presents it", with no "it" to present.
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: a first login to an instance behind a private CA told to run
    /// `config set ca_file … --host H`, which refuses a host that has no login yet.
    #[test]
    fn a_login_is_told_the_flag_not_the_setting() {
        for (problem, flag, setting) in [
            (TlsProblem::UntrustedIssuer, "--ca-file /path/to/ca.pem", "config set ca_file"),
            (
                TlsProblem::ClientCertificate,
                "--client-cert /path/to/cert.pem",
                "config set client_cert",
            ),
        ] {
            let kind = || ErrorKind::Tls { host: "h.test".into(), cause: "x".into(), problem };
            let said = snap(kind(), RequestCtx::default());
            assert!(said.contains(setting) && !said.contains(flag), "{said}");
            let logging_in = RequestCtx { logging_in: true, ..RequestCtx::default() };
            let said = snap(kind(), logging_in);
            assert!(said.contains(flag) && !said.contains(setting), "{said}");
        }
    }

    /// The two branches must not converge: telling someone to check the port when the port is
    /// correct is the failure this split exists to prevent.
    #[test]
    fn a_plaintext_connect_does_not_blame_the_port() {
        let plain = snap(
            ErrorKind::Tls {
                host: "172.17.0.1:39683".into(),
                cause: "received corrupt message of type InvalidContentType".into(),
                problem: TlsProblem::Plaintext,
            },
            RequestCtx::default(),
        );
        assert!(plain.contains("http://172.17.0.1:39683"), "{plain}");
        assert!(!plain.contains(":3000"), "must not suggest a different port:\n{plain}");

        let refused = snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            RequestCtx::default(),
        );
        assert!(refused.contains("the connection failed"), "{refused}");
    }

    /// Bug this prevents: the advice for a refused connection asserting `https://` whatever the
    /// request actually used, and then suggesting a re-login with a bare `<host>:3000`.
    ///
    /// For a plain-HTTP instance on a private address the first is merely wrong — it sends the
    /// reader to curl a URL the server does not serve. The second is worse: a bare host makes
    /// `config::hosts::scheme_for` guess https for anything that is not loopback, so a reader
    /// who followed it would arrive at the *plaintext* failure the sibling branch above exists
    /// to explain. Two remedies, each walking the reader into the other's error.
    ///
    /// The renderer must repeat the scheme it was handed rather than choose one.
    #[test]
    fn a_refused_connect_repeats_the_scheme_the_request_used() {
        let http = snap(
            ErrorKind::Connect {
                host: "192.168.1.5".into(),
                port: 8080,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "http".into(),
            },
            RequestCtx::default(),
        );
        assert!(
            !http.contains("https://"),
            "the request was plain HTTP; no part of the advice may switch the reader to \
             https:\n{http}"
        );
        assert!(http.contains("http://192.168.1.5:8080/api/v1/version"), "{http}");
        assert!(
            http.contains("--host http://192.168.1.5:3000"),
            "the login suggestion has to carry the scheme, or scheme_for guesses https for this \
             non-loopback host and the reader lands in the plaintext branch:\n{http}"
        );

        // And https is still https: the fix is to repeat the scheme, not to prefer http.
        let https = snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "connection refused".into(),
                scheme: "https".into(),
            },
            RequestCtx::default(),
        );
        assert!(https.contains("https://git.example.org"), "{https}");
        assert!(!https.contains("http://git.example.org"), "{https}");
    }

    /// Bug this prevents: "nothing was changed" and a new password advised for a page that was
    /// only read and led somewhere ordinary, and `-R new/name` advised to someone who typed a
    /// URL, which that contradicts.
    #[test]
    fn a_redirect_is_answered_by_where_it_leads_and_what_was_asked() {
        let said = |method: &str, answer| {
            let at = RequestCtx {
                method: Some(method.into()),
                web_root: Some("http://h:3000/f".into()),
                ..RequestCtx::default()
            };
            snap(ErrorKind::WebRefused { path: "o/r/issues/3".into(), status: 303, answer }, at)
        };
        let to = |to: &str, account| WebAnswer::Redirected { to: to.into(), account };
        let read = said("GET", to("/o/r", false));
        assert!(read.contains("nothing was read"), "{read}");
        assert!(read.contains("http://h:3000/f/o/r/issues/3"), "{read}");
        assert!(!read.contains("password") && !read.contains("changed"), "{read}");
        let account = said("POST", to("/user/settings/change_password", true));
        assert!(account.contains("nothing was changed"), "{account}");
        assert!(account.contains("--with-password"), "{account}");

        let moved = |by_url| {
            said("POST", WebAnswer::Moved { from: "o/r".into(), to: "n/m".into(), by_url })
        };
        assert!(moved(false).contains("-R n/m"), "{}", moved(false));
        assert!(!moved(true).contains("-R"), "{}", moved(true));
        assert!(moved(true).contains("n/m in place of o/r in the URL"), "{}", moved(true));
    }

    /// Bug this prevents: every remedy that names the instance writing `--host [::1]:3000`, which
    /// zsh takes for a glob and refuses to run.
    #[test]
    fn an_ipv6_host_is_quoted_in_every_command() {
        let host = || "[::1]:3000".to_owned();
        let at = |web: &str| RequestCtx {
            host: Some(host()),
            web_root: Some(web.into()),
            ..RequestCtx::default()
        };
        let connect = |port| ErrorKind::Connect {
            host: "[::1]".into(),
            port,
            cause: "connection refused".into(),
            scheme: "http".into(),
        };
        let tls = |problem| ErrorKind::Tls { host: host(), cause: "failed".into(), problem };
        let kinds = [
            connect(3000),
            tls(TlsProblem::Plaintext),
            tls(TlsProblem::Certificate),
            tls(TlsProblem::ClientCertificate),
            ErrorKind::UnknownHost { given: host(), known: vec![] },
            ErrorKind::NotAuthenticated { host: host() },
            ErrorKind::WebSessionMissing { host: host() },
            ErrorKind::WebSessionExpired { host: host() },
            ErrorKind::TokenRejected {
                host: host(),
                login: None,
                settings_url: "http://[::1]:3000/user/settings/applications".into(),
            },
        ];
        for kind in kinds {
            let text = snap(kind, at("http://[::1]:3000"));
            let mut commands = 0;
            for line in text.lines().filter(|l| {
                ["fjo ", "curl ", "openssl "].iter().any(|c| l.contains(c)) && l.contains("[::1]")
            }) {
                commands += 1;
                // Every quoted word taken out, no bracket is left for a shell to read.
                let bare: String = line.split('\'').step_by(2).collect();
                assert!(!bare.contains('['), "{line}\n{text}");
            }
            assert!(commands > 0, "no command names the host:\n{text}");
        }
    }

    /// Bug this prevents: "create a token at https://…" for an instance served over plain HTTP,
    /// or without the path it is installed under, neither of which opens.
    #[test]
    fn a_web_link_uses_the_address_the_instance_is_reached_at() {
        let at = RequestCtx {
            host: Some("192.168.1.5:3000".into()),
            web_root: Some("http://192.168.1.5:3000/forgejo".into()),
            ..RequestCtx::default()
        };
        let login =
            snap(ErrorKind::NotAuthenticated { host: "192.168.1.5:3000".into() }, at.clone());
        assert!(
            login.contains("http://192.168.1.5:3000/forgejo/user/settings/applications"),
            "{login}"
        );
        let archived =
            snap(ErrorKind::Archived { slug: "o/r".into(), host: "192.168.1.5:3000".into() }, at);
        assert!(archived.contains("http://192.168.1.5:3000/forgejo/o/r/settings"), "{archived}");
    }

    #[test]
    fn snapshot_network_failure() {
        insta::assert_snapshot!(snap(
            ErrorKind::Connect {
                host: "git.example.org".into(),
                port: 443,
                cause: "tcp connect error: Connection refused (os error 111)".into(),
                scheme: "https".into(),
            },
            RequestCtx {
                host: Some("git.example.org".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/user".into()),
                ..RequestCtx::default()
            }
        ));
    }

    #[test]
    fn snapshot_keyring_unavailable() {
        insta::assert_snapshot!(snap(
            ErrorKind::KeyringUnavailable { cause: KeyringCause::NoBackend },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: a host with an explicit port rendered as `localhost:8443:443`, a
    /// command that cannot run.
    #[test]
    fn the_s_client_hint_keeps_the_port_and_sends_sni_only_for_a_name() {
        assert_eq!(
            s_client_command("localhost:8443"),
            "openssl s_client -connect localhost:8443 -servername localhost </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("git.example.org"),
            "openssl s_client -connect git.example.org:443 -servername git.example.org \
             </dev/null | head -20"
        );
        // IP literals, v4 and v6: no SNI name to send.
        assert_eq!(
            s_client_command("192.0.2.7:8443"),
            "openssl s_client -connect 192.0.2.7:8443 </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("[::1]:8443"),
            "openssl s_client -connect '[::1]:8443' </dev/null | head -20"
        );
        assert_eq!(
            s_client_command("[2001:db8::1]"),
            "openssl s_client -connect '[2001:db8::1]:443' </dev/null | head -20"
        );
    }

    #[test]
    fn snapshot_insecure_redirect_refused() {
        insta::assert_snapshot!(snap(
            ErrorKind::InsecureRedirectRefused {
                from: "https://git.example.org:443".into(),
                to: "https://elsewhere.example:443".into(),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_job_token_elsewhere() {
        insta::assert_snapshot!(snap(
            ErrorKind::JobTokenElsewhere {
                host: "codeberg.org".into(),
                instance: Some("https://git.example.org".into()),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_config_not_saved() {
        let path = PathBuf::from("/home/me/.config/fjo/hosts.toml");
        let said = |why| {
            let path = path.clone();
            snap(ErrorKind::ConfigNotSaved { path, why }, RequestCtx::default())
        };
        insta::assert_snapshot!(format!(
            "{}\n{}",
            said(NotSaved::Locked { by: Some(4711), waited: Duration::from_secs(5) }),
            said(NotSaved::Managed { target: "/run/secrets/fjo/hosts.toml".into() }),
        ));
    }

    #[test]
    fn snapshot_redirect_not_followed() {
        let left = |method: &str| {
            let kind = ErrorKind::RedirectNotFollowed {
                from: "https://git.example.org/api/v1/repos/perf3ct/example/issues".into(),
                to: "https://elsewhere.example/api/v1/repos/perf3ct/example/issues".into(),
                write: method != "GET",
            };
            snap(kind, RequestCtx { method: Some(method.into()), ..ctx() })
        };
        insta::assert_snapshot!(format!("{}\n{}", left("POST"), left("GET")));
    }

    #[test]
    fn snapshot_redirect_refused_too_many() {
        insta::assert_snapshot!(snap(
            ErrorKind::RedirectRefused {
                reason: RedirectRefusal::TooMany { limit: 10 },
                location: "https://git.example.org/user/login?redirect_to=%2F".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_redirect_refused_signed() {
        let refused = |renamed: Option<&str>, to: &str| {
            let reason = RedirectRefusal::Signed { renamed: renamed.map(|r| r.parse().unwrap()) };
            let location = format!("https://git.example.org/api/v1/{to}");
            snap(ErrorKind::RedirectRefused { reason, location }, ctx())
        };
        let upgrade = RedirectRefusal::SignedUpgrade { root: "https://git.example.org".into() };
        let location = "https://git.example.org/api/v1/repos/perf3ct/new/issues".to_owned();
        insta::assert_snapshot!(format!(
            "{}\n{}\n{}",
            refused(None, "user/emails"),
            refused(Some("perf3ct/new"), "repos/perf3ct/new/issues"),
            snap(ErrorKind::RedirectRefused { reason: upgrade, location }, ctx()),
        ));
    }

    #[test]
    fn snapshot_redirect_refused_not_http() {
        insta::assert_snapshot!(snap(
            ErrorKind::RedirectRefused {
                reason: RedirectRefusal::NotHttp { scheme: "file".into() },
                location: "file:///etc/forgejo/app.ini".into(),
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_tls_verification_disabled() {
        insta::assert_snapshot!(snap(
            ErrorKind::TlsVerificationDisabled { source: InsecureSource::Flag },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_decode_names_the_pointer() {
        let mut c = ctx();
        c.method = Some("GET".into());
        c.path = Some("/api/v1/repos/perf3ct/fjo/pulls".into());
        c.status = Some(200);
        insta::assert_snapshot!(snap(
            ErrorKind::Decode {
                pointer: "/3/head/repo/owner/login".into(),
                expected: "invalid type: null, expected a string".into(),
                body_excerpt: r#"[{"head":{"repo":{"owner":{"login":null}}}}]"#.into(),
            },
            c
        ));
    }

    #[test]
    fn snapshot_unknown_json_field() {
        insta::assert_snapshot!(snap(
            ErrorKind::UnknownJsonField {
                given: "titel".into(),
                available: vec!["number".into(), "title".into(), "state".into(), "url".into()],
                suggest: Some("title".into()),
            },
            RequestCtx::default()
        ));
    }

    #[test]
    fn snapshot_forbidden_is_not_a_scope_problem() {
        insta::assert_snapshot!(snap(
            ErrorKind::Forbidden {
                server_message: "user is not a collaborator on this repository".into()
            },
            ctx()
        ));
    }

    #[test]
    fn snapshot_rate_limited() {
        let mut c = ctx();
        c.status = Some(429);
        insta::assert_snapshot!(snap(
            ErrorKind::RateLimited {
                host: "git.example.org".into(),
                retry_after: Some(Duration::from_secs(30)),
            },
            c
        ));
    }

    #[test]
    fn snapshot_two_factor_required() {
        insta::assert_snapshot!(snap(
            ErrorKind::TwoFactorRequired { host: "git.example.org".into() },
            ctx()
        ));
    }

    /// The private-CA case, which is the one a self-hosted user actually hits.
    #[test]
    fn snapshot_tls_private_ca() {
        insta::assert_snapshot!(snap(
            ErrorKind::Tls {
                host: "git.internal.corp".into(),
                cause: "invalid peer certificate: UnknownIssuer".into(),
                problem: TlsProblem::UntrustedIssuer,
            },
            RequestCtx {
                host: Some("git.internal.corp".into()),
                method: Some("GET".into()),
                path: Some("/api/v1/user".into()),
                ..RequestCtx::default()
            }
        ));
    }

    /// The caret must land under the reported column, which only the `cont` fact alignment makes
    /// possible.
    #[test]
    fn snapshot_jq_compile_error_points_at_the_column() {
        insta::assert_snapshot!(snap(
            ErrorKind::JqCompile {
                expr: ".[] | .titel".into(),
                message: "undefined variable".into(),
                col: Some(6),
            },
            RequestCtx::default()
        ));
    }

    /// Where nothing shows the change that was left out, no step pretends to.
    #[test]
    fn snapshot_not_made() {
        let e = || crate::error::not_made("the milestone did not change");
        let look = Command::new("issue view").operand("5").with_host("git.example.org");
        let partly = |e: &Error| {
            Error::new(ErrorKind::PartlyDone {
                what: "the title was changed".into(),
                done: Vec::new(),
                failed: vec![("change the milestone".into(), StepFailure::with_remedy(e))],
                retry: Vec::new(),
            })
        };
        let all = [e(), e().look_with(look.clone()), partly(&e()), partly(&e().look_with(look))];
        insta::assert_snapshot!(all.map(|e| render(&e, Color::Never)).join("\n----\n"));
    }

    #[test]
    fn snapshot_ambiguous_remote() {
        insta::assert_snapshot!(snap(
            ErrorKind::AmbiguousRemote {
                candidates: vec![
                    RemoteCandidate {
                        remote: "fork".into(),
                        host: "git.example.org".into(),
                        slug: "me/fjo".into(),
                    },
                    RemoteCandidate {
                        remote: "mirror".into(),
                        host: "codeberg.org".into(),
                        slug: "perf3ct/fjo".into(),
                    },
                ],
                saved: None,
            },
            RequestCtx::default()
        ));
        // On one host, `-R OWNER/NAME` is enough.
        let on_one = ["me/fjo", "them/fjo"].map(|slug| RemoteCandidate {
            remote: slug.split('/').next().unwrap().into(),
            host: "git.example.org".into(),
            slug: slug.into(),
        });
        insta::assert_snapshot!(
            "ambiguous_remote_on_one_host",
            snap(
                ErrorKind::AmbiguousRemote { candidates: on_one.into(), saved: None },
                RequestCtx::default()
            )
        );
        // Two of the three are on one host, which is offered once, with the default as saved.
        let three = ["git.example.org", "codeberg.org", "git.example.org"];
        let three = three.iter().enumerate().map(|(i, host)| RemoteCandidate {
            remote: format!("r{i}"),
            host: (*host).to_owned(),
            slug: format!("me/r{i}"),
        });
        insta::assert_snapshot!(
            "ambiguous_remote_for_a_default_without_its_host",
            snap(
                ErrorKind::AmbiguousRemote {
                    candidates: three.collect(),
                    saved: Some("o/r".into())
                },
                RequestCtx::default()
            )
        );
    }

    #[test]
    fn snapshot_repo_not_resolved_shows_its_work() {
        insta::assert_snapshot!(snap(
            ErrorKind::RepoNotResolved {
                tried: vec![
                    Attempt::new("-R/--repo", "not given"),
                    Attempt::new("FJO_REPO / FORGEJO_REPO", "not set"),
                    Attempt::new("git config remote.*.fjo-resolved", "no value"),
                    Attempt::new("remote name scoring", "no remote matched a configured host"),
                ],
            },
            RequestCtx::default()
        ));
    }

    /// Bug this prevents: `fjo --host other.example run view 6442 -R o/r --exit-status` advising
    /// `fjo run view 6442 -R o/r --log-failed`, which reaches the default host, and `pr checks`
    /// advising a bare `-R o/r` under a footer that names `--host`. Every remedy that names the
    /// repository carries the host as saved, quoted for a shell, through [`command`].
    #[test]
    fn check_and_run_remedies_name_the_host() {
        let repo = Some(RepoRef {
            host: crate::config::NamedHost::parse("bücher.example:3000").ok(),
            slug: RepoSlug::new("o", "r"),
        });
        let scope = " --host 'bücher.example:3000' -R o/r";
        let out = |kind| render(&Error::new(kind), Color::Never);
        let run = out(ErrorKind::RunFailed {
            repo: repo.clone(),
            run: "6442".into(),
            conclusion: "failure".into(),
            failed_jobs: vec![],
            url: None,
        });
        assert!(run.contains(&format!("fjo run view 6442{scope} --log-failed")), "{run}");
        assert!(run.contains(&format!("fjo run logs 6442{scope}")), "{run}");
        let pending = out(ErrorKind::ChecksPending {
            repo: repo.clone(),
            subject: CheckSubject::PullRequest { index: "42".into() },
            pending: vec![],
        });
        assert!(pending.contains(&format!("fjo pr checks 42{scope}")), "{pending}");
        assert!(pending.contains(&format!("fjo pr merge 42{scope} --auto")), "{pending}");
        let failed = out(ErrorKind::ChecksFailed {
            repo,
            subject: CheckSubject::PullRequest { index: "42".into() },
            failed: vec![],
        });
        assert!(failed.contains(&format!("fjo pr checks 42{scope} --web")), "{failed}");
        // The note wraps; the command in it is whole once the lines are joined.
        let joined = failed.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(joined.contains(&format!("fjo ci logs 42{scope}")), "{failed}");
    }

    /// Bug this prevents: a missing pull request or an archived repository on `--host
    /// other.example` advising `fjo pr list --state all -R o/r` or `fjo issue list -R o/r`,
    /// which reach the default host. Once the instance the command ran against is known, every
    /// `-R` a remedy prints comes with its `--host`, as saved and quoted for a shell; until then
    /// it is the bare `-R` it was.
    #[test]
    fn list_remedies_name_the_instance_they_ran_against() {
        let missing = || ErrorKind::ResourceNotFound {
            kind: Resource::PullRequest,
            id: "42".into(),
            slug: Some(RepoSlug::new("o", "r")),
            org: None,
            server_message: None,
        };
        let archived = || ErrorKind::Archived { slug: "o/r".into(), host: "h.example".into() };
        let out = |kind, instance: Option<&str>| {
            let e = Error::new(kind);
            let e = match instance {
                Some(i) => e.on_instance(i),
                None => e,
            };
            render(&e, Color::Never)
        };
        let scope = " --host 'bücher.example:3000' -R o/r";
        let text = out(missing(), Some("bücher.example:3000"));
        assert!(text.contains(&format!("fjo pr list --state all{scope}")), "{text}");
        let text = out(archived(), Some("bücher.example:3000"));
        assert!(text.contains(&format!("fjo issue list{scope}")), "{text}");
        let text = out(missing(), None);
        assert!(text.contains("fjo pr list --state all -R o/r\n"), "{text}");
        // Not recorded: the host the error names.
        let text = out(archived(), None);
        assert!(text.trim_end().ends_with("fjo issue list --host h.example -R o/r"), "{text}");
        // An instance already attached is the one that stays.
        let e = Error::new(missing()).on_instance("first.example").on_instance("second.example");
        assert_eq!(e.ctx.instance.as_deref(), Some("first.example"));
    }

    /// Bug this prevents: a `fjo ci` advice naming another host's repository as
    /// `-R host/owner/name`, which for a subpath install (`h.example/forgejo`) `-R` reads as the
    /// repository `forgejo/o` on `h.example`. The host goes in `--host`, as saved and quoted for a
    /// shell, and the repository in `-R owner/name`.
    #[test]
    fn ci_commands_name_another_host_with_host() {
        let slug = RepoSlug::new("o", "r");
        for (host, repo, want) in [
            (None, None, "fjo ci logs main"),
            (None, Some(&slug), "fjo ci logs main -R o/r"),
            (Some("h.example"), None, "fjo ci logs main --host h.example"),
            (
                Some("h.example/forgejo"),
                Some(&slug),
                "fjo ci logs main --host h.example/forgejo -R o/r",
            ),
            (
                Some("bücher.example:3000"),
                Some(&slug),
                "fjo ci logs main --host 'bücher.example:3000' -R o/r",
            ),
        ] {
            assert_eq!(
                ci_command("logs", Some("main"), None, host, repo).to_string(),
                want,
                "{host:?} {repo:?}"
            );
        }
    }

    /// Bug this prevents: an operand the user named that starts with `-` (a milestone `-rc1`, a
    /// branch `-wip`) read as a flag when the printed command is pasted. `--host` and `-R` then
    /// come first and `--` ends the flags; an ordinary operand keeps its place before them.
    #[test]
    fn an_operand_that_looks_like_a_flag_follows_a_double_dash() {
        let slug = RepoSlug::new("o", "r");
        let host = Some("h.example");
        assert_eq!(
            command_with("milestone view", &["-rc1"], host, Some(&slug)).to_string(),
            "fjo milestone view --host h.example -R o/r -- -rc1"
        );
        assert_eq!(
            command_with("package view", &["web", "-rc 1"], None, None).to_string(),
            "fjo package view -- web '-rc 1'"
        );
        assert_eq!(
            command_with("package view", &["web", "1.0"], host, None).to_string(),
            "fjo package view web 1.0 --host h.example"
        );
        assert_eq!(
            command_with("repo view", &[], host, None).to_string(),
            command("repo view", host, None)
        );
        assert_eq!(
            ci_command("logs", Some("-wip"), None, host, Some(&slug)).to_string(),
            "fjo ci logs --host h.example -R o/r -- -wip"
        );
    }

    /// A host spelled by its address is so spelled in every printed `--host`, and only that host.
    #[test]
    fn a_host_spelled_by_its_address_is_printed_so() {
        spell_host_as("h.example:3000", "http://h.example:3000");
        assert_eq!(
            command("repo view", Some("h.example:3000"), None),
            "fjo repo view --host http://h.example:3000"
        );
        assert_eq!(command("repo view", Some("h.example"), None), "fjo repo view --host h.example");
    }

    /// Commands that reach no instance, or name the one they mean themselves, and so carry no
    /// `--host`: signing in and out (which name their host when they know it) and the list of
    /// every configured host, the local help and operation search, a checkout's saved default,
    /// local aliases, and upgrading fjo itself or naming its version.
    const HOST_FREE: &[&str] = &[
        "fjo auth ",
        "fjo --help",
        "fjo help ",
        "fjo user token --help",
        "fjo raw search",
        "fjo repo set-default",
        "fjo alias ",
        "fjo upgrade",
        "fjo --version",
        "fjo doctor",
    ];

    /// Every `fjo` command in a remedy's "what to do" lines.
    fn commands(advice: &Advice) -> Vec<String> {
        advice
            .todo
            .iter()
            .flat_map(|l| &l.frags)
            .filter_map(|f| match f {
                Frag::Cmd(c) if c.starts_with("fjo ") => Some(c.clone()),
                Frag::Cmd(_)
                | Frag::Plain(_)
                | Frag::WholeCommand(_)
                | Frag::Url(_)
                | Frag::Literal(_) => None,
            })
            .collect()
    }

    /// Bug this prevents: a failure on `--host other.example` advising `fjo api …`, `fjo pr
    /// checks 42` or `fjo issue list -R o/r`, each of which reaches the default host from
    /// wherever it is pasted. Once the instance is known, every command a remedy names carries
    /// it, for every variant — so a new remedy cannot forget it either.
    #[test]
    fn every_command_a_remedy_names_reaches_the_instance_it_ran_against() {
        let ctx = RequestCtx { instance: Some("inst.example".into()), ..ctx() };
        for kind in all_variants() {
            let name = variant_name(&kind);
            for cmd in commands(&advise(&kind, &ctx)) {
                if HOST_FREE.iter().any(|free| cmd.starts_with(free)) {
                    continue;
                }
                assert!(cmd.contains(" --host "), "{name}: {cmd}");
            }
        }
    }

    /// Bug this prevents: a command run with `--cwd` answering with one that, pasted where it ran,
    /// clones into another directory or reads another repository. `--cwd` is named wherever the
    /// command depends on the directory, and nowhere else.
    #[test]
    fn a_command_that_depends_on_the_directory_names_cwd() {
        let slug = RepoSlug::new("o", "r");
        let on = |words: &str| Command::new(words).with_host("h.example");
        let cases = || {
            [
                (on("repo clone").operand("o/r"), true),
                (on("repo create").operand("r"), true),
                (on("pr checkout").operand("5").with_repo(&slug), true),
                (on("pr view"), true),
                (on("pr edit").with_repo(&slug), true),
                (on("pr edit").operand("5").with_repo(&slug), false),
                (on("commit status").with_repo(&slug), true),
                (on("commit status").operand("main").with_repo(&slug), false),
                (on("issue close").operand("5"), true),
                (on("issue close").operand("5").with_repo(&slug), false),
                (on("api").operand("repos/{owner}/{repo}/pulls"), true),
                (on("api").operand("user"), false),
                (Command::new("api").operand("user"), true),
                (on("notification read").operand("1"), false),
                (on("auth login"), false),
                (on("auth setup-git"), false),
                (on("auth setup-git --local"), true),
                (Command::new("alias list"), false),
                (on("pr checkout").operand("5").for_another(), false),
            ]
        };
        for (cmd, _) in cases() {
            assert!(!cmd.to_string().contains("--cwd"), "{cmd}");
        }
        work_in(Some("/a b".into()));
        for (cmd, depends) in cases() {
            assert_eq!(cmd.to_string().contains(" --cwd '/a b'"), depends, "{cmd}");
        }
        work_in(None);
    }

    /// Bug this prevents: a 403 on `--login ops --sudo bob` advising `fjo api user` to "confirm
    /// who you are", which answers for the default account; and login advice for an instance
    /// served under a path naming the bare host, which replaced the root instance's token. Every
    /// command acts as this run did, on the whole address, and shows nothing to fill in as
    /// `<...>`; every web address starts at the instance's root.
    #[test]
    fn every_command_a_remedy_names_keeps_the_account_and_the_whole_address() {
        const ROOT: &str = "http://git.example.org/sub";
        act_as(Identity { login: Some("ci bot".into()), sudo: Some("bob".into()) });
        spell_host_as("git.example.org/sub", ROOT);
        root_is("git.example.org/sub", ROOT);
        let ctx = RequestCtx {
            instance: Some("git.example.org/sub".into()),
            web_root: Some(ROOT.into()),
            ..ctx()
        };
        let mut checked = 0;
        for kind in all_variants() {
            let name = variant_name(&kind);
            let advice = advise(&kind, &ctx);
            for frag in advice.lines().flat_map(|l| &l.frags) {
                let said = match frag {
                    Frag::Cmd(said) | Frag::Url(said) => said,
                    Frag::Plain(_) | Frag::WholeCommand(_) | Frag::Literal(_) => continue,
                };
                let placeholder = said.split('<').skip(1).any(|rest| {
                    rest.starts_with(char::is_alphabetic) && !rest.starts_with("redacted>")
                });
                assert!(!placeholder, "{name}: {said}");
                for rest in said.split("://git.example.org").skip(1) {
                    let rest = rest.trim_start_matches([':', '0', '3', '4']);
                    // The fixtures' settings URLs and redirect are given to the error whole.
                    let given = rest == "/user/settings/applications"
                        || rest.starts_with("/user/login?redirect_to=");
                    assert!(rest.starts_with("/sub") || given, "{name}: {said}");
                }
            }
            for cmd in commands(&advice) {
                // One that acts on another host or account says so itself, and a setting is no
                // account's.
                let apart = cmd.contains(" logout ") || cmd.starts_with("fjo config ");
                if apart || HOST_FREE.iter().any(|free| cmd.starts_with(free)) {
                    continue;
                }
                assert!(cmd.contains(" --login 'ci bot'"), "{name}: {cmd}");
                assert_eq!(
                    cmd.contains(" --sudo bob"),
                    !cmd.starts_with("fjo auth"),
                    "{name}: {cmd}"
                );
                checked += 1;
            }
        }
        assert!(checked > 40, "{checked}");
    }

    /// Whom a command acts as is said once, wherever it was built, and changed only on purpose.
    #[test]
    fn a_command_acts_as_this_run_did_unless_told_otherwise() {
        act_as(Identity { login: Some("ops".into()), sudo: Some("-b ob".into()) });
        let cmd = Command::new("issue list");
        assert_eq!(cmd.to_string(), "fjo issue list --login ops --sudo='-b ob'");
        assert_eq!(cmd.clone().without_sudo().to_string(), "fjo issue list --login ops");
        assert_eq!(cmd.clone().for_another().to_string(), "fjo issue list");
        assert_eq!(cmd.with_login("me").to_string(), "fjo issue list --login me");
        assert_eq!(Command::new("auth login").to_string(), "fjo auth login --login ops");
        assert_eq!(Command::new("alias import").to_string(), "fjo alias import");
        let slug = RepoSlug::new("o", "r");
        assert_eq!(
            ci_command("watch", Some("-x"), None, Some("h"), Some(&slug)).flag("--all").to_string(),
            "fjo ci watch --host h -R o/r --login ops --sudo='-b ob' --all -- -x"
        );
    }

    /// An address a remedy changes in part keeps the path the instance is served under, and one
    /// that is another host's gets none.
    #[test]
    fn a_connection_remedy_keeps_the_path_prefix() {
        let refused = |host: &str| {
            let kind = ErrorKind::Connect {
                host: host.into(),
                port: 8080,
                cause: "refused".into(),
                scheme: "http".into(),
            };
            let ctx = RequestCtx { instance: Some("h.example:8080/sub".into()), ..ctx() };
            snap(kind, ctx)
        };
        root_is("h.example:8080/sub", "http://h.example:8080/sub");
        let text = refused("h.example");
        assert!(text.contains(" http://h.example:8080/sub/api/v1/version"), "{text}");
        assert!(text.contains("fjo auth login --host http://h.example:3000/sub"), "{text}");
        let text = refused("objects.example");
        assert!(text.contains(" http://objects.example:8080/api/v1/version"), "{text}");
    }

    /// Bug this prevents: a wait that timed out on `--host other.example` advising the resume
    /// its caller wrote, `fjo run watch 6442 -R o/r`, which waits on the default host's run 6442.
    /// A command a variant carries gets the instance too, unless it already names a host.
    #[test]
    fn a_carried_command_reaches_the_instance_too() {
        let on = RequestCtx { instance: Some("bücher.example:3000".into()), ..ctx() };
        let printed = |ctx: &RequestCtx, cmd: Command| reaching(ctx, &cmd).to_string();
        assert_eq!(
            printed(&on, Command::new("run watch 6442 -R o/r")),
            "fjo run watch 6442 -R o/r --host 'bücher.example:3000'"
        );
        assert_eq!(
            printed(&on, Command::new("api version").with_host("h")),
            "fjo api version --host h"
        );
        assert_eq!(printed(&ctx(), Command::new("run watch 1")), "fjo run watch 1");
        let other = Carried::Other("git push origin main".into());
        assert_eq!(reaching_carried(&on, &other), Step::Cmd("git push origin main".into()));
    }

    /// Bug this prevents: a carried command whose operand starts with `-` (`fjo ci rerun --
    /// -wip`) given its `--host` after the `--`, where a pasted command reads it as two more
    /// operands; one whose quoted operand contains ` -- ` (`'v1 -- beta'`) given its `--host`
    /// inside the quotes, found by searching the printed text for the `--`; and a plain-http host
    /// named by the bare name a later run reads as https. The host goes in among the flags of the
    /// command's parts, so every operand stays one word after the real `--`, if any.
    #[test]
    fn a_carried_command_names_its_host_among_the_flags_and_as_printed_everywhere() {
        let on = RequestCtx { instance: Some("h.example:3000".into()), ..ctx() };
        let printed = |cmd: Command| reaching(&on, &cmd).to_string();
        assert_eq!(
            printed(command_with("ci rerun", &["-wip"], None, None)),
            "fjo ci rerun --host h.example:3000 -- -wip"
        );
        assert_eq!(
            printed(command_with("release view", &["v1 -- beta"], None, None)),
            "fjo release view 'v1 -- beta' --host h.example:3000"
        );
        assert_eq!(
            printed(command_with("release view", &["-v1 -- beta"], None, None)),
            "fjo release view --host h.example:3000 -- '-v1 -- beta'"
        );
        let named = command_with("ci rerun", &["-wip"], Some("other.example"), None);
        assert_eq!(printed(named.clone()), named.to_string());
        spell_host_as("h.example:3000", "http://h.example:3000");
        assert_eq!(
            printed(Command::new("run watch 6442 -R o/r")),
            "fjo run watch 6442 -R o/r --host http://h.example:3000"
        );
    }

    /// A partly done write's retries: each `fjo` one names the instance, among its flags; another
    /// program's prints as written.
    #[test]
    fn a_partly_done_write_names_the_instance_in_its_fjo_retries_only() {
        let out = snap(
            ErrorKind::PartlyDone {
                what: "the release v1 -- beta was created".into(),
                done: vec![],
                failed: vec![("upload a.bin".into(), "the server answered 413".into())],
                retry: vec![
                    command_with("release upload", &["v1 -- beta", "a.bin"], None, None).into(),
                    Carried::Other("git push origin 'v1 -- beta'".into()),
                ],
            },
            RequestCtx { instance: Some("h.example".into()), ..ctx() },
        );
        assert!(out.contains("1. fjo release upload 'v1 -- beta' a.bin --host h.example"), "{out}");
        assert!(out.contains("2. git push origin 'v1 -- beta'"), "{out}");
    }

    /// Bug this prevents: a conflict on `--host other.example` advising `fjo api …` with no
    /// `--host`, and a path with a query in it pasted unquoted, which a shell splits at the `&`.
    #[test]
    fn the_api_command_a_remedy_names_carries_the_instance() {
        let ctx = RequestCtx { instance: Some("bücher.example:3000".into()), ..ctx() };
        let text = render(
            &Error {
                kind: Box::new(ErrorKind::Conflict { server_message: "m".into() }),
                ctx: Box::new(ctx.clone()),
            },
            Color::Never,
        );
        assert!(
            text.contains("1. fjo api repos/perf3ct/fjo/issues --host 'bücher.example:3000'"),
            "{text}"
        );
        let ctx = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/o/r/issues?state=all&page=2".into()),
            ..ctx
        };
        let api = |ctx: &RequestCtx| match api_request(ctx) {
            Some(Step::Api(c)) => Some(c.to_string()),
            _ => None,
        };
        assert_eq!(
            api(&ctx).as_deref(),
            Some("fjo api 'repos/o/r/issues?state=all&page=2' --host 'bücher.example:3000'")
        );
        // Not known yet: as it was.
        assert_eq!(
            api(&RequestCtx { instance: None, ..ctx }).as_deref(),
            Some("fjo api 'repos/o/r/issues?state=all&page=2'")
        );
    }

    /// Bug this prevents: "request a limited number of items" advising `fjo api <path> --limit
    /// 500`, which reads one page whatever `--limit` says: `--limit` caps what `--paginate`
    /// fetches, and without it there are no further pages to cap.
    #[test]
    fn a_runaway_listing_is_capped_with_paginate() {
        let ctx = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/o/r/issues".into()),
            ..RequestCtx::default()
        };
        let text = render(
            &Error {
                kind: Box::new(ErrorKind::PaginationDidNotTerminate { pages: 1000, items: 50000 }),
                ctx: Box::new(ctx),
            },
            Color::Never,
        );
        assert!(text.contains("fjo api repos/o/r/issues --paginate --limit 500\n"), "{text}");
    }

    /// Bug this prevents: a remedy for an error that names no request (a listing that never
    /// ended, as `fjo api --paginate` raised it; a cancelled operation) falling back to `fjo auth
    /// status`, which reads nothing the step is about. Without a path there is no command step.
    #[test]
    fn a_remedy_with_no_request_names_no_command_for_it() {
        let ctx = RequestCtx { path: None, method: None, ..ctx() };
        for kind in [
            ErrorKind::PaginationDidNotTerminate { pages: 10_000, items: 30_000 },
            ErrorKind::Cancelled { after_write: true },
            ErrorKind::Conflict { server_message: "busy".into() },
            ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
        ] {
            let name = variant_name(&kind);
            let text =
                render(&Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) }, Color::Never);
            assert!(!text.contains("fjo auth status"), "{name}: {text}");
            assert!(!text.contains("fjo api"), "{name}: {text}");
        }
    }

    /// Bug this prevents: a dry run's remedy rebuilding the withheld write as a `fjo api`
    /// command, which dropped the query string (`admin/users/x?purge=true` replayed without the
    /// purge), named `fjo auth status` for a web-route write, and gave no warning when a value
    /// was only partly masked. The remedy shows the request as the dry run recorded it, as data:
    /// its method, its whole redacted URL and its redacted body, said not to be a command.
    #[test]
    fn a_withheld_write_is_shown_as_data_not_as_a_command() {
        use crate::dry_run::{DryRunLog, Withheld, WithheldBody, WithheldRequest};
        let withheld = |method: http::Method, url: &str, path: &str, body: WithheldBody| {
            let log = DryRunLog::new();
            let err = log.withhold(Withheld::Request(WithheldRequest {
                method: method.clone(),
                url: url.into(),
                body,
            }));
            // As the client attaches the request on the way out: the body survives it.
            let err = err.with_ctx(RequestCtx {
                method: Some(method.as_str().into()),
                path: Some(path.into()),
                instance: Some("git.example.org".into()),
                ..RequestCtx::default()
            });
            let advice = advise(&err.kind, &err.ctx);
            assert!(commands(&advice).is_empty(), "a command in {:?}", commands(&advice));
            render(&err, Color::Never)
        };
        let json = |s: &str| WithheldBody::Json(serde_json::from_str(s).unwrap());

        // The query is part of the request: a purge stays a purge.
        let text = withheld(
            http::Method::DELETE,
            "https://git.example.org/api/v1/admin/users/x?purge=true",
            "/api/v1/admin/users/x?purge=true",
            WithheldBody::None,
        );
        assert!(
            text.starts_with(
                "error: dry run: withheld DELETE https://git.example.org/api/v1/admin/users/x?purge=true\n"
            ),
            "{text}"
        );
        // The headline shows the request; the remedy does not say it twice, and has no body.
        let remedy = |text: &str| text.split_once("what to do:").map(|(_, r)| r.to_owned());
        assert!(remedy(&text).is_some_and(|r| !r.contains("admin/users/x")), "{text}");
        assert!(!text.contains("as data"), "{text}");
        assert!(!text.contains("fjo "), "{text}");

        // The body as the report shows it, a partly masked value pointed out.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/api/v1/repos/o/r/hooks",
            "/api/v1/repos/o/r/hooks",
            json(r#"{"config":{"url":"https://ci:<redacted>@ci.example/hook"},"active":true}"#),
        );
        assert!(
            text.contains(
                "not a command to run):\n    {\n      \"config\": {\n        \"url\": \"https://ci:<redacted>@ci.example/hook\"\n"
            ),
            "{text}"
        );
        assert!(remedy(&text).is_some_and(|r| !r.contains("repos/o/r/hooks")), "{text}");
        assert!(text.contains("<redacted>, the real value is not shown"), "{text}");
        assert!(!text.contains("fjo "), "{text}");

        // A web route is shown as the URL it is, with no `fjo` command for it.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/user/settings/applications/oauth2",
            "/user/settings/applications/oauth2",
            WithheldBody::Form(vec![("name".into(), "ci".into())]),
        );
        assert!(text.contains("not a command to run):\n    name=ci\n"), "{text}");
        assert!(!text.contains("fjo "), "{text}");
        assert!(!text.contains("<redacted>, the real value"), "{text}");

        // A body value is data: an escape sequence or a newline in it cannot reach the terminal.
        let text = withheld(
            http::Method::POST,
            "https://git.example.org/user/settings/applications/oauth2",
            "/user/settings/applications/oauth2",
            WithheldBody::Form(vec![("name".into(), "ci\u{1b}[2J\nx\u{7f}\u{9b}".into())]),
        );
        assert!(text.contains("    name=ci^[[2J^Jx^?\\u{9b}\n"), "{text:?}");
        assert!(!text.contains('\u{1b}') && !text.contains('\u{9b}'), "{text:?}");
    }

    /// Bug this prevents: a web route whose query names an API path, such as a sign-in
    /// redirect's `?next=/api/v1/y`, read as that API path, and a `fjo api` step built for a
    /// request that was never an API request. Only the path is searched for the API prefix.
    #[test]
    fn the_api_prefix_is_found_in_the_path_not_the_query() {
        let api = |path: &str| RequestCtx { path: Some(path.into()), ..ctx() };
        assert_eq!(api_rel(&api("/x?next=/api/v1/y")), None);
        assert_eq!(api_rel(&api("/x#/api/v1/y")), None);
        assert_eq!(
            api_rel(&api("/api/v1/repos/o/r?next=/api/v1/y")),
            Some("repos/o/r?next=/api/v1/y")
        );
        assert_eq!(api_rel(&api("/forgejo/api/v1/repos/o/r#frag")), Some("repos/o/r#frag"));
        assert_eq!(api_rel(&api("/api/v1/version")), Some("version"));
    }

    /// Bug this prevents: a request on the web root read as an API request because its path
    /// holds `/api/v1/`, as every path of a repository `v1` owned by `api` does: a failed
    /// release download from `/api/v1/releases/download/x` advised `fjo api
    /// releases/download/x`. Which root a request was sent to is recorded when it is sent, so
    /// the remedy no longer guesses it from the text.
    #[test]
    fn a_web_route_names_no_fjo_api_step_whatever_its_path_says() {
        let api = RequestCtx {
            method: Some("GET".into()),
            path: Some("/api/v1/repos/api/v1/issues".into()),
            ..ctx()
        };
        assert_eq!(api_rel(&api), Some("repos/api/v1/issues"));
        assert!(
            matches!(api_request(&api), Some(Step::Api(ref s)) if s.to_string().contains("api repos/api/v1/issues")),
            "{:?}",
            api_request(&api)
        );

        let web = RequestCtx {
            path: Some("/api/v1/releases/download/v1/a.tgz".into()),
            route: crate::error::Route::Web,
            ..api
        };
        assert_eq!(api_rel(&web), None);
        assert!(api_request(&web).is_none());
        assert!(matches!(api_command(&web), Step::Prose(_)));
    }

    /// Bug this prevents: a remedy step reading the failed request back as
    /// `fjo api 'repos/o/r/issues?token=<redacted>'` with nothing to say the masked value is not
    /// the one to send. The note comes with the step, so no variant can show the mask without it.
    #[test]
    fn every_remedy_step_that_shows_a_masked_value_says_so() {
        use crate::http::redact::MASK;
        let note = format!("{MASK}, the real value is not shown here");
        for method in ["GET", "POST", "PATCH", "DELETE"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some(format!("/api/v1/repos/o/r/issues?state=open&token={MASK}")),
                ..ctx()
            };
            let mut masked = Vec::new();
            for kind in all_variants() {
                let name = variant_name(&kind);
                // A `fjo api` command is the one built from the request, whose path is where the
                // mask comes from; a saved host name with credentials in it is masked too, and
                // its remedy says what to do with that itself.
                let shows_mask = commands(&advise(&kind, &ctx))
                    .iter()
                    .any(|c| c.starts_with("fjo api ") && c.contains(MASK));
                let err = Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) };
                let text = render(&err, Color::Never);
                if shows_mask {
                    masked.push(name);
                    assert_eq!(text.matches(&note).count(), 1, "{method} {name}: {text}");
                }
            }
            if method == "GET" {
                for name in [
                    "Conflict",
                    "StateConflict",
                    "UnexpectedStatus",
                    "Decode",
                    "PaginationDidNotTerminate",
                    "Cancelled",
                ] {
                    assert!(masked.contains(&name), "{name} no longer reads the request back");
                }
            }
        }
    }

    /// Bug this prevents: a listing that never ended advising `fjo api 'repos/o/r/x?token=<redacted>'`
    /// with nothing to say the masked value is not the one to send. The note the withheld-request
    /// remedy carries is carried here too.
    #[test]
    fn a_pagination_remedy_with_a_masked_value_says_so() {
        let kind = || ErrorKind::PaginationDidNotTerminate { pages: 3, items: 9 };
        let at = |path: &str| RequestCtx { path: Some(path.into()), ..ctx() };
        let text = render(
            &Error::new(kind()).with_ctx(at("/api/v1/repos/o/r/issues?token=<redacted>")),
            Color::Never,
        );
        assert!(text.contains("<redacted>, the real value is not shown here"), "{text}");
        let text = render(
            &Error::new(kind()).with_ctx(at("/api/v1/repos/o/r/issues?state=closed")),
            Color::Never,
        );
        assert!(!text.contains("the real value"), "{text}");
    }

    /// Bug this prevents: after a cancelled `DELETE` or a refused `PATCH`/`POST`, "read the
    /// current state" or "check whether the request went through" advising `fjo api -X DELETE
    /// …`, which sends the write again. A read is a `GET` of the resource, whatever failed.
    #[test]
    fn a_remedy_that_reads_never_repeats_the_write() {
        for method in ["DELETE", "PATCH", "POST", "PUT"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some("/api/v1/repos/o/r/issues/5".into()),
                ..ctx()
            };
            for kind in [
                ErrorKind::Cancelled { after_write: true },
                ErrorKind::StateConflict {
                    resource: None,
                    state: None,
                    server_message: "closed".into(),
                },
            ] {
                let text = render(
                    &Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) },
                    Color::Never,
                );
                assert!(text.contains("1. fjo api repos/o/r/issues/5  ("), "{method}: {text}");
                assert!(!text.contains(" -X "), "{method}: {text}");
            }
        }
    }

    /// Bug this prevents: an archived repository advising `fjo issue list -R o/r` on the
    /// default host when the instance was not recorded, though the error names its host, and
    /// `fjo issue list -R ''` for a repository it could not name.
    #[test]
    fn archived_reads_reach_the_archived_repository() {
        let out = |slug: &str| {
            render(
                &Error::new(ErrorKind::Archived { slug: slug.into(), host: "h.example".into() }),
                Color::Never,
            )
        };
        let text = out("o/r");
        assert!(text.trim_end().ends_with("fjo issue list --host h.example -R o/r"), "{text}");
        let text = out("");
        assert!(!text.contains("reads still work"), "{text}");
        assert!(!text.contains("-R ''"), "{text}");
    }

    /// Bug this prevents: a `run rerun 5` whose answer did not decode, a `PATCH` answered with
    /// an unexpected status, or a `POST` refused as a conflict advising `fjo api -X POST …` as
    /// its first step, which sends the write again though it may have gone through. No remedy
    /// names a write: not even a dry run's, which shows the withheld one as data.
    #[test]
    fn no_remedy_repeats_a_write_that_may_have_been_sent() {
        for method in ["DELETE", "PATCH", "POST", "PUT"] {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some("/api/v1/repos/o/r/actions/runs/5/rerun".into()),
                ..ctx()
            };
            for kind in all_variants() {
                let name = variant_name(&kind);
                let cmds = commands(&advise(&kind, &ctx));
                for cmd in cmds {
                    assert!(!cmd.contains(" -X "), "{name} after {method}: {cmd}");
                }
            }
            for kind in [
                ErrorKind::Decode {
                    pointer: "/id".into(),
                    expected: "integer".into(),
                    body_excerpt: "{}".into(),
                },
                ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
                ErrorKind::Conflict { server_message: "already running".into() },
            ] {
                let name = variant_name(&kind);
                let text = render(
                    &Error { kind: Box::new(kind), ctx: Box::new(ctx.clone()) },
                    Color::Never,
                );
                assert!(
                    text.contains("1. fjo api repos/o/r/actions/runs/5 "),
                    "{name} after {method}: {text}"
                );
                assert!(!text.contains("fjo api repos/o/r/actions/runs/5/rerun"), "{name}: {text}");
            }
        }
    }

    /// Bug this prevents: "read the current state" after a refused `pulls/12/merge` or a
    /// cancelled `…/dispatches` advising `fjo api` of the action's own path, which takes only a
    /// write and answers a `GET` with 404 or 405. The read goes to the resource acted on, and
    /// where nothing reads that, the step says to check it and names no command.
    #[test]
    fn a_read_after_an_action_reads_what_it_acted_on() {
        let kinds = || {
            [
                ErrorKind::Cancelled { after_write: true },
                ErrorKind::Conflict { server_message: "busy".into() },
                ErrorKind::StateConflict {
                    resource: None,
                    state: None,
                    server_message: "x".into(),
                },
                ErrorKind::Decode {
                    pointer: "/id".into(),
                    expected: "integer".into(),
                    body_excerpt: "{}".into(),
                },
                ErrorKind::UnexpectedStatus { status: 418, body_excerpt: "teapot".into() },
            ]
        };
        let rendered = |method: &str, path: &str, kind: ErrorKind| {
            let ctx = RequestCtx {
                method: Some(method.into()),
                path: Some(format!("/api/v1/{path}")),
                ..ctx()
            };
            render(&Error { kind: Box::new(kind), ctx: Box::new(ctx) }, Color::Never)
        };
        for (method, path, read) in [
            ("POST", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            ("POST", "repos/o/r/actions/workflows/ci.yml/dispatches", "repos/o/r/actions/runs"),
            ("POST", "repos/o/r/actions/jobs/9/rerun", "repos/o/r/actions/jobs/9"),
            ("POST", "repos/o/r/transfer/accept", "repos/o/r"),
            ("POST", "repos/o/r/issues/5/stopwatch/stop", "repos/o/r/issues/5"),
            ("PATCH", "repos/o/r/issues/5", "repos/o/r/issues/5"),
        ] {
            for kind in kinds() {
                let text = rendered(method, path, kind);
                assert!(text.contains(&format!("1. fjo api {read} ")), "{method} {path}: {text}");
            }
        }
        for kind in kinds() {
            let text = rendered("POST", "repos/migrate", kind);
            assert!(text.contains("1. check the resource the request acted on  ("), "{text}");
            assert!(!text.contains("fjo api"), "{text}");
        }
    }

    /// Bug this prevents: a missing team advising `fjo team list --host h`, which refuses to run
    /// without the organization whose teams it lists. With the organization known it is named,
    /// quoted as a shell needs it; without one, the organizations are what there is to list.
    #[test]
    fn a_missing_team_lists_its_organizations_teams() {
        let ctx = RequestCtx { instance: Some("h.example".into()), ..RequestCtx::default() };
        let team = |org: Option<&str>| {
            render(
                &Error {
                    kind: Box::new(ErrorKind::ResourceNotFound {
                        kind: Resource::Team,
                        id: "devs".into(),
                        slug: None,
                        org: org.map(str::to_owned),
                        server_message: None,
                    }),
                    ctx: Box::new(ctx.clone()),
                },
                Color::Never,
            )
        };
        let text = team(Some("acme"));
        assert!(text.contains("there is no team devs in acme"), "{text}");
        assert!(text.contains("1. fjo team list acme --host h.example"), "{text}");
        let text = team(Some("my org"));
        assert!(text.contains("1. fjo team list 'my org' --host h.example"), "{text}");
        let text = team(None);
        assert!(text.contains("1. fjo org list --host h.example"), "{text}");
        assert!(!text.contains("team list"), "{text}");
    }

    /// Bug this prevents: a team fjo found missing from the organization's list, with no request
    /// answered 404, headlined `there is no team devs in acme (HTTP 404)`, and a name with a
    /// space in it read as two words: `there is no team my team in my org`. The status is said
    /// only when a server said it; a name that is not one plain word is quoted, Rust-string
    /// style (`"my team"`), which also shows a control character as an escape.
    #[test]
    fn a_missing_resource_found_locally_claims_no_status() {
        let missing = |id: &str, org: &str, status: Option<u16>| Error {
            kind: Box::new(ErrorKind::ResourceNotFound {
                kind: Resource::Team,
                id: id.into(),
                slug: None,
                org: Some(org.into()),
                server_message: None,
            }),
            ctx: Box::new(RequestCtx { status, ..RequestCtx::default() }),
        };
        let local = missing("devs", "acme", None);
        assert_eq!(error_headline(&local), "there is no team devs in acme");
        assert_eq!(local.to_string(), "there is no team devs in acme");
        assert!(render(&local, Color::Never).starts_with("error: there is no team devs in acme\n"));
        let served = missing("devs", "acme", Some(404));
        assert_eq!(error_headline(&served), "there is no team devs in acme (HTTP 404)");
        assert_eq!(
            error_headline(&missing("my team", "my org", None)),
            r#"there is no team "my team" in "my org""#
        );
        assert_eq!(
            error_headline(&missing("a\u{1b}[31m", "acme", None)),
            r#"there is no team "a\u{1b}[31m" in acme"#
        );
    }
}
