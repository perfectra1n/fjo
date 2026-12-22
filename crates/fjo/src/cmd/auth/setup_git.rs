//! `fjo auth setup-git` — teach `git` to authenticate with the token `fjo` already has.
//!
//! Without this, a user who has just run `fjo auth login` still gets a password prompt from
//! `git push`, and the obvious "fix" is to paste the token into the remote URL — where it ends up
//! in `.git/config`, in `git remote -v` output, and in every screenshot of the repository.

#[cfg(not(test))]
use std::process::Command as Process;

use clap::Args as ClapArgs;
use forgejo_core::config::{HostEntry, HostPart, Hosts};
use forgejo_core::dry_run::{Withheld, WithheldCommand, shell_word};
use forgejo_core::error::Result;
use forgejo_core::error::render::Command;

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Configure Git to authenticate over HTTPS using your saved fjo token.

Writes a host-specific credential helper to your global Git configuration.
Other hosts and helpers are unchanged. Avoid tokens in remote URLs: they can
appear in .git/config and git remote -v output.

  fjo auth setup-git --host git.example.org
  fjo auth setup-git --host git.example.org --dry-run   # show the git config commands";

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    let mut setup = Setup::load()?;
    let key = setup.choose(globals)?.host;
    let entry = setup
        .hosts
        .get(&key)
        .ok_or_else(|| support::usage(format!("{key} is not a configured host")))?;

    if active_login_signs(entry) {
        return Err(support::usage(format!(
            "the active login on {key} signs API requests with an SSH key, which git over HTTPS \
             cannot use: use SSH remotes (`{}`), or {}",
            Command::new("config set git_protocol ssh").with_host(key.as_str()),
            common::token_instead(&key)
        )));
    }

    let helper = helper_command()?;
    let section = format!("credential.{}.helper", entry.url.trim_end_matches('/'));

    // Two invocations, in this order, copying `gh`:
    //
    //   --replace-all <section> ""   resets the list to a single empty entry
    //   --add        <section> <us>  appends ours
    //
    // The empty first entry is not noise: git treats an empty helper value as "discard every
    // helper configured so far", so this makes ours authoritative for this host without
    // disturbing helpers configured for any other. Running only `--add` would leave a stale
    // entry from a previous `setup-git` behind, and git would ask the older one first.
    let mut steps: Vec<Vec<String>> = vec![
        vec![
            "config".to_owned(),
            "--global".to_owned(),
            "--replace-all".to_owned(),
            section.clone(),
            String::new(),
        ],
        vec![
            "config".to_owned(),
            "--global".to_owned(),
            "--add".to_owned(),
            section,
            helper.clone(),
        ],
    ];

    for url in needing_the_path(&setup.hosts, entry) {
        steps.push(vec![
            "config".to_owned(),
            "--global".to_owned(),
            format!("credential.{}.useHttpPath", url.trim_end_matches('/')),
            "true".to_owned(),
        ]);
    }

    // `git config --global` is run directly rather than through a checkout's `GitCtx`, so the
    // dry run records the steps itself; the report prints them as pasteable `git` lines.
    if let Some(dry_run) = crate::session::dry_run() {
        let log = dry_run.log();
        for step in &steps {
            log.withhold(Withheld::Command(WithheldCommand {
                program: "git".to_owned(),
                dir: None,
                args: step.clone(),
            }));
        }
        return Ok(());
    }

    for step in &steps {
        run_git(step)?;
    }
    let mut out = Emit::plain(globals);
    out.line(&format!("git will now authenticate to {key} with your fjo token"))?;
    out.line(&format!("Helper: {helper}"))
}

/// Whether the login the helper answers with, `entry`'s active one or else its only one, signs its
/// requests, so that there is no token for git. By the advisory `kind`: nothing is read from the
/// keyring, and the helper itself decides by the credential.
fn active_login_signs(entry: &HostEntry) -> bool {
    let active = entry.active_login.as_deref().and_then(|user| entry.login(user));
    let answering = match (active, entry.logins.as_slice()) {
        (Some(login), _) | (None, [login]) => Some(login),
        (None, _) => None,
    };
    answering.is_some_and(|l| l.kind.as_deref() == Some(common::SIGNED_KIND))
}

