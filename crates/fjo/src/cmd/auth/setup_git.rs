//! `fjo auth setup-git` — teach `git` to authenticate with the token `fjo` already has.
//!
//! Without this, a user who has just run `fjo auth login` still gets a password prompt from
//! `git push`, and the obvious "fix" is to paste the token into the remote URL — where it ends up
//! in `.git/config`, in `git remote -v` output, and in every screenshot of the repository.

use std::path::Path;

use clap::Args as ClapArgs;
use forgejo_core::config::{HostEntry, HostKey, HostPart, Hosts, Insecure};
use forgejo_core::context::GitCtx;
use forgejo_core::context::git::{GitIo, GitTls, InstanceRoot};
use forgejo_core::dry_run::{Withheld, WithheldCommand, shell_word};
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result, TargetsPhase, local_failure};

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Configure every host fjo has a login for
    #[arg(long)]
    pub all: bool,

    /// Keep the host's other credential helpers, and add fjo's after them
    #[arg(long)]
    pub keep_helpers: bool,

    /// Write to this repository's Git configuration, not your global one
    #[arg(long)]
    pub local: bool,
}

const LONG_HELP: &str = "\
Configure Git to authenticate over HTTPS using your saved fjo token.

Writes a host-specific credential helper to your global Git configuration, or
with --local to that of the repository you are in (or --cwd names). Other hosts
are unchanged. Avoid tokens in remote URLs: they can appear in .git/config and
git remote -v output.

fjo's helper replaces the others for the host. With --keep-helpers it comes
after them: git asks them first, and also hands them what fjo answered, so one
that saves credentials keeps a copy of your token.

A ca_file or client certificate set for the host is written for Git as well, and
Git then follows no redirect from the host: give a remote with a renamed
repository's old address the new one with git remote set-url. The insecure setting is not written:
that would turn certificate checks off for every program that uses Git.

  fjo auth setup-git --host git.example.org
  fjo auth setup-git --host git.example.org --dry-run   # show the git config commands
  fjo auth setup-git --all
  fjo auth setup-git --local --keep-helpers";

/// The Git configuration to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Global,
    /// The repository's in the work directory.
    Local,
}

impl Scope {
    const fn flag(self) -> &'static str {
        match self {
            Self::Global => "--global",
            Self::Local => "--local",
        }
    }
}

/// What becomes of the host's other credential helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Helpers {
    Replace,
    Keep,
}

/// What one host needs: `git config` arguments after the scope, and what to say about it.
#[derive(Debug, PartialEq, Eq)]
struct HostSteps {
    key: HostKey,
    steps: Vec<Vec<String>>,
    notes: Vec<String>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    if args.all && globals.host.is_some() {
        return Err(support::usage("--all configures every host: leave out --host"));
    }
    let mut setup = Setup::load()?;
    let git = crate::runtime::work_dir_git();
    let scope = if args.local { Scope::Local } else { Scope::Global };
    if scope == Scope::Local && git.git_dir()?.is_none() {
        return Err(support::usage(
            "--local writes to a repository's configuration, and this is not one: run it in a \
             checkout, or name one with --cwd",
        ));
    }
    let keys =
        if args.all { every_host(&setup.hosts)? } else { vec![one_host(&mut setup, globals)?] };
    let writer = Writer {
        git: git.as_ref(),
        scope,
        helpers: if args.keep_helpers { Helpers::Keep } else { Helpers::Replace },
        helper: helper_command()?,
    };

    crate::runtime::block_on_value(async {
        let hosts = &setup.hosts;
        // Everything is read before anything is written.
        let plan =
            Plan::resolve(&keys, async |key: &HostKey| writer.plan(hosts, key), |h| h.key.clone())
                .await?;
        let mut out = Emit::plain(globals);
        plan.run(async |host: HostSteps| {
            for note in &host.notes {
                support::warn(note);
            }
            writer.write(&host)?;
            if crate::session::dry_run().is_some() {
                return Ok(());
            }
            out.line(&format!("git will now authenticate to {} with your fjo token", host.key))
        })
        .await
        .map_err(|e| again_per_host(e, &keys, args))?;
        if crate::session::dry_run().is_some() {
            return Ok(());
        }
        out.line(&format!("Helper: {}", writer.helper))
    })
}

