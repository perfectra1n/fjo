//! Exit codes, and the one place a failure turns into bytes on stderr.
//!
//! Two rules:
//!
//! 1. **The exit code comes from [`forgejo_core::ErrorKind::exit_code`]**, never from a second
//!    mapping here. The table is documented in `docs/output.md` and scripts written against
//!    `gh` depend on 0/1/2/4 agreeing with it; two mappings would drift the moment a variant
//!    was added.
//! 2. **A broken pipe is success.** `fjo pr list | head -1` closes stdout under us on
//!    purpose. Combined with restoring `SIGPIPE` in `main`, this is what makes that idiom
//!    silent instead of a panic and a non-zero status.

use std::io::{self, Write};
use std::process::ExitCode;

use anstyle::{AnsiColor, Style};
use forgejo_core::error::{StepFailure, compat, render};
use forgejo_core::{Error, ErrorKind};

use crate::output::{self, escape, tty};

/// A command failed, either while clap was still parsing or after.
///
/// clap's own errors carry their own rendering (with colour, suggestions, and usage), so they
/// are kept whole rather than flattened into an [`Error`] — remaking that output would be a
/// worse copy of it.
#[derive(Debug)]
pub enum Fail {
    Clap(Box<clap::Error>),
    Run(Error),
}

impl From<clap::Error> for Fail {
    /// A value clap refused, whichever parser refused it, is `fjo`'s usage error; anything else
    /// clap refused (an unknown flag, a missing argument) keeps clap's rendering.
    fn from(e: clap::Error) -> Self {
        match crate::args::Refusal::of_clap(&e) {
            Some(refusal) => Fail::Run(refusal.into()),
            None => Fail::Clap(Box::new(crate::args::refusal::masked(e))),
        }
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Run(e)
    }
}

/// Whether to colour diagnostics, decided from **stderr** rather than stdout: that is where
/// they go, and `fjo … | jq` should still get a coloured error.
pub fn color() -> render::Color {
    render::Color::from_tty(tty::stderr_is_terminal())
}

/// Print whatever went wrong, drain the compatibility notes, and produce the process's status.
///
/// A dry run's report is printed here too — on stdout, or into `--output`'s file, and before any
/// error — because the command stopped at its first withheld write and never had the chance to.
pub fn report(result: Result<(), Fail>) -> ExitCode {
    let color = color();
    let dry_run = crate::session::dry_run();
    // A report that could not be written (a `--jq` that fails on it, a full disk) is the
    // command's failure: exit 0 would claim a preview nobody saw. A broken pipe stays silent.
    let outcome = match &result {
        Ok(()) => crate::dry_run::Outcome::Completed,
        Err(Fail::Run(e)) if forgejo_core::dry_run::withheld(e) => crate::dry_run::Outcome::Stopped,
        Err(_) => crate::dry_run::Outcome::Failed,
    };
    let report_failed = dry_run.as_ref().and_then(|dr| {
        crate::dry_run::write_report_to_dest(dr, outcome).err().filter(|e| !is_broken_pipe(e))
    });
    let settled = match (settle(result, dry_run.is_some()), report_failed) {
        (Settled::Quiet(_), Some(e)) => Settled::Printed(Printed::Run(e)),
        // The command's own failure is what gets reported and decides the exit code, but a
        // report that could not be written is said too, rather than vanishing behind it.
        (settled, Some(e)) => {
            warn(&e, color);
            settled
        }
        (settled, None) => settled,
    };
    let code = match settled {
        Settled::Quiet(code) => code,
        Settled::Help(e) => {
            let _ = e.print();
            0
        }
        // Only a failure that is about to be printed reads `FJO_ERROR_FORMAT`, so a bad value
        // cannot turn a success, a withheld dry-run write or a broken pipe into an error.
        Settled::Printed(failure) => match ErrorFormat::from_env() {
            Ok(format) => print_failure(&failure, format, color),
            // A bad value must not hide the failure it was meant to format: say so, then report
            // the failure as text, with its own exit code.
            Err(bad) => {
                warn(&bad, color);
                print_failure(&failure, ErrorFormat::Text, color)
            }
        },
    };

    notes(color);
    // A failed flush here is almost always the same broken pipe; the status is already decided.
    let _ = crate::output::process_stdout().flush();
    ExitCode::from(code)
}

