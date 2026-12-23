//! One check's result, how a report of them is printed, and the exit code it ends in.

use forgejo_core::error::{
    Error, ErrorKind, RemoteCandidate, Result, SignFailure, TlsProblem, WarningFix, remedy, render,
};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::cmd::support::{Emit, Shown};
use crate::output::color::paint;
use crate::output::project::{FieldKind, FieldSpec};
use crate::output::{Table, Term};

/// What `fjo doctor` checks, in the order the report lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheckName {
    /// This executable: its version, the API it was built for, where it is.
    Fjo,
    /// `config.toml` and `hosts.toml`.
    Config,
    /// The environment variables fjo reads that are set.
    Environment,
    /// Which host a command here would use, and why.
    Host,
    /// That host's connection settings: CA, client certificate, headers, timeout.
    Connection,
    /// Whether the host answers `GET /version`.
    Instance,
    /// Whether the credential works (`GET /user`).
    Account,
    /// The repository a command here would act on.
    Repository,
    /// git, and whether fjo is its credential helper for the host.
    Git,
    /// Where SSH remotes connect.
    Ssh,
    /// The installed shell completion scripts.
    Completion,
}

impl CheckName {
    /// Every check, in report order.
    pub const ALL: &'static [Self] = &[
        Self::Fjo,
        Self::Config,
        Self::Environment,
        Self::Host,
        Self::Connection,
        Self::Instance,
        Self::Account,
        Self::Repository,
        Self::Git,
        Self::Ssh,
        Self::Completion,
    ];

    /// The names, for `--json`'s field listing.
    pub const VALUES: &'static [&'static str] = &[
        "fjo",
        "config",
        "environment",
        "host",
        "connection",
        "instance",
        "account",
        "repository",
        "git",
        "ssh",
        "completion",
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fjo => "fjo",
            Self::Config => "config",
            Self::Environment => "environment",
            Self::Host => "host",
            Self::Connection => "connection",
            Self::Instance => "instance",
            Self::Account => "account",
            Self::Repository => "repository",
            Self::Git => "git",
            Self::Ssh => "ssh",
            Self::Completion => "completion",
        }
    }
}

/// How a check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    Ok,
    /// Works, but something deserves a look; the exit code stays 0.
    Warning,
    /// Broken: a command here would fail. Any one makes the exit code 1.
    Failed,
    /// Not run, and the detail says why (`--offline`, no host selected).
    Skipped,
}

impl Status {
    pub const VALUES: &'static [&'static str] = &["ok", "warning", "failed", "skipped"];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    /// The mark a terminal shows, and its colour.
    fn mark(self) -> (&'static str, anstyle::Style) {
        use anstyle::AnsiColor;
        match self {
            Self::Ok => ("✓", AnsiColor::Green.on_default()),
            Self::Warning => ("!", AnsiColor::Yellow.on_default()),
            Self::Failed => ("✗", AnsiColor::Red.on_default()),
            Self::Skipped => ("-", anstyle::Style::new().dimmed()),
        }
    }
}

/// A remedy a reader can run: a command line, quoted for a shell when it was built. Never
/// prose, so a script can hand `fix` to a shell and a person can paste it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix(String);

impl Fix {
    /// A `fjo` command, as every hint fjo prints builds one.
    pub fn fjo(command: render::Command) -> Self {
        Self(command.to_string())
    }

    /// Another program's command (`chmod`, `git`), each word quoted where a shell would split it.
    pub fn shell(words: &[&str]) -> Self {
        let quoted: Vec<String> =
            words.iter().map(|w| forgejo_core::dry_run::shell_word(w)).collect();
        Self(quoted.join(" "))
    }

    /// This command with its output written to `path`: `fjo completion bash > path`.
    #[must_use]
    pub fn to_file(self, path: &std::path::Path) -> Self {
        let path = forgejo_core::dry_run::shell_word(&path.to_string_lossy());
        Self(format!("{} > {path}", self.0))
    }

    /// Several fixes as one command line, run in turn (`a; b`): `;` separates commands in every
    /// shell fjo writes for, PowerShell 5.1 included, which has no `&&`. `None` when there are
    /// none.
    pub fn all(fixes: impl IntoIterator<Item = Fix>) -> Option<Self> {
        let parts: Vec<String> = fixes.into_iter().map(|f| f.0).collect();
        (!parts.is_empty()).then(|| Self(parts.join("; ")))
    }

