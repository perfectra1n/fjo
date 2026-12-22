//! The command that clears a failure, for a report that lists several and gives each one line.
//!
//! What [`render`](super::render) prints is advice for a reader: it has conditions, examples and
//! commands that only find out more. A report's `fix` may be handed to a shell, so it is a command
//! that is complete as it stands and right whenever the failure is what it says, or there is none.

use super::render::Command;
use super::{Error, ErrorKind, WarningFix};
use crate::http::InsecureSource;

/// The command that clears `err`, quoted for a shell (two in turn have a `;` between them), or
/// `None` when no command does: the server's end, a key, a file to correct, a choice to make.
pub fn remedy(err: &Error) -> Option<String> {
    // The instance as it is saved, once that is known: a request knows only its address.
    let here = |words: &str, host: &str| {
        Command::new(words).with_host(err.ctx.instance.as_deref().unwrap_or(host))
    };
    let login = |host: &str| here("auth login", host);
    let command = match err.kind() {
        ErrorKind::NoHostConfigured => Command::new("auth login"),
        ErrorKind::UnknownHost { given, .. } if crate::config::NamedHost::parse(given).is_ok() => {
            Command::new("auth login").with_host(given)
        }
        ErrorKind::NotAuthenticated { host } | ErrorKind::TokenRejected { host, .. } => login(host),
        ErrorKind::UnknownLogin { var: Some(var), .. } => return Some(unset(var, cfg!(windows))),
        ErrorKind::UnknownLogin { host, login: name, var: None, .. } => {
            login(host).with_login(name)
        }
        ErrorKind::WebSessionMissing { host } | ErrorKind::WebSessionExpired { host } => {
            here("auth login --with-password", host)
        }
        ErrorKind::OauthRefreshFailed { host, login, .. } => {
            here("auth login --web", host).with_login(login)
        }
        ErrorKind::CredFilePermissions { path, .. } => {
            let path = crate::dry_run::shell_word(&path.to_string_lossy()).to_string();
            return Some(format!("chmod 600 {path}"));
        }
        ErrorKind::TlsVerificationDisabled { source: InsecureSource::Setting { host } } => {
            Command::new("config unset insecure").with_host(host.as_str())
        }
        ErrorKind::Warning { fix, .. } => return warned(fix),
        _ => return None,
    };
    Some(command.to_string())
}

/// What clears `var` in the shell fjo was started from: PowerShell on Windows.
pub fn unset(var: &str, windows: bool) -> String {
    if windows { format!("Remove-Item Env:{var}") } else { format!("unset {var}") }
}

/// Commands to run in turn. `;` separates them in every shell fjo writes for.
fn in_turn(commands: impl IntoIterator<Item = String>) -> Option<String> {
    let commands: Vec<String> = commands.into_iter().collect();
    (!commands.is_empty()).then(|| commands.join("; "))
}

fn warned(fix: &WarningFix) -> Option<String> {
    match fix {
        WarningFix::LogOut(logout) => in_turn(logout.iter().map(|c| confirmed(c))),
        WarningFix::RenameAlias { name, to, expansion } => in_turn([
            Command::new("alias set").operand(to).operand(expansion).to_string(),
            Command::new("alias delete").operand(name).to_string(),
        ]),
        WarningFix::SetForHost { commands, .. } => in_turn(commands.iter().cloned()),
        // The setting is not applied as it is, so nothing is lost with it.
        WarningFix::SetPref { key, host, edit: None } => {
            let unset = Command::new("config unset").operand(key.as_str());
            Some(match host {
                Some(host) => unset.with_host(host).to_string(),
                None => unset.to_string(),
            })
        }
        WarningFix::RemoveCredentials { .. }
        | WarningFix::RemoveCredentialsOrEntry { .. }
        | WarningFix::ReplaceAlias { .. }
        | WarningFix::CorrectAlias { .. }
        | WarningFix::LogInAs { .. }
        | WarningFix::Unset(_)
        | WarningFix::SetOneOf { .. }
        | WarningFix::UpgradeOrDelete { .. }
        | WarningFix::SetOrDropHeader { .. }
        | WarningFix::SetAgain { .. }
        | WarningFix::SetPref { edit: Some(_), .. }
        | WarningFix::SetCertFirst { .. }
        | WarningFix::RemoveHeader { .. } => None,
    }
}

/// A `fjo auth logout` that asks nothing.
pub fn confirmed(logout: &str) -> String {
    format!("{logout} --yes")
}