/// What a result comes to, before anything is printed.
enum Settled {
    /// Nothing to print: success, a broken pipe, or a dry run that stopped at a withheld write.
    Quiet(u8),
    /// `--help` or `--version`: clap's output on stdout, and success.
    Help(Box<clap::Error>),
    /// A failure to report on stderr.
    Printed(Printed),
}

enum Printed {
    Clap(Box<clap::Error>),
    Run(Error),
}

fn settle(result: Result<(), Fail>, dry_run: bool) -> Settled {
    match result {
        Ok(()) => Settled::Quiet(0),
        // clap uses stderr for real errors and stdout for `--help`/`--version`; the latter is a
        // successful request for information, not a failure.
        Err(Fail::Clap(e)) if !e.use_stderr() => Settled::Help(e),
        Err(Fail::Clap(e)) => Settled::Printed(Printed::Clap(e)),
        // Nothing is printed for a broken pipe: the reader is gone, and a message about it on
        // stderr is noise in exactly the pipelines where this happens.
        Err(Fail::Run(e)) if is_broken_pipe(&e) => Settled::Quiet(0),
        // The dry run reached a write and stopped there; the report is the output.
        Err(Fail::Run(e)) if dry_run && forgejo_core::dry_run::withheld(&e) => {
            if tty::stderr_is_terminal() {
                // Not "nothing was sent": the reads were, and so was any OAuth token refresh or
                // web sign-in the reads needed.
                let _ = writeln!(output::stderr(), "Dry run: no write was sent.");
            }
            Settled::Quiet(0)
        }
        // The command has printed its answer; the status is the rest of it.
        Err(Fail::Run(e)) if matches!(e.kind(), ErrorKind::AnsweredNo) => {
            Settled::Quiet(u8::try_from(e.exit_code()).unwrap_or(1))
        }
        // Named once, here, rather than by every command: a remedy's `-R` is only as good as
        // the host it reaches.
        Err(Fail::Run(e)) => Settled::Printed(Printed::Run(match crate::session::instance() {
            Some(instance) => e.on_instance(instance),
            None => e,
        })),
    }
}

/// Write a failure in `format` and return its exit code.
fn print_failure(failure: &Printed, format: ErrorFormat, color: render::Color) -> u8 {
    match (failure, format) {
        (Printed::Clap(e), ErrorFormat::Text) => {
            let _ = match output::hides_typed() {
                true => write!(output::stderr(), "{}", e.render()),
                false => e.print(),
            };
            2
        }
        (Printed::Clap(e), ErrorFormat::Json) => {
            write_json_line(&clap_json(e));
            2
        }
        (Printed::Run(e), ErrorFormat::Text) => {
            let _ = writeln!(output::stderr(), "{}", render::render(e, color));
            u8::try_from(e.exit_code()).unwrap_or(1)
        }
        (Printed::Run(e), ErrorFormat::Json) => {
            write_json_line(&error_json(e));
            u8::try_from(e.exit_code()).unwrap_or(1)
        }
    }
}

/// How a failure is written to stderr, from `FJO_ERROR_FORMAT`.
///
/// JSON is for a program driving fjo: one line it can parse, carrying the exit code it will also
/// see, so it never has to scrape the human text. The exit code itself does not change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorFormat {
    #[default]
    Text,
    Json,
}

impl ErrorFormat {
    /// Read the environment. Unset or empty is [`ErrorFormat::Text`]; anything but `text` and
    /// `json` is a usage error, because a typo silently giving text would break the parser it
    /// was set for.
    pub fn from_env() -> Result<Self, Error> {
        crate::env::var("FJO_ERROR_FORMAT").map_or(Ok(Self::Text), |v| v.parse())
    }
}

impl std::str::FromStr for ErrorFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "" | "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(forgejo_core::error::usage(format!(
                "FJO_ERROR_FORMAT={other:?} is not a format; use text or json"
            ))),
        }
    }
}

/// The broad class of a failure, named in the JSON error report. One per exit code in
/// `docs/output.md`, so a program can branch on either and get the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Failure,
    Usage,
    UpdateAvailable,
    Authentication,
    NotFound,
    Network,
    Server,
    Pending,
    Cancelled,
}

