//! `fjo auth token` — the deliberate, single exit through which a token becomes plaintext.
//!
//! `auth status` will not print a token under any flag. This command will, because a script
//! genuinely needs one (`curl -H "Authorization: token $(fjo auth token)"`, a `docker login`,
//! a `git` remote helper). Concentrating that into one obviously-named command is the point: it
//! makes "where can a token leak from?" answerable, and it lets *this* command warn when the
//! destination is a terminal, where the secret lands in scrollback and in any recording.

use clap::Args as ClapArgs;
use forgejo_core::error::Result;

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Chosen;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Print the token for a host. Treat this output as a secret.

Prints the token a command would use: the stored one, or the one in FJO_TOKEN or
FORGEJO_TOKEN when nothing is stored for the host.

On a terminal, a warning is printed first because the token may remain in scrollback
or recordings. Piped output has no trailing newline.

  curl -H \"Authorization: token $(fjo auth token --host git.example.org)\" ...";

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    let mut setup = Setup::load()?;
    let Chosen { host: key, env_secrets_for, .. } = setup.choose(globals)?;
    let login = setup.login(&key, globals.login.as_deref())?;

    let mut creds = setup.credentials(&key, env_secrets_for);
    let token = crate::runtime::read_token(&mut creds, &mut setup.hosts, &key, login.as_deref())?;
    for kind in creds.take_warnings() {
        common::warn(&forgejo_core::Error::new(kind));
    }
    crate::runtime::remember_store(&mut setup.hosts);

    let Some(token) = token else {
        let none = || setup.hosts.not_logged_in(&key);
        return Err(crate::runtime::job_token_elsewhere(&key, &setup.hosts, common::env())
            .unwrap_or_else(none));
    };

    // The bug this prevents: printing the stored value verbatim. For an OAuth session that
    // value is a document containing *both* tokens, and the refresh token is the one that must
    // never leave this machine — it is the session, where the access token is an hour of it.
    let credential = common::Credential::new(token);
    let Some(secret) = credential.secret() else {
        return Err(support::usage(format!(
            "the login on {key} signs its requests with an SSH key and has no token to print; \
             for a program that needs one, {}",
            common::token_instead(&key)
        )));
    };

    let term = Term::detect();
    let out = Emit::plain(globals).bind(&term);
    if let Some(warning) = scrollback_warning(globals, &out) {
        support::note(&term, &warning);
    }
    if credential.session().is_some() {
        support::note(
            &term,
            "note: this is an OAuth access token and expires within the hour; for a script or \
             a CI job, create a token in the web UI instead",
        );
    }

    print(out, secret)
}

/// The warning for a token about to land on a terminal, or `None` when `out` is a pipe or
/// `--output`'s file: there it is in no scrollback, and saying so would be false.
fn scrollback_warning(globals: &GlobalOpts, out: &Emit) -> Option<String> {
    out.term().tty.then(|| {
        format!(
            "warning: this token is now in your terminal's scrollback; `{} | pbcopy` or a pipe \
             keeps it out of your history",
            support::Reach::of(globals).without_sudo("auth token")
        )
    })
}

/// The token, with a newline for a human and none for a pipe or a file. `$(fjo auth token)`
/// strips a trailing newline anyway, but `read -r -N` and a `curl --config -` do not, and a stray
/// byte in an `Authorization` header is a 401 nobody can explain.
/// Whether it is a human is [`Emit::term`]'s answer: the terminal, or a pipe for `--output`'s
/// file.
fn print(mut out: Emit, token: &str) -> Result<()> {
    if out.term().tty { out.line(token) } else { out.text(token) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `fjo auth token --output token.txt` run at a terminal writing the
    /// newline meant for the person at it into the file, a stray byte in whatever header the
    /// file is read into.
    #[test]
    fn a_token_saved_to_a_file_has_no_newline() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("token.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let tty = Term::tty(80);
        print(Emit::plain(&g).bind(&tty), "s3cret").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "s3cret");
    }

    /// Bug this prevents: `fjo auth token --output token.txt` (or a pipe) warning that the token
    /// is now in the terminal's scrollback, when it went to a file or a program instead.
    #[test]
    fn the_scrollback_warning_is_only_for_a_token_printed_on_a_terminal() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let to_file =
            GlobalOpts { output: Some(dir.path().join("token.txt")), ..GlobalOpts::default() };
        let plain = GlobalOpts::default();
        let tty = Term::tty(80);
        assert!(scrollback_warning(&plain, &Emit::plain(&plain).bind(&tty)).is_some());
        assert_eq!(scrollback_warning(&to_file, &Emit::plain(&to_file).bind(&tty)), None);
        assert_eq!(scrollback_warning(&plain, &Emit::plain(&plain).bind(&Term::piped())), None);
    }
}
