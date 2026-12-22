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
use forgejo_core::error::{compat, render};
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
    fn from(e: clap::Error) -> Self {
        Fail::Clap(Box::new(e))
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
            warn(e.kind(), color);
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
                warn(bad.kind(), color);
                print_failure(&failure, ErrorFormat::Text, color)
            }
        },
    };

    notes(color);
    // A failed flush here is almost always the same broken pipe; the status is already decided.
    let _ = output::stdout().flush();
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
        Err(Fail::Run(e)) => Settled::Printed(Printed::Run(e)),
    }
}

/// Write a failure in `format` and return its exit code.
fn print_failure(failure: &Printed, format: ErrorFormat, color: render::Color) -> u8 {
    match (failure, format) {
        (Printed::Clap(e), ErrorFormat::Text) => {
            let _ = e.print();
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

/// `{"error":{"code":…,"kind":…,"message":…,"status"?,"request"?,"detail":…}}`.
pub fn error_json(e: &Error) -> serde_json::Value {
    let code = e.exit_code();
    let mut body = serde_json::json!({
        "code": code,
        "kind": ErrorClass::from_exit_code(code).as_str(),
        "message": render::headline(e.kind()),
        "detail": render::render(e, render::Color::Never),
    });
    if let Some(status) = e.ctx.status {
        body["status"] = status.into();
    }
    if let (Some(method), Some(path)) = (&e.ctx.method, &e.ctx.path) {
        body["request"] = format!("{method} {path}").into();
    }
    serde_json::json!({ "error": body })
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

/// Report a non-fatal problem: a keyring we could not reach, an unreadable `hosts.toml` entry.
///
/// Routed through the *same* [`render`] as a real error, so the advice a variant carries — the
/// `what to do` block — is not lost just because the problem was survivable. Only the headline
/// label differs, and it is replaced by dropping `render`'s first line and writing our own,
/// rather than by styling a second copy of the message.
pub fn warn(kind: &ErrorKind, color: render::Color) {
    let label = match color {
        render::Color::Never => "warning:".to_owned(),
        render::Color::Always => {
            let s = Style::new().bold().fg_color(Some(AnsiColor::Yellow.into()));
            format!("{}warning:{}", s.render(), s.render_reset())
        }
    };
    let full = render::render(&Error::new(clone_kindless(kind)), color);
    let body = full.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    let mut err = output::stderr();
    let _ = writeln!(err, "{label} {}", render::headline(kind));
    if !body.trim().is_empty() {
        let _ = writeln!(err, "{}", body.trim_end());
    }
}

/// `ErrorKind` is deliberately not `Clone` (it holds an `io::Error`), and [`render::render`]
/// wants an owned [`Error`]. Rather than widen the published API, re-render through the one
/// variant that always survives: for everything else we hand the renderer a `Usage` carrying
/// the headline, which yields the generic remedy, and for the variants that actually appear as
/// warnings we would rather have the real advice — so those are reconstructed.
fn clone_kindless(kind: &ErrorKind) -> ErrorKind {
    match kind {
        ErrorKind::KeyringUnavailable { cause } => {
            ErrorKind::KeyringUnavailable { cause: cause.clone() }
        }
        ErrorKind::CredFilePermissions { path, mode } => {
            ErrorKind::CredFilePermissions { path: path.clone(), mode: *mode }
        }
        ErrorKind::UnknownHost { given, known } => {
            ErrorKind::UnknownHost { given: given.clone(), known: known.clone() }
        }
        ErrorKind::TlsVerificationDisabled => ErrorKind::TlsVerificationDisabled,
        other => ErrorKind::Usage(render::headline(other)),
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
    use super::*;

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
        assert_eq!(v["error"]["message"], render::headline(e.kind()));
        assert!(v["error"]["detail"].as_str().is_some_and(|d| d.contains("what to do")));

        let usage = error_json(&forgejo_core::error::usage("nope"));
        assert_eq!(usage["error"]["kind"], "usage");
        assert!(usage["error"].get("status").is_none());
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
        let rendered = render::render(&Error::new(clone_kindless(&kind)), render::Color::Never);
        assert!(rendered.contains("what to do"), "{rendered}");
        assert!(rendered.contains("FJO_CREDENTIAL_STORE"), "{rendered}");
    }
}