impl ErrorClass {
    pub fn from_exit_code(code: i32) -> Self {
        match code {
            2 => Self::Usage,
            3 => Self::UpdateAvailable,
            4 => Self::Authentication,
            5 => Self::NotFound,
            6 => Self::Network,
            7 => Self::Server,
            8 => Self::Pending,
            130 => Self::Cancelled,
            // 1, and any code a future variant invents before this table learns it.
            _ => Self::Failure,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Usage => "usage",
            Self::UpdateAvailable => "update_available",
            Self::Authentication => "authentication",
            Self::NotFound => "not_found",
            Self::Network => "network",
            Self::Server => "server",
            Self::Pending => "pending",
            Self::Cancelled => "cancelled",
        }
    }
}

/// `{"error":{"code":…,"kind":…,"message":…,"status"?,"request"?,"detail":…}}`, and for a command
/// with several targets or steps `failed` and `not_tried` ([`step_json`]), with `done` when the
/// failure knows what was.
pub fn error_json(e: &Error) -> serde_json::Value {
    let code = e.exit_code();
    let mut body = serde_json::json!({
        "code": code,
        "kind": ErrorClass::from_exit_code(code).as_str(),
        "message": render::error_headline(e),
        "detail": render::render(e, render::Color::Never),
    });
    if let Some(status) = e.ctx.status {
        body["status"] = status.into();
    }
    if let (Some(method), Some(path)) = (&e.ctx.method, &e.ctx.path) {
        body["request"] = format!("{method} {path}").into();
    }
    let steps = match (e.kind(), &e.ctx.batch) {
        (ErrorKind::TargetsFailed { failed, .. }, _) => Some((failed, None)),
        (ErrorKind::PartlyDone { what, done, failed, .. }, _) => {
            body["done"] = std::iter::once(what).chain(done).cloned().collect();
            // One failure is what the command would have failed with alone, and says so where
            // that would have.
            if let [(_, why)] = failed.as_slice() {
                if let Some(status) = why.status {
                    body["status"] = status.into();
                }
                if let Some(request) = &why.request {
                    body["request"] = request.as_str().into();
                }
            }
            Some((failed, e.ctx.batch.as_ref().map(|b| &b.not_tried)))
        }
        (_, Some(batch)) => Some((&batch.failed, Some(&batch.not_tried))),
        (_, None) => None,
    };
    if let Some((failed, not_tried)) = steps {
        body["failed"] = failed.iter().map(step_json).collect();
        body["not_tried"] = serde_json::json!(not_tried.map_or(&[][..], Vec::as_slice));
    }
    serde_json::json!({ "error": body })
}

/// `{"target":…,"code":…,"reason":…,"status"?,"request"?,"server_message"?,"remedy"?,"finish"?}`: one
/// target that failed, with the commands that do the rest of one that was partly done, or one step
/// of a command that was, which says what to do about it.
fn step_json((target, why): &(String, StepFailure)) -> serde_json::Value {
    let mut step = serde_json::json!({ "target": target, "code": why.exit, "reason": why.reason });
    if let Some(status) = why.status {
        step["status"] = status.into();
    }
    if let Some(request) = &why.request {
        step["request"] = request.as_str().into();
    }
    if let Some(said) = &why.server_message {
        step["server_message"] = said.as_str().into();
    }
    let remedy = why.remedy.lines();
    if !remedy.is_empty() {
        step["remedy"] = remedy.into();
    }
    if !why.finish.is_empty() {
        step["finish"] = why.finish.iter().map(ToString::to_string).collect();
    }
    step
}

/// The same shape for clap's own refusals, which are always usage errors.
fn clap_json(e: &clap::Error) -> serde_json::Value {
    let text = e.render().to_string();
    let message = text.lines().next().unwrap_or_default().trim_start_matches("error: ").to_owned();
    serde_json::json!({ "error": {
        "code": 2,
        "kind": ErrorClass::Usage.as_str(),
        "message": message,
        "detail": text.trim_end(),
    }})
}

fn write_json_line(v: &serde_json::Value) {
    // Spelled so that a terminal can show it and it is still the same JSON.
    let line = v.to_string();
    let _ = writeln!(output::stderr(), "{}", escape::visible_json(&line));
}