/// The instances git has to send a repository's path about when it uses `entry`.
///
/// A subpath install shares its authority with anything else behind the same proxy, and git only
/// sends the path to a helper when asked to. Without it, instances at `example.org/a` and
/// `example.org/b` are indistinguishable to the helper, which then answers nothing. The one at
/// the root needs it as much as the others once there are others, whichever was set up first.
fn needing_the_path<'a>(hosts: &'a Hosts, entry: &'a HostEntry) -> Vec<&'a str> {
    let here = entry.name.as_read();
    let mut sharing =
        hosts.hosts().iter().filter(|h| h.name.same_host(here.authority(), HostPart::Authority));
    // As the helper reads a saved name: `https://h.example/` has no subpath.
    let is_root = |h: &HostEntry| h.name.as_read().subpath().is_empty();
    if is_root(entry) {
        return if sharing.count() > 1 { vec![&entry.url] } else { Vec::new() };
    }
    let root = sharing.find(|h| is_root(h));
    [Some(entry), root].into_iter().flatten().map(|h| h.url.as_str()).collect()
}

/// The value git stores, e.g. `!/usr/local/bin/fjo auth git-credential`.
///
/// A leading `!` makes git run the string as a shell command rather than looking for
/// `git-credential-<name>` on `$PATH`. The absolute path of *this* executable is used rather than
/// the bare word `fjo`, so a user running `./target/debug/fjo` does not end up with a git
/// configuration pointing at some other `fjo` on their `$PATH`.
fn helper_command() -> Result<String> {
    let exe = std::env::current_exe().map_err(|e| {
        support::usage(format!(
            "cannot find the fjo executable path for the Git credential helper: {e}"
        ))
    })?;
    Ok(helper_for(&exe.display().to_string()))
}

/// git runs the value through a shell, so the path is quoted for one.
fn helper_for(exe: &str) -> String {
    format!("!{} auth git-credential", shell_word(exe))
}

/// `git config --global` has no equivalent on [`forgejo_core::context::GitCtx`], which exposes
/// the read paths plus a repository-*local* setter. Shelling out here is deliberate and narrow: it
/// is a write to the user's own git configuration, not remote-URL parsing, which
/// `docs/porcelain-conventions.md` reserves to `forgejo_core::context`.
#[cfg(not(test))]
fn run_git(args: &[String]) -> Result<()> {
    let out = Process::new("git").args(args).output().map_err(|e| {
        support::usage(format!("could not run git ({e}); it has to be installed for this to work"))
    })?;
    if !out.status.success() {
        return Err(support::usage(format!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// A unit test would write the git configuration of whoever runs the tests.
#[cfg(test)]
fn run_git(args: &[String]) -> Result<()> {
    panic!("a unit test ran `git {}` for real", args.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a helper entry that names the bare word `fjo`, so a developer testing
    /// `./target/debug/fjo auth setup-git` silently configures git to use whatever other `fjo`
    /// is first on `$PATH` — or none at all.
    #[test]
    fn the_helper_names_this_executable_absolutely() {
        let helper = helper_command().unwrap();
        assert!(helper.starts_with('!'), "{helper}");
        assert!(helper.ends_with(" auth git-credential"), "{helper}");
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert!(helper.contains(exe.trim_matches('\'')), "{helper}");
    }

    /// Bug this prevents: a path containing a space becoming two shell words, so git reports
    /// `credential helper '!/Users/a' not found` and nobody connects that to the space in
    /// `/Users/a b/bin/fjo`.
    #[test]
    fn a_path_a_shell_would_split_is_quoted() {
        assert_eq!(helper_for("/a b/fjo"), "!'/a b/fjo' auth git-credential");
        assert_eq!(helper_for("/a/fjo"), "!/a/fjo auth git-credential");
        assert_eq!(helper_for("/it's/fjo"), r"!'/it'\''s/fjo' auth git-credential");
        assert_eq!(helper_for("/r&d (old)/fjo"), "!'/r&d (old)/fjo' auth git-credential");
        assert_eq!(helper_for("/r&d/fjo"), "!'/r&d/fjo' auth git-credential");
    }
}