/// `e`, with the commands that set up the hosts that failed, as `args` asked: this command names
/// one host at a time, so running it again "for these alone" takes one each.
fn again_per_host(e: Error, hosts: &[HostKey], args: &Args) -> Error {
    let words = if args.local { "auth setup-git --local" } else { "auth setup-git" };
    let again = |host: &str| {
        let again = Command::new(words).with_host(host);
        if args.keep_helpers { again.flag("--keep-helpers") } else { again }
    };
    match *e.kind {
        ErrorKind::TargetsFailed { phase: TargetsPhase::Act, failed, total, .. } => {
            let retry = failed.iter().map(|(host, _)| again(host)).collect();
            let phase = TargetsPhase::Act;
            let kind = ErrorKind::TargetsFailed { phase, failed, total, retry };
            Error { kind: Box::new(kind), ..e }
        }
        _ => match hosts {
            [host] => e.with_hint(format!("then run `{}` again", again(host.as_str()))),
            _ => e,
        },
    }
}

/// The host this run is about, unless git could not use its login.
fn one_host(setup: &mut Setup, globals: &GlobalOpts) -> Result<HostKey> {
    let key = setup.choose(globals)?.host;
    if configured(&setup.hosts, &key).is_ok_and(active_login_signs) {
        return Err(support::usage(format!(
            "the active login on {key} signs API requests with an SSH key, which git over HTTPS \
             cannot use: use SSH remotes (`{}`), or {}",
            Command::new("config set git_protocol ssh").with_host(key.as_str()),
            common::token_instead(&key)
        )));
    }
    Ok(key)
}

/// Every host with a login git can use. One whose login signs is said to be left out.
fn every_host(hosts: &Hosts) -> Result<Vec<HostKey>> {
    let logged_in = || hosts.hosts().iter().filter(|h| !h.logins.is_empty());
    if logged_in().next().is_none() {
        return Err(Error::new(ErrorKind::NoHostConfigured));
    }
    let (signing, usable): (Vec<_>, Vec<_>) = logged_in().partition(|h| active_login_signs(h));
    if usable.is_empty() {
        return Err(support::usage(format!(
            "the active login on every host signs API requests with an SSH key, which git over \
             HTTPS cannot use: use SSH remotes (`{}`), or log in with a token",
            Command::new("config set git_protocol ssh")
        )));
    }
    for host in signing {
        support::warn(&format!(
            "note: {} is left out: its active login signs API requests with an SSH key, which git \
             over HTTPS cannot use",
            host.name
        ));
    }
    Ok(usable.into_iter().map(|h| h.name.clone()).collect())
}

fn configured<'a>(hosts: &'a Hosts, key: &HostKey) -> Result<&'a HostEntry> {
    hosts.get(key).ok_or_else(|| support::usage(format!("{key} is not a configured host")))
}

struct Writer<'a> {
    git: &'a dyn GitCtx,
    scope: Scope,
    helpers: Helpers,
    helper: String,
}