/// Report a non-fatal problem: a keyring we could not reach, an unreadable `hosts.toml` entry,
/// an alias an import skipped.
///
/// Routed through the *same* [`render`] as a real error, so the advice a variant carries — the
/// `what to do` block — is not lost just because the problem was survivable. Only the headline
/// label differs, and it is replaced by dropping `render`'s first line and writing our own,
/// rather than by styling a second copy of the message.
pub fn warn(warning: &Error, color: render::Color) {
    let _ = write!(output::stderr(), "{}", warning_text(warning, color));
}

/// `label headline`, then the advice [`render`] gives `warning`, if it has its own, each line
/// newline-terminated.
fn warning_text(warning: &Error, color: render::Color) -> String {
    let label = match color {
        render::Color::Never => "warning:".to_owned(),
        render::Color::Always => {
            let s = Style::new().bold().fg_color(Some(AnsiColor::Yellow.into()));
            format!("{}warning:{}", s.render(), s.render_reset())
        }
    };
    // The command's hint is kept either way: on the headline's line when there is no advice to
    // carry it, as the advice's last note when there is. It may be the one useful detail.
    let Some(advised) = with_own_advice(warning.kind()) else {
        return format!("{label} {}\n", render::error_line(warning));
    };
    let advised = match &warning.ctx.hint {
        Some(hint) => advised.with_hint(hint.clone()),
        None => advised,
    };
    let advised = match &warning.ctx.instance {
        Some(host) => advised.on_instance(host.clone()),
        None => advised,
    };
    let mut text = format!("{label} {}\n", render::error_headline(warning));
    let full = render::render(&advised, color);
    let body = full.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    if !body.trim().is_empty() {
        text.push_str(body.trim_end());
        text.push('\n');
    }
    text
}

/// `kind` again, for the variants whose advice names their own fix; `None` for the rest, which
/// a warning then states as its headline alone.
///
/// `ErrorKind` is deliberately not `Clone` (it holds an `io::Error`), and [`render::render`]
/// wants an owned [`Error`]. Rather than widen the published API, the variants that appear as
/// warnings are reconstructed. Everything else, a usage error among them, is told by its
/// headline: a usage error's remedy is the generic `fjo --help`, which clears no warning, and a
/// failure reported as a warning (a `hosts.toml` that could not be rewritten) has no advice
/// that fits a command which carried on.
fn with_own_advice(kind: &ErrorKind) -> Option<Error> {
    let kind = match kind {
        ErrorKind::KeyringUnavailable { cause } => {
            ErrorKind::KeyringUnavailable { cause: cause.clone() }
        }
        ErrorKind::CredFilePermissions { path, mode } => {
            ErrorKind::CredFilePermissions { path: path.clone(), mode: *mode }
        }
        ErrorKind::Warning { problem, fix } => {
            ErrorKind::Warning { problem: problem.clone(), fix: fix.clone() }
        }
        ErrorKind::UnknownHost { given, known } => {
            ErrorKind::UnknownHost { given: given.clone(), known: known.clone() }
        }
        ErrorKind::OauthRefreshFailed { host, login, reason } => ErrorKind::OauthRefreshFailed {
            host: host.clone(),
            login: login.clone(),
            reason: reason.clone(),
        },
        ErrorKind::TlsVerificationDisabled { source } => {
            ErrorKind::TlsVerificationDisabled { source: source.clone() }
        }
        _ => return None,
    };
    Some(Error::new(kind))
}

/// How [`outlive_closed_pipes`] does it, given by `main`: this crate forbids `unsafe`, and changing
/// what a signal does needs it.
static IGNORE_SIGPIPE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Have [`outlive_closed_pipes`] call `ignore`.
pub fn ignore_sigpipe_with(ignore: fn()) {
    let _ = IGNORE_SIGPIPE.set(ignore);
}

/// From here on, writing to a pipe nobody reads is an error and no longer ends the process: for a
/// command that prints and still has a failure to report.
pub fn outlive_closed_pipes() {
    if let Some(ignore) = IGNORE_SIGPIPE.get() {
        ignore();
    }
}

/// True when the failure is the reader at the other end of a pipe going away.
pub fn is_broken_pipe(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::Io(io) if io.kind() == io::ErrorKind::BrokenPipe)
}