    /// This PowerShell pipeline's output saved to `path` as UTF-8, which is what the script must
    /// be: `… | Set-Content -Encoding utf8 'path'`. PowerShell 5.1's `>` writes UTF-16.
    #[must_use]
    pub fn to_file_powershell(self, path: &std::path::Path) -> Self {
        let path = forgejo_core::dry_run::powershell_quoted(&path.to_string_lossy());
        Self(format!("{} | Set-Content -Encoding utf8 {path}", self.0))
    }

    /// A command that is written out already: one [`remedy`] gave, for an error that is gone.
    pub fn rendered(command: String) -> Self {
        Self(command)
    }

    /// The command that clears `err`, or `None` when no command does.
    pub fn from_error(err: &Error) -> Option<Self> {
        remedy::remedy(err).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Fix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One check, as the report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: CheckName,
    pub status: Status,
    /// One line, for a person. Never a secret: names and places only. See [`shown`].
    pub detail: String,
    /// What to run, for a check that is not `ok`.
    pub fix: Option<Fix>,
}

/// A detail as the report has it: on standard output, where nothing else masks what was typed.
fn shown(detail: impl Into<String>) -> String {
    crate::output::without_typed(detail.into())
}

impl Check {
    pub fn ok(name: CheckName, detail: impl Into<String>) -> Self {
        Self { name, status: Status::Ok, detail: shown(detail), fix: None }
    }

    pub fn warning(name: CheckName, detail: impl Into<String>, fix: Option<Fix>) -> Self {
        Self { name, status: Status::Warning, detail: shown(detail), fix }
    }

    pub fn failed(name: CheckName, detail: impl Into<String>, fix: Option<Fix>) -> Self {
        Self { name, status: Status::Failed, detail: shown(detail), fix }
    }

    pub fn skipped(name: CheckName, why: impl Into<String>) -> Self {
        Self { name, status: Status::Skipped, detail: shown(why), fix: None }
    }

    /// A check that failed because of `err`: [`explained`] as the detail, prefixed with `context`
    /// when given, and the command that clears it as the fix, where there is one.
    pub fn from_error(name: CheckName, context: Option<&str>, err: &Error) -> Self {
        let said = explained(err);
        let detail = match context {
            Some(c) => format!("{c}: {said}"),
            None => said,
        };
        Self::failed(name, detail, Fix::from_error(err))
    }
}

/// `err`'s headline, with what a command that fails prints below it and a report does not: the
/// cause, and what to run where that depends on something only the reader knows.
pub fn explained(err: &Error) -> String {
    // What reqwest puts before a cause says only that there was no connection.
    let last = |cause: &str| {
        let (_, own) = cause.rsplit_once("client error (Connect): ").unwrap_or(("", cause));
        own.to_owned()
    };
    let more = match err.kind() {
        ErrorKind::RedirectNotFollowed { to, .. } => to.clone(),
        ErrorKind::ConnectionSetting { path: Some(path), reason, .. } => {
            format!("{}: {reason}", path.display())
        }
        ErrorKind::ConnectionSetting { path: None, reason, .. } => reason.clone(),
        ErrorKind::Tls { problem: TlsProblem::UntrustedIssuer, .. } => {
            "its certificate is from a CA this machine does not trust; the ca_file setting names \
             one to trust for this host"
                .to_owned()
        }
        ErrorKind::Tls { cause, .. }
        | ErrorKind::TlsElsewhere { cause, .. }
        | ErrorKind::Connect { cause, .. }
        | ErrorKind::Proxy { cause, .. } => last(cause),
        ErrorKind::SshSigning { key, failure: SignFailure::Unreadable(why), .. } => {
            format!("{key}: {why}")
        }
        ErrorKind::SshSigning { key, .. } => key.clone(),
        ErrorKind::RemoteOnSeveralHosts(tied) => {
            let settle: Vec<String> = tied.settle.iter().map(|c| format!("`{c}`")).collect();
            format!("say which with one of {}", settle.join(", "))
        }
        ErrorKind::AmbiguousRemote { candidates, .. } => {
            let of = |c: &RemoteCandidate| format!("{} is {}/{}", c.remote, c.host, c.slug);
            let all: Vec<String> = candidates.iter().map(of).collect();
            format!("{}; say which with -R HOST/OWNER/NAME", all.join(", "))
        }
        ErrorKind::RemoteHostUnknown { host, .. } => {
            let login = render::Command::new("auth login").with_host(host);
            format!("if that is a Forgejo instance, `{login}`")
        }
        ErrorKind::UnknownLogin { var: Some(_), known, .. } => {
            format!("clear it in your shell, or choose with --login: {}", known.join(", "))
        }
        ErrorKind::Warning { fix: WarningFix::LogOut(commands), .. } => {
            let logouts: Vec<String> = commands.iter().map(|c| format!("`{c}`")).collect();
            format!("rename or remove the entry with {}", logouts.join(" and "))
        }
        _ => return render::error_headline(err),
    };
    format!("{}: {more}", render::error_headline(err))
}

impl Serialize for Check {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Check", 4)?;
        st.serialize_field("name", self.name.as_str())?;
        st.serialize_field("status", self.status.as_str())?;
        st.serialize_field("detail", &self.detail)?;
        st.serialize_field("fix", &self.fix.as_ref().map(Fix::as_str))?;
        st.end()
    }
}