impl Writer<'_> {
    fn plan(&self, hosts: &Hosts, key: &HostKey) -> Result<HostSteps> {
        let entry = configured(hosts, key)?;
        let mut steps = self.helper_steps(entry)?;
        for url in needing_the_path(hosts, entry) {
            steps.push(vec![
                "--replace-all".to_owned(),
                format!("credential.{}.useHttpPath", url.trim_end_matches('/')),
                "true".to_owned(),
            ]);
        }
        let mut notes = Vec::new();
        if self.helpers == Helpers::Keep {
            notes.push(format!(
                "note: git also hands your token to the other helpers for {key}, and one that \
                 saves credentials keeps a copy"
            ));
        }
        self.tls_steps(entry, &mut steps, &mut notes)?;
        Ok(HostSteps { key: key.clone(), steps, notes })
    }

    fn helper_steps(&self, entry: &HostEntry) -> Result<Vec<Vec<String>>> {
        let section = format!("credential.{}.helper", entry.url.trim_end_matches('/'));
        let add = vec!["--add".to_owned(), section.clone(), self.helper.clone()];
        match self.helpers {
            // Two invocations, in this order, copying `gh`:
            //
            //   --replace-all <section> ""   resets the list to a single empty entry
            //   --add        <section> <us>  appends ours
            //
            // The empty first entry is not noise: git treats an empty helper value as "discard
            // every helper configured so far", so this makes ours authoritative for this host
            // without disturbing helpers configured for any other. Running only `--add` would
            // leave a stale entry from a previous `setup-git` behind, and git would ask the older
            // one first.
            Helpers::Replace => {
                Ok(vec![vec!["--replace-all".to_owned(), section, String::new()], add])
            }
            // fjo's own earlier entries go, wherever that fjo was: git would run a moved one
            // first, and fail.
            Helpers::Keep => {
                let (mut stale, kept): (Vec<_>, Vec<_>) =
                    self.values(&section)?.into_iter().partition(|v| is_fjo_helper(v));
                // An empty entry alone is what a run without --keep-helpers wrote, and it would
                // discard the helpers this run is to keep. With others after it, it is the user's.
                if kept.iter().all(String::is_empty) {
                    stale.extend(kept);
                }
                stale.dedup();
                let unset =
                    |v: String| vec!["--unset-all".to_owned(), section.clone(), exactly(&v)];
                Ok(stale.into_iter().map(unset).chain([add]).collect())
            }
        }
    }

    /// The host's own CA and client certificate, for git. Never that its certificate goes
    /// unchecked: every program that reads this configuration would stop checking it.
    ///
    /// Those an earlier run wrote for a setting the host no longer has are cleared once their
    /// file is gone. While it is there they may be the user's own, and are left with a note. The
    /// `followRedirects=false` written beside them goes with the last of them; where none are
    /// left to tell whose it is, it is named in a note too.
    fn tls_steps(
        &self,
        entry: &HostEntry,
        steps: &mut Vec<Vec<String>>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        if !entry.settings.insecure.is_verify() {
            notes.push(format!(
                "note: certificate checks are off for {} in fjo (insecure), and stay on in git's \
                 configuration. To have git trust it, run `{}`, then this again",
                entry.name,
                Command::new("config set ca_file FILE").with_host(entry.name.as_str())
            ));
        }
        let Some(root) = InstanceRoot::from_instance_url(&entry.url) else { return Ok(()) };
        if entry.settings.ca_file.is_some() {
            notes.push(GitTls::ca_file_note(entry.name.as_str()));
        }
        let set = GitTls::for_settings(&entry.settings, Insecure::Verify).settings_for(&root);
        if !set.is_empty() {
            notes.push(format!(
                "note: git will follow no redirect from {}, as its certificates are for it alone. \
                 A remote with a renamed repository's old address fails until you give it the new \
                 one with git remote set-url",
                entry.name
            ));
        }
        let still = |key: &str, found: &[String]| {
            format!(
                "note: git still has {key} = {}, which is not set for {} in fjo; if it is not \
                 yours, remove it with git config {} --unset-all {}",
                found.join(", "),
                entry.name,
                self.scope.flag(),
                shell_word(key)
            )
        };
        let (mut cleared, mut kept) = (false, false);
        for key in GitTls::keys_for(&root).filter(|key| !set.iter().any(|(k, _)| k == key)) {
            let found = self.values(&key)?;
            // Written with them, and last among the keys: it goes when they all do, and not
            // before, as git would show a certificate that is still set to wherever it is sent.
            if found == ["false"] && key.ends_with(".followRedirects") {
                if cleared && !kept {
                    steps.push(vec!["--unset-all".to_owned(), key]);
                } else {
                    notes.push(still(&key, &found));
                }
                continue;
            }
            // Only a file is ever cleared: `sslVerify`, say, is the user's own.
            if found.is_empty() || !found.iter().all(|v| Path::new(v).is_absolute()) {
                continue;
            }
            if found.iter().any(|v| Path::new(v).exists()) {
                notes.push(still(&key, &found));
                kept = true;
            } else {
                steps.push(vec!["--unset-all".to_owned(), key]);
                cleared = true;
            }
        }
        // `--replace-all`, as git refuses to set a key that is there twice.
        steps.extend(set.into_iter().map(|(k, v)| vec!["--replace-all".to_owned(), k, v]));
        Ok(())
    }

    /// Every value of `key` in the configuration being written.
    fn values(&self, key: &str) -> Result<Vec<String>> {
        let argv = ["config", self.scope.flag(), "-z", "--get-all", key];
        let out = self.git.exec(&argv.map(Into::into), GitIo::Capture)?;
        // git exits 1 for a key, or a file, that is not there. Anything else fails the write too,
        // which says why.
        Ok(out.stdout.split_terminator('\0').map(str::to_owned).collect())
    }

    /// Take `host`'s steps, all of them or none: git asks for a password where the old helper was
    /// taken out and fjo's is not in.
    fn write(&self, host: &HostSteps) -> Result<()> {
        let key_of = |step: &Vec<String>| step.get(1).cloned().unwrap_or_default();
        let mut keys: Vec<String> = host.steps.iter().map(key_of).collect();
        keys.sort();
        keys.dedup();
        let mut before = Vec::with_capacity(keys.len());
        for key in keys {
            let values = self.values(&key)?;
            before.push((key, values));
        }
        for (at, step) in host.steps.iter().enumerate() {
            let args = self.config(step.clone());
            // Recorded here rather than by the dry run's git, which stops the command at the
            // first write it withholds.
            if let Some(dry_run) = crate::session::dry_run() {
                let dir = match self.scope {
                    Scope::Global => None,
                    Scope::Local => crate::session::checkout_path(None).map(|d| d.into_path_buf()),
                };
                let program = "git".to_owned();
                dry_run.log().withhold(Withheld::Command(WithheldCommand { program, dir, args }));
                continue;
            }
            let Err(why) = self.git(&args) else { continue };
            let changed: Vec<String> = host.steps[..at].iter().map(key_of).collect();
            before.retain(|(key, _)| changed.contains(key));
            let left = match self.put_back(&before) {
                Ok(()) => "its configuration is as it was".to_owned(),
                Err(e) => format!("putting back what was there failed too: {e}"),
            };
            let what = format!("could not set up git for {}", host.key);
            return Err(local_failure(&what, format!("{why}; {left}")));
        }
        Ok(())
    }

    /// Have each key hold the values it had.
    fn put_back(&self, before: &[(String, Vec<String>)]) -> std::result::Result<(), String> {
        for (key, values) in before {
            if !self.values(key).is_ok_and(|now| now.is_empty()) {
                self.git(&self.config(vec!["--unset-all".to_owned(), key.clone()]))?;
            }
            for value in values {
                self.git(&self.config(vec!["--add".to_owned(), key.clone(), value.clone()]))?;
            }
        }
        Ok(())
    }

    /// The arguments that take `step` in the configuration being written.
    fn config(&self, step: Vec<String>) -> Vec<String> {
        ["config", self.scope.flag()].map(str::to_owned).into_iter().chain(step).collect()
    }

    /// Run `git args`; what failed, and what git said of it.
    fn git(&self, args: &[String]) -> std::result::Result<(), String> {
        let argv: Vec<_> = args.iter().map(Into::into).collect();
        let failed = |why: &str| format!("`git {}` failed: {why}", args.join(" "));
        match self.git.exec(&argv, GitIo::Capture) {
            Ok(out) if out.ok => Ok(()),
            Ok(out) => Err(failed(out.stderr.trim())),
            Err(e) => Err(failed(&e.to_string())),
        }
    }
}