/// One grouped note about everything the server sent that this build did not fully understand.
///
/// Never changes the exit code: an unknown enum value round-tripped verbatim is not a failure,
/// it is a newer server, and a CI job must not go red for it.
fn notes(color: render::Color) {
    if crate::env::switch("FJO_NO_COMPAT_NOTES") {
        return;
    }
    let notes = compat::drain();
    if notes.is_empty() {
        return;
    }
    let label = match color {
        render::Color::Never => "note:".to_owned(),
        render::Color::Always => {
            let s = Style::new().bold();
            format!("{}note:{}", s.render(), s.render_reset())
        }
    };
    let mut err = output::stderr();
    let _ = writeln!(
        err,
        "{label} this instance sent {} value{} newer than the API description this build was \
         generated from. They were passed through unchanged.",
        notes.len(),
        if notes.len() == 1 { "" } else { "s" }
    );
    for note in &notes {
        let _ = match note {
            compat::Note::UnknownEnum { type_name, value } => {
                writeln!(err, "      {type_name}: {value:?}")
            }
            compat::Note::Unparsed { what, value } => writeln!(err, "      {what}: {value:?}"),
        };
    }
    let _ = writeln!(err, "      Silence this with FJO_NO_COMPAT_NOTES=1.");
}

#[cfg(test)]
mod tests {
    use forgejo_core::error::{Proof, usage};
    use forgejo_core::http::InsecureSource;

    use super::*;

    /// Bug this prevents: a warning whose kind is told by its headline alone losing the
    /// command's hint, when the hint held the one useful detail.
    #[test]
    fn a_warning_keeps_the_commands_hint() {
        let e = Error::new(ErrorKind::ResourceNotFound {
            kind: forgejo_core::error::Resource::Other("job"),
            id: "deploy".into(),
            slug: None,
            org: None,
            server_message: None,
        })
        .with_hint("the jobs are: build (id 11), lint (id 12)");
        let text = warning_text(&e, render::Color::Never);
        assert_eq!(
            text,
            "warning: there is no job deploy; the jobs are: build (id 11), lint (id 12)\n"
        );
    }

    /// Bug this prevents: a warning whose remedy is the generic `fjo --help`, which clears none
    /// of them. Every kind a warning is built from, in both colours: the ones that carry their
    /// own advice keep it, and the rest, a usage error and a failure reported as a warning among
    /// them, are told by their headline alone.
    #[test]
    fn no_warning_offers_the_generic_help() {
        use forgejo_core::config::HostKey;
        use forgejo_core::error::KeyringCause;
        let host = HostKey::parse("git.example.org").unwrap();
        let refused = usage("alias names cannot contain spaces");
        let kinds = [
            ErrorKind::Usage("hosts.toml has both 'a' and 'b' for the same instance".into()),
            ErrorKind::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            ErrorKind::KeyringUnavailable { cause: KeyringCause::NoBackend },
            ErrorKind::CredFilePermissions { path: "/h/hosts.toml".into(), mode: 0o644 },
            ErrorKind::UnknownHost { given: "x".into(), known: vec!["git.example.org".into()] },
            ErrorKind::OauthRefreshFailed {
                host: "git.example.org".into(),
                login: "alice".into(),
                reason: None,
            },
            ErrorKind::TlsVerificationDisabled { source: InsecureSource::Flag },
            crate::cmd::alias::already_set("co", "aliases.toml"),
            crate::cmd::alias::refused("my co", &refused, "aliases.toml"),
            crate::cmd::auth::login::login_ignored("alice", "bob", &host, Proof::Token),
            crate::cmd::auth::logout::token_still_exported(vec!["FJO_TOKEN".into()]),
            crate::cmd::config::unknown_keys(std::path::Path::new("/h/config.toml"), &["x".into()]),
        ];
        let warnings = kinds.map(Error::new);
        for warning in &warnings {
            for color in [render::Color::Never, render::Color::Always] {
                let text = warning_text(warning, color);
                assert!(text.contains(&render::error_headline(warning)), "{text}");
                assert!(!text.contains("fjo --help"), "{text}");
            }
        }
        let advised = |w: &Error| warning_text(w, render::Color::Never).contains("what to do:");
        assert!(!advised(&warnings[0]) && !advised(&warnings[1]));
        assert!(warnings[2..].iter().all(advised));
    }