/// `--json` selectable fields: one object per check.
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "name", kind: FieldKind::Enum(CheckName::VALUES), doc: "what was checked" },
    FieldSpec { name: "status", kind: FieldKind::Enum(Status::VALUES), doc: "how it came out" },
    FieldSpec {
        name: "detail",
        kind: FieldKind::Str,
        doc: "what was found; names and places, never a secret",
    },
    FieldSpec {
        name: "fix",
        kind: FieldKind::Str,
        doc: "a command that fixes it, for a check that is not ok; else null",
    },
];

/// The report: every check through `emit`, as a list.
///
/// On a terminal, one row per check (a coloured mark, the name, the detail) and the fix on a row
/// of its own beneath, after an arrow. In a pipe, tab-separated `status name detail fix`, one
/// line per check, so `cut -f` works.
pub fn show(emit: &mut Emit, checks: &[Check]) -> Result<()> {
    let term = *emit.term();
    emit.list(checks, Shown::truncated("checks"), |table| draw(table, checks, &term))
}

fn draw(table: &mut Table, checks: &[Check], term: &Term) {
    for check in checks {
        if !term.tty {
            let fix = check.fix.as_ref().map(Fix::as_str).unwrap_or_default();
            table.row([check.status.as_str(), check.name.as_str(), &check.detail, fix]);
            continue;
        }
        let (mark, style) = check.status.mark();
        table.row([
            paint(term, style, mark),
            check.name.as_str().to_owned(),
            one_line(&check.detail),
        ]);
        if let Some(fix) = check.fix.as_ref().filter(|_| check.status != Status::Ok) {
            table.row([String::new(), String::new(), format!("→ {}", one_line(fix.as_str()))]);
        }
    }
}

/// `s` on one line, its control characters made visible: it can hold a server's text.
pub(super) fn one_line(s: &str) -> String {
    let joined = s.split(['\r', '\n']).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    crate::output::escape::visible(&joined).into_owned()
}

