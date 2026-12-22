//! `fjo doctor` — whether fjo is set up to work here, and what to run where it is not.
//!
//! # What it promises
//!
//! * **It reports on what a command here would use**: the host the flags, the environment, the
//!   checkout and `hosts.toml` select ([`crate::runtime::locate`], the one resolution every command
//!   runs), its connection settings, its credential, the repository, git, SSH and the installed
//!   completion scripts. Every other saved host is left alone: no request, no keyring read.
//!   `fjo auth status` checks every saved login.
//! * **It writes nothing.** The requests go through [`Runtime::inspect`], which never renews an
//!   OAuth session, never saves `hosts.toml`, never asks, and withholds anything that would
//!   write; git runs only read-only subcommands. So `fjo --dry-run doctor` is the same run.
//! * **A `fix` can be handed to a shell**: a complete, quoted command that clears what the check
//!   found, whatever else is true here, or null ([`forgejo_core::error::remedy`]). Where the way out
//!   depends on something only the reader knows, the detail says what and names the command.
//! * **No secret is printed**: names and places only, as `auth status` prints them.
//!
//! The report is a list (`name status detail fix`), so `--json`, `--csv`, `--jq` and `--template`
//! work as for any list. Any failed check makes the exit code 1, `--json` or not; a warning alone
//! does not.
//!
//! [`Runtime::inspect`]: crate::runtime::Runtime::inspect

pub mod check;
mod offline;
mod online;

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_core::config::Env;
use forgejo_core::error::Result;

use self::check::Check;
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;

pub(crate) use self::check::FIELDS;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Only the checks that need no network: skip the instance, account and repository
    #[arg(long)]
    pub offline: bool,
}

const LONG_HELP: &str = "\
Check that fjo is set up to work here, and print what to run where it is not.

Checks fjo itself, config.toml and hosts.toml, the environment, the host a command
here would use (and why), its connection settings, whether it answers, whether your
credential works, the repository, git and its credential helper, SSH remotes, and
the installed completion scripts.

Only the selected host is contacted; use `fjo auth status` to check every saved
login, and `fjo upgrade --check` to look for a newer fjo. Nothing is written: no
token is renewed and no file changes. Exits 1 when a check fails.

  fjo doctor
  fjo doctor -R git.example.org/owner/repo
  fjo doctor --offline
  fjo doctor --json name,status,fix --jq '.[] | select(.status == \"failed\")'";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    // From here every git context and client withholds what would write, and nothing asks.
    crate::session::begin_inspect();
    #[cfg(test)]
    let hermetic = forgejo_core::config::MapEnv::new();
    #[cfg(test)]
    let (env, machine): (&dyn Env, Machine) = match crate::runtime::testing::active() {
        true => (&hermetic, Machine::default()),
        false => (&crate::env::PROCESS, Machine::here(&crate::env::PROCESS)),
    };
    #[cfg(not(test))]
    let (env, machine): (&dyn Env, Machine) =
        (&crate::env::PROCESS, Machine::here(&crate::env::PROCESS));
    let local = offline::Local::load(globals, env);
    let checks = collect(globals, args, &local, &machine);

    let term = crate::runtime::term_without_runtime(
        globals,
        local.config.as_ref().ok(),
        local.selected().map(|s| &s.host),
    );
    let mut emit = emit.bind(&term);
    let verdict = check::verdict(&checks, online::rerun(globals, args.offline));
    crate::cmd::support::print_and_end(verdict, || check::show(&mut emit, &checks))
}

/// What the report says about this machine rather than about a host: where this executable is,
/// which `fjo` `PATH` finds, and the installed completion scripts.
#[derive(Debug, Default)]
struct Machine {
    exe: Option<PathBuf>,
    on_path: Option<PathBuf>,
    /// Each installed script's shell, path and text.
    completions: Vec<(String, PathBuf, Option<String>)>,
}

impl Machine {
    fn here(env: &dyn Env) -> Self {
        let exe = std::env::current_exe().ok();
        let exe_dir =
            exe.as_ref().and_then(|e| e.parent().map(Path::to_path_buf)).unwrap_or_default();
        let host = crate::cmd::upgrade::guard::Host::from_env();
        let completions = crate::cmd::upgrade::completions::installed(&host, &exe_dir)
            .into_iter()
            .map(|f| {
                let text = crate::cmd::completion::read_script(&f.path);
                (f.shell.to_owned(), f.path, text)
            })
            .collect();
        Self {
            on_path: offline::find_on_path(env.get_os("PATH"), env.get("PATHEXT")),
            exe,
            completions,
        }
    }
}

/// Every check, in report order.
fn collect(
    globals: &GlobalOpts,
    args: &Args,
    local: &offline::Local<'_>,
    machine: &Machine,
) -> Vec<Check> {
    let refused = offline::refusal(local.git.as_ref());
    let mut checks = vec![
        offline::fjo(machine.exe.as_deref(), machine.on_path.as_deref()),
        offline::config(local),
        offline::environment(local.env, local.hosts()),
        offline::host(local),
        offline::connection(globals, local),
    ];
    let warnings = if args.offline {
        checks.extend(online::skipped("--offline"));
        Vec::new()
    } else if local.selected().is_none() {
        checks.extend(online::skipped("no host selected"));
        Vec::new()
    } else {
        let (online, warnings) = online::checks(globals, refused.is_some());
        checks.extend(online);
        warnings
    };
    checks.push(offline::git(local.git.as_ref(), local, refused.as_deref()));
    checks.extend(offline::ssh(local.git.as_ref(), local));
    let program = offline::program(machine.exe.as_deref(), machine.on_path.as_deref());
    checks.push(offline::completion(&machine.completions, &program));
    checks.sort_by_key(|c| c.name);
    online::absorb(&mut checks, &warnings);
    checks
}

#[cfg(test)]
mod tests;