/// Whether `value` is a helper entry some fjo wrote, wherever that fjo was.
fn is_fjo_helper(value: &str) -> bool {
    fjo_of_helper(value).is_some()
}

/// Whether git asks some fjo for the credentials of `url`.
pub(super) fn is_set_for(git: &dyn GitCtx, url: &str) -> bool {
    git.try_run(&["config", "--get-urlmatch", "credential.helper", url])
        .is_ok_and(|out| out.ok && is_fjo_helper(out.stdout.trim()))
}

/// The fjo that the helper entry `value` runs, if some fjo wrote it ([`helper_for`]).
pub(crate) fn fjo_of_helper(value: &str) -> Option<std::path::PathBuf> {
    let exe = value.strip_prefix('!')?.strip_suffix(" auth git-credential")?;
    // One word to a shell: a quoted path, or one with nothing to quote.
    let unquoted = exe.strip_prefix('\'').and_then(|e| e.strip_suffix('\'')).unwrap_or(exe);
    let exe = unquoted.replace(r"'\''", "'");
    if helper_for(&exe) != value {
        return None;
    }
    let name = exe.rsplit(['/', '\\']).next().unwrap_or_default();
    matches!(name, "fjo" | "fjo.exe").then(|| exe.into())
}

/// The extended regular expression that matches exactly `value`, as `git config` takes one.
fn exactly(value: &str) -> String {
    let mut out = String::from("^");
    for c in value.chars() {
        if r"\.^$|?*+()[{".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out + "$"
}

/// Whether the login the helper answers with, `entry`'s active one or else its only one, signs its
/// requests, so that there is no token for git. By the advisory `kind`: nothing is read from the
/// keyring, and the helper itself decides by the credential.
pub(crate) fn active_login_signs(entry: &HostEntry) -> bool {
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

    /// Bug this prevents: `--keep-helpers` removing another tool's helper (`gh`'s ends as fjo's
    /// does), or leaving the one a fjo since moved wrote, which git runs first and fails on.
    #[test]
    fn a_helper_is_fjos_whatever_path_it_had() {
        for exe in ["/a/fjo", "/a b/fjo", "/it's/fjo", "/b/fjo.exe", r"C:\Program Files\fjo.exe"] {
            assert_eq!(fjo_of_helper(&helper_for(exe)).as_deref(), Some(Path::new(exe)));
        }
        for other in [
            "",
            "store",
            "!/usr/bin/gh auth git-credential",
            "!/a/notfjo auth git-credential",
            "!/a/fjo auth git-credential --mine",
            "!/opt/wrap /a/fjo auth git-credential",
            "!'/a/x' '/a/fjo' auth git-credential",
        ] {
            assert!(!is_fjo_helper(other), "{other}");
        }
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