/// The exit code: [`ErrorKind::DoctorFailed`] when any check failed, after the report is out;
/// warnings alone are success. `rerun` is `fjo doctor` with the flags that chose the host.
pub fn verdict(checks: &[Check], rerun: render::Command) -> Result<()> {
    let failed = checks.iter().filter(|c| c.status == Status::Failed).count();
    if failed == 0 {
        return Ok(());
    }
    Err(Error::new(ErrorKind::DoctorFailed { failed, total: checks.len(), rerun }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Check> {
        vec![
            Check::ok(CheckName::Fjo, "fjo 0.3.6 (forgejo-api 17.0.2) at /usr/local/bin/fjo"),
            Check::warning(
                CheckName::Config,
                "hosts.toml can be read by other users",
                Some(Fix::shell(&["chmod", "600", "/home/u/.config/fjo/hosts.toml"])),
            ),
            Check::failed(
                CheckName::Account,
                "the token was refused",
                Some(Fix::fjo(render::command_with("auth login", &[], Some("forge.test"), None))),
            ),
            Check::skipped(CheckName::Repository, "the account check failed"),
        ]
    }

    #[test]
    fn check_table_renders_symbols_and_fixes() {
        let mut tty = Table::new(&Term::tty(100));
        draw(&mut tty, &sample(), &Term::tty(100));
        let mut piped = Table::new(&Term::piped());
        draw(&mut piped, &sample(), &Term::piped());
        insta::assert_snapshot!(format!(
            "--- tty ---\n{}--- piped ---\n{}",
            tty.render_to_string(),
            piped.render_to_string()
        ));
    }

    #[test]
    fn json_lists_checks_with_null_fix_when_ok() {
        let v = serde_json::to_value(sample()).unwrap();
        assert_eq!(v[0]["name"], "fjo");
        assert_eq!(v[0]["status"], "ok");
        assert!(v[0]["fix"].is_null(), "{v}");
        assert_eq!(v[1]["fix"], "chmod 600 /home/u/.config/fjo/hosts.toml");
        let keys: Vec<&str> = v[0].as_object().unwrap().keys().map(String::as_str).collect();
        let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
    }

    #[test]
    fn a_failed_check_is_exit_1_and_warnings_alone_are_not() {
        let rerun = render::command_with("doctor", &[], Some("forge.test"), None);
        let e = verdict(&sample(), rerun.clone()).expect_err("one failed");
        assert_eq!(e.exit_code(), 1);
        assert_eq!(render::error_headline(&e), "1 of 4 checks failed");
        assert!(render::render(&e, render::Color::Never).contains("fjo doctor --host forge.test"));
        let warnings: Vec<Check> =
            sample().into_iter().filter(|c| c.status != Status::Failed).collect();
        assert!(verdict(&warnings, rerun).is_ok());
    }

    /// Bug this prevents: "TLS connection failed", which does not say what to put right.
    #[test]
    fn a_failure_says_the_cause_its_headline_leaves_out() {
        let tls = |problem, cause: &str| ErrorKind::Tls {
            host: "forge.test".into(),
            cause: format!("error sending request: client error (Connect): {cause}"),
            problem,
        };
        let setting = |path: Option<&str>| ErrorKind::ConnectionSetting {
            host: "forge.test".into(),
            key: forgejo_core::config::InstanceKey::CaFile,
            header: None,
            path: path.map(Into::into),
            reason: "No such file".into(),
        };
        let expired = "invalid peer certificate: certificate expired";
        let name = "invalid peer certificate: certificate not valid for name \"forge.test\"";
        for (kind, ends) in [
            (tls(TlsProblem::Certificate, expired), format!(": {expired}")),
            (tls(TlsProblem::Certificate, name), format!(": {name}")),
            (
                tls(TlsProblem::UntrustedIssuer, "invalid peer certificate: UnknownIssuer"),
                "; the ca_file setting names one to trust for this host".to_owned(),
            ),
            (setting(Some("/etc/ca.pem")), ": /etc/ca.pem: No such file".to_owned()),
            (
                ErrorKind::RedirectNotFollowed {
                    from: "http://git.example.org:3000/api/v1/version".to_owned(),
                    to: "https://git.example.org/api/v1/version".to_owned(),
                    write: false,
                },
                ": https://git.example.org/api/v1/version".to_owned(),
            ),
        ] {
            let said = explained(&Error::new(kind));
            assert!(said.ends_with(&ends) && !said.contains("client error"), "{said}");
        }
    }

    #[test]
    fn a_shell_fix_quotes_each_word() {
        assert_eq!(
            Fix::shell(&["chmod", "600", "/a b/hosts.toml"]).as_str(),
            "chmod 600 '/a b/hosts.toml'"
        );
    }

    #[test]
    fn names_and_statuses_list_every_variant() {
        let names: Vec<&str> = CheckName::ALL.iter().map(|n| n.as_str()).collect();
        assert_eq!(names, CheckName::VALUES);
        for s in [Status::Ok, Status::Warning, Status::Failed, Status::Skipped] {
            assert!(Status::VALUES.contains(&s.as_str()));
        }
    }

    /// Server text and paths reach a terminal defanged, so a hostile version string cannot
    /// rewrite the report.
    #[test]
    fn escape_sequences_in_a_detail_are_defanged() {
        let checks = [Check::ok(CheckName::Instance, "Forgejo \u{1b}]0;owned\u{7}1.25")];
        let mut tty = Table::new(&Term::tty(100));
        draw(&mut tty, &checks, &Term::tty(100));
        assert!(!tty.render_to_string().contains('\u{1b}'), "{:?}", tty.render_to_string());
    }
}