    /// The warnings that are a sentence each say what clears them, under the sentence.
    #[test]
    fn each_sentence_warning_names_its_own_fix() {
        use forgejo_core::config::HostKey;
        let host = HostKey::parse("git.example.org").unwrap();
        let text = |k: ErrorKind| warning_text(&Error::new(k), render::Color::Never);
        assert_eq!(
            text(crate::cmd::alias::already_set("co", "my aliases.toml")),
            "warning: skipped co: an alias by that name exists\n\nwhat to do:\n  \
             replace it with fjo alias import --clobber 'my aliases.toml'\n"
        );
        assert_eq!(
            text(crate::cmd::alias::refused(
                "my co",
                &usage("alias names cannot contain spaces"),
                "-"
            )),
            "warning: skipped my co: alias names cannot contain spaces\n\nwhat to do:\n  \
             correct my co, then pipe the aliases to fjo alias import -\n"
        );
        assert_eq!(
            text(crate::cmd::auth::login::login_ignored("alice", "bob", &host, Proof::Token)),
            "warning: --login alice was ignored: this token belongs to bob, and a login is \
             always filed under the account it actually authenticates as\n\nwhat to do:\n  \
             to save a token as alice, log in with one alice created:\n  \
             fjo auth login --host git.example.org\n"
        );
        assert_eq!(
            text(crate::cmd::auth::logout::token_still_exported(vec![
                "FJO_TOKEN".into(),
                "FORGEJO_TOKEN".into()
            ])),
            "warning: a token is still exported in your environment (FJO_TOKEN and \
             FORGEJO_TOKEN), and fjo keeps using it: no process can unset a variable in its \
             parent shell\n\nwhat to do:\n  \
             clear FJO_TOKEN and FORGEJO_TOKEN in the shell that set it\n"
        );
        assert_eq!(
            text(crate::cmd::config::unknown_keys(
                std::path::Path::new("/h/config.toml"),
                &["future".into(), "other".into()]
            )),
            "warning: /h/config.toml has 2 key(s) this build does not recognise (future, \
             other); they are preserved, not applied\n\nwhat to do:\n  \
             a newer fjo applies them: fjo upgrade\n  or delete them from /h/config.toml\n"
        );
    }

    /// Bug this prevents: a URL given where a branch, a tag, a path, a new name or nothing at all
    /// belongs, sent to Forgejo or put in a page's address, or echoed with its password by the
    /// error that refuses it. Checked in both error formats.
    #[test]
    fn a_url_out_of_place_is_refused_and_its_password_is_not_shown() {
        let url = "https://me:s3cret@forge.test/o/r";
        for argv in [
            &["ci", "view", url][..],
            &["pr", "create", "--title", "t", "--base", url],
            &["pr", "create", "--title", "t", "--head", url],
            &["pr", "edit", "1", "--base", url],
            &["pr", "list", "--base", url],
            &["workflow", "run", "ci.yml", "--ref", url],
            &["release", "view", url],
            &["release", "create", "v1", "--target", url],
            &["browse", "-n", url],
            &["browse", "-n", "--branch", url],
            &["repo", "fork", "o/r", "--fork-name", url],
        ] {
            let argv: Vec<std::ffi::OsString> =
                std::iter::once("fjo").chain(argv.iter().copied()).map(Into::into).collect();
            let Err(refused) = crate::cli::Parsed::from_argv(&argv) else {
                panic!("{argv:?} is accepted");
            };
            let (text, json) = match refused {
                Fail::Clap(e) => (e.render().to_string(), clap_json(&e).to_string()),
                Fail::Run(e) => {
                    assert_eq!(e.exit_code(), 2, "{argv:?}");
                    (render::render(&e, render::Color::Never), error_json(&e).to_string())
                }
            };
            for shown in [text, json] {
                assert!(shown.contains("forge.test"), "{argv:?}: {shown}");
                assert!(!shown.contains("s3cret"), "{argv:?}: {shown}");
            }
        }
    }

    /// Bug this prevents: `fjo … | head -1` exiting non-zero, which turns every such pipeline
    /// in a `set -e` script into a failure.
    #[test]
    fn a_broken_pipe_is_success() {
        let e = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(is_broken_pipe(&e));
        assert_eq!(format!("{:?}", report(Err(Fail::Run(e)))), format!("{:?}", ExitCode::from(0)));
    }

    /// Bug this prevents: a bad `FJO_ERROR_FORMAT` turning a dry run that withheld a write, or a
    /// broken pipe, into exit 2. Only a failure that is printed may read the variable.
    #[test]
    fn nothing_but_a_printed_failure_reads_the_error_format() {
        let withheld = Error::new(ErrorKind::DryRunWithheld { what: "POST x".into() });
        assert!(matches!(settle(Err(Fail::Run(withheld)), true), Settled::Quiet(0)));
        let pipe = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(matches!(settle(Err(Fail::Run(pipe)), false), Settled::Quiet(0)));
        assert!(matches!(settle(Ok(()), false), Settled::Quiet(0)));
        let real = forgejo_core::error::usage("nope");
        assert!(matches!(settle(Err(Fail::Run(real)), false), Settled::Printed(_)));
    }

    /// Bug this prevents: `fjo --host other.example pr view 42 -R o/r` failing on a missing pull
    /// request and advising `fjo pr list --state all -R o/r`, which reaches the default host. A
    /// printed failure carries the saved name of the host the command ran against, and a remedy's
    /// `-R` names it; before any host was chosen there is none to name.
    #[test]
    fn a_printed_failure_names_the_host_the_command_ran_against() {
        let missing = || {
            Error::new(ErrorKind::ResourceNotFound {
                kind: forgejo_core::error::Resource::PullRequest,
                id: "42".into(),
                slug: Some(forgejo_core::types::RepoSlug::new("o", "r")),
                org: None,
                server_message: None,
            })
        };
        let printed = |e| match settle(Err(Fail::Run(e)), false) {
            Settled::Printed(Printed::Run(e)) => render::render(&e, render::Color::Never),
            _ => panic!("a failure is printed"),
        };
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert!(printed(missing()).contains("fjo pr list --state all -R o/r"));
        let host = forgejo_core::config::HostKey::parse("h.example/forgejo").expect("a host");
        crate::session::ran_against(&host);
        let text = printed(missing());
        assert!(text.contains("fjo pr list --state all --host h.example/forgejo -R o/r"), "{text}");
        crate::session::begin(&crate::global::GlobalOpts::default());
        assert!(printed(missing()).contains("fjo pr list --state all -R o/r"), "a new invocation");
    }

    #[test]
    fn the_error_format_is_text_or_json_and_nothing_else() {
        assert_eq!("json".parse::<ErrorFormat>().unwrap(), ErrorFormat::Json);
        assert_eq!("".parse::<ErrorFormat>().unwrap(), ErrorFormat::Text);
        assert_eq!("text".parse::<ErrorFormat>().unwrap(), ErrorFormat::Text);
        assert_eq!("yaml".parse::<ErrorFormat>().unwrap_err().exit_code(), 2);
    }

    /// The contract a script parses: the exit code it also sees, a stable class, the one-line
    /// headline, and the HTTP status and request when there was one.
    #[test]
    fn a_json_error_carries_the_code_class_status_and_request() {
        let mut e = Error::new(ErrorKind::RouteNotFound {
            method: "GET".into(),
            path: "/api/v1/x".into(),
            instance: None,
        });
        e.ctx.status = Some(404);
        e.ctx.method = Some("GET".into());
        e.ctx.path = Some("/api/v1/x".into());
        let v = error_json(&e);
        assert_eq!(v["error"]["code"], 5);
        assert_eq!(v["error"]["kind"], "not_found");
        assert_eq!(v["error"]["status"], 404);
        assert_eq!(v["error"]["request"], "GET /api/v1/x");
        assert_eq!(v["error"]["message"], render::error_headline(&e));
        assert!(v["error"]["detail"].as_str().is_some_and(|d| d.contains("what to do")));

        // A 400 is refused values, as a 422 is, and says which of the two it was.
        let mut refused = Error::new(ErrorKind::Validation {
            status: 400,
            fields: Vec::new(),
            server_message: Some("no".into()),
        });
        refused.ctx.status = Some(400);
        let v = error_json(&refused);
        assert_eq!(v["error"]["status"], 400);
        assert_eq!(v["error"]["code"], 1);
        for said in ["message", "detail"] {
            let said = v["error"][said].as_str().unwrap_or_default();
            assert!(said.contains("(HTTP 400)") && !said.contains("422"), "{said}");
        }

        let usage = error_json(&forgejo_core::error::usage("nope"));
        assert_eq!(usage["error"]["kind"], "usage");
        assert!(usage["error"].get("status").is_none());
    }

    /// Bug this prevents: a program reading "2 of 3 targets failed" and having to scrape the text
    /// for which, and why.
    #[test]
    fn a_json_error_lists_each_target_that_failed() {
        use forgejo_core::error::TargetsPhase;
        let gone = StepFailure {
            reason: "not there".into(),
            server_message: Some("no such issue".into()),
            request: Some("DELETE /x".into()),
            status: Some(404),
            exit: 5,
            ..StepFailure::from("")
        };
        let failed = vec![("4".to_owned(), gone), ("5".to_owned(), "it is locked".into())];
        let phase = TargetsPhase::Act;
        let e = Error::new(ErrorKind::TargetsFailed {
            phase,
            failed: failed.clone(),
            total: 3,
            retry: vec![],
        });
        let listed = serde_json::json!([
            {
                "target": "4",
                "code": 5,
                "reason": "not there",
                "status": 404,
                "request": "DELETE /x",
                "server_message": "no such issue",
            },
            { "target": "5", "code": 1, "reason": "it is locked" },
        ]);
        let v = &error_json(&e)["error"];
        assert_eq!(v["failed"], listed);
        assert_eq!(v["not_tried"], serde_json::json!([]));

        let done = vec!["clone it".to_owned()];
        let what = "it was created".to_owned();
        let partly = |failed| {
            let (what, done) = (what.clone(), done.clone());
            let e = Error::new(ErrorKind::PartlyDone { what, done, failed, retry: Vec::new() });
            error_json(&e)["error"].take()
        };
        let v = partly(failed.clone());
        assert_eq!(v["failed"], listed);
        assert_eq!(v["done"], serde_json::json!(["it was created", "clone it"]));
        assert!(v.get("status").is_none() && v.get("request").is_none(), "neither is the one: {v}");
        assert_eq!(v["not_tried"], serde_json::json!([]));
        let (what, not_tried) = ("1 is read".to_owned(), vec!["mark thread 3 read".to_owned()]);
        let e = ErrorKind::PartlyDone { what, done: vec![], failed: failed.clone(), retry: vec![] };
        let e = Error::new(e).ending(forgejo_core::error::Batch {
            failed: Vec::new(),
            not_tried: not_tried.clone(),
        });
        assert_eq!(error_json(&e)["error"]["not_tried"], serde_json::json!(not_tried));

        // The only failure is where a command's own is, too, for a program that reads that.
        let v = partly(failed[..1].to_vec());
        assert_eq!((&v["status"], &v["request"]), (&404.into(), &"DELETE /x".into()));

        // A step says what to do about it, as its error alone does in `detail`.
        let host = "git.example.org".to_owned();
        let e = Error::new(ErrorKind::WebSessionMissing { host });
        let failed = vec![("resolve it".to_owned(), StepFailure::with_remedy(&e))];
        let what = "the reply was added".to_owned();
        let e = ErrorKind::PartlyDone { what, done: vec![], failed, retry: vec![] };
        let remedy = error_json(&Error::new(e))["error"]["failed"][0]["remedy"].to_string();
        assert!(
            remedy.contains("fjo auth login --host git.example.org --with-password"),
            "{remedy}"
        );

        let v = error_json(&forgejo_core::error::usage("nope"));
        assert!(v["error"].get("failed").is_none() && v["error"].get("not_tried").is_none());
    }

    #[test]
    fn other_io_errors_are_not_swallowed() {
        let e = Error::new(ErrorKind::Io(io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(!is_broken_pipe(&e));
    }

    /// Bug this prevents: a warning losing the remedy the renderer would have printed, so a
    /// user told "the operating system keyring is not available" has no idea what to do.
    #[test]
    fn a_keyring_warning_keeps_its_advice() {
        let kind =
            ErrorKind::KeyringUnavailable { cause: forgejo_core::error::KeyringCause::NoBackend };
        let rendered = warning_text(&Error::new(kind), render::Color::Never);
        assert!(rendered.contains("what to do"), "{rendered}");
        assert!(rendered.contains("FJO_CREDENTIAL_STORE"), "{rendered}");
    }
}
