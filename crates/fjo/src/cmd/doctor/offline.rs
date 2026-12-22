//! The checks that need no network: each a small function over what was read from disk, the
//! environment and git, so a test hands it exactly the state it is about.

use std::path::{Path, PathBuf};

use forgejo_core::config::{
    Config, ConfigDirSource, CredentialStore, Env, GitProtocol, HostEntry, HostKey, Hosts,
    Insecure, NamedHost, Origin, PrefKey, SavedTwice, Unsaveable,
};
use forgejo_core::context::remote_url::{self, Resolution};
use forgejo_core::context::{GitCtx, RepoContext};
use forgejo_core::error::render::{self, Command};
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::TlsPolicy;

use super::check::{Check, CheckName, Fix, explained};
use crate::global::GlobalOpts;
use crate::runtime::Chosen;

/// Everything the local checks read, read once.
pub struct Local<'a> {
    pub env: &'a dyn Env,
    /// The configuration directory and what chose it.
    pub dir: Result<(PathBuf, ConfigDirSource)>,
    pub config: Result<Config>,
    /// `hosts.toml`, once `config.toml` loaded (it names the directory).
    pub hosts: Option<Result<Hosts>>,
    /// What loading either file warned about.
    pub file_warnings: Vec<Error>,
    /// The host and repository a command here would use, once both files loaded.
    pub selection: Option<Result<(Chosen, Option<RepoContext>)>>,
    /// git in `--cwd` or here, withholding any write.
    pub git: Box<dyn GitCtx>,
    /// The remote repository resolution would read the repository from, when it names a host
    /// no saved host is: what a command needing the repository here would stop on.
    pub unresolved_remote: Option<String>,
}

impl<'a> Local<'a> {
    /// Read the configuration and work out the selection, as `Runtime::new` would, without a
    /// credential.
    pub fn load(globals: &GlobalOpts, env: &'a dyn Env) -> Self {
        let git = crate::runtime::work_dir_git();
        let dir = forgejo_core::config::config_dir_from(env);
        let mut config = load_config(env);
        let mut hosts = config.as_ref().ok().map(load_hosts);
        let mut file_warnings = Vec::new();
        if let Some(Ok(h)) = &mut hosts {
            file_warnings.extend(h.take_warnings().into_iter().map(Error::new));
            // So that every command this report prints names a host as it is reached.
            crate::runtime::spell_hosts(h);
            if let Ok(c) = &mut config {
                c.for_hosts(h);
                file_warnings.extend(c.unusable().into_iter().map(Error::new));
                file_warnings.extend(c.ignored_sections(h).into_iter().map(Error::new));
            }
        }
        let selection = match &mut hosts {
            Some(Ok(h)) => Some(crate::runtime::locate(globals, h, git.as_ref(), env)),
            Some(Err(_)) | None => None,
        };
        let resolved = matches!(&selection, Some(Ok((_, Some(_)))));
        let unresolved_remote = match &mut hosts {
            Some(Ok(h)) if !resolved => unresolved_remote(globals, h, git.as_ref(), env),
            _ => None,
        };
        Self { env, dir, config, hosts, file_warnings, selection, git, unresolved_remote }
    }

    /// `hosts.toml`, when it loaded.
    pub fn hosts(&self) -> Option<&Hosts> {
        self.hosts.as_ref().and_then(|h| h.as_ref().ok())
    }

    /// The selection, when there is one.
    pub fn selected(&self) -> Option<&Chosen> {
        self.selection.as_ref().and_then(|s| s.as_ref().ok()).map(|(chosen, _)| chosen)
    }

    /// The selected host's entry, when it has one.
    pub fn entry(&self) -> Option<&HostEntry> {
        self.hosts()?.get(&self.selected()?.host)
    }
}

/// The remote repository resolution stops on because its host is no saved host's, if it does.
fn unresolved_remote(
    globals: &GlobalOpts,
    hosts: &mut Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Option<String> {
    match crate::runtime::repo_here(globals, hosts, git, env).err()?.kind() {
        ErrorKind::RemoteHostUnknown { remote, .. } => Some(remote.clone()),
        _ => None,
    }
}

fn load_config(env: &dyn Env) -> Result<Config> {
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return crate::runtime::testing::config().map(|(c, _)| c);
    }
    Config::load(env)
}

fn load_hosts(config: &Config) -> Result<Hosts> {
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return crate::runtime::testing::config().map(|(_, h)| h);
    }
    Hosts::load_at(&config.hosts_path())
}

// ---------------------------------------------------------------------------------------- fjo

/// This executable, and whether `fjo` on `PATH` is this one: completion scripts and the git
/// credential helper call `fjo` by name (or by the path `auth setup-git` wrote).
pub fn fjo(exe: Option<&Path>, on_path: Option<&Path>) -> Check {
    let version =
        format!("fjo {} (forgejo-api {})", env!("CARGO_PKG_VERSION"), crate::spec_version());
    let Some(exe) = exe else {
        return Check::ok(CheckName::Fjo, version);
    };
    let detail = format!("{version} at {}", exe.display());
    match on_path {
        Some(found) if same_file(found, exe) => Check::ok(CheckName::Fjo, detail),
        // No command fixes the order of PATH; the detail names both files, the one shell
        // completion and git run first.
        Some(found) => Check::warning(
            CheckName::Fjo,
            format!("`fjo` on PATH is {}, not this one ({detail})", found.display()),
            None,
        ),
        None => Check::warning(
            CheckName::Fjo,
            format!("no `fjo` on PATH, which shell completion runs ({detail})"),
            None,
        ),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The first `fjo` on `path` a shell would run: a file that is executable (the execute bit on
/// Unix), tried on Windows with each of `pathext`'s extensions (`PATHEXT`, or cmd.exe's default
/// when it is unset), as cmd.exe and PowerShell look a command up.
pub fn find_on_path(path: Option<std::ffi::OsString>, pathext: Option<String>) -> Option<PathBuf> {
    use is_executable::IsExecutable;
    let names = command_names(cfg!(windows), pathext.as_deref());
    std::env::split_paths(&path?)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)).collect::<Vec<_>>())
        .find(|p| p.is_file() && p.is_executable())
}

/// The file names `fjo` is looked up as: `fjo` itself, and on Windows `fjo` with each extension
/// of `pathext` (`.COM;.EXE;.BAT;.CMD` when unset or empty).
fn command_names(windows: bool, pathext: Option<&str>) -> Vec<String> {
    if !windows {
        return vec!["fjo".to_owned()];
    }
    let exts = pathext.filter(|p| !p.trim().is_empty()).unwrap_or(".COM;.EXE;.BAT;.CMD");
    exts.split(';')
        .map(str::trim)
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .map(|e| format!("fjo{}", e.to_ascii_lowercase()))
        .collect()
}

// ------------------------------------------------------------------------------------- config

/// `config.toml` and `hosts.toml`: where they are, that they parse, and what loading them warned.
pub fn config(local: &Local<'_>) -> Check {
    let (dir, source) = match &local.dir {
        Ok(d) => d,
        Err(e) => return Check::from_error(CheckName::Config, None, e),
    };
    if let Some(e) =
        local.config.as_ref().err().or(local.hosts.as_ref().and_then(|h| h.as_ref().err()))
    {
        return Check::from_error(CheckName::Config, None, e);
    }
    let mut detail = format!("{} (from {})", dir.display(), source.describe());
    let mut problems = saving(local.hosts(), &mut detail);
    problems.extend(local.hosts().map(twice).unwrap_or_default());
    // An alias a command of the same name now hides never runs: said with the rest, its fix
    // both steps (save it under a free name, then remove it).
    let aliases = local.config.as_ref().map(Config::aliases).unwrap_or_default();
    let hidden: Vec<(Error, Option<Fix>)> = local
        .config
        .as_ref()
        .map(crate::cmd::alias::shadowed)
        .unwrap_or_default()
        .iter()
        .map(|(name, expansion)| {
            let fix = Fix::all([
                Fix::fjo(
                    Command::new("alias set")
                        .operand(&crate::cmd::alias::free_name(&aliases, name))
                        .operand(expansion),
                ),
                Fix::fjo(Command::new("alias delete").operand(name)),
            ]);
            (crate::cmd::alias::shadow_warning(&aliases, name, expansion), fix)
        })
        .collect();
    let warned = local.file_warnings.iter().map(|e| (explained(e), Fix::from_error(e)));
    problems.extend(warned);
    problems.extend(hidden.into_iter().map(|(e, fix)| (render::error_headline(&e), fix)));
    warn_of(CheckName::Config, detail, "; ", problems)
}

/// `detail`, with every problem and every fix: fixing the first only to meet the second on the
/// next run is a slower way to the same place.
fn warn_of(
    name: CheckName,
    detail: String,
    then: &str,
    problems: Vec<(String, Option<Fix>)>,
) -> Check {
    if problems.is_empty() {
        return Check::ok(name, detail);
    }
    let (said, fixes): (Vec<String>, Vec<Option<Fix>>) = problems.into_iter().unzip();
    let fix = Fix::all(fixes.into_iter().flatten());
    Check::warning(name, format!("{detail}{then}{}", said.join("; ")), fix)
}

/// Whether fjo could save `hosts.toml`. A file someone else keeps (a dotfiles or a secrets
/// manager) is as they want it, and is only said.
fn saving(hosts: Option<&Hosts>, detail: &mut String) -> Vec<(String, Option<Fix>)> {
    match hosts.and_then(Hosts::unsaveable) {
        None => Vec::new(),
        Some(Unsaveable::Managed { target }) => {
            detail.push_str(&format!(
                "; hosts.toml is a link to {}, which fjo may not change, so logging in and out is \
                 done where that file is kept",
                target.display()
            ));
            Vec::new()
        }
        Some(Unsaveable::Directory { dir }) => vec![(
            format!("fjo may not write to {}, so no login can be saved", dir.display()),
            closed_by_mode(&dir).then(|| Fix::shell(&["chmod", "u+wx", &dir.to_string_lossy()])),
        )],
    }
}

/// Whether `dir` is this user's own and its mode is what keeps them out, which `chmod` changes.
fn closed_by_mode(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = rustix::process::geteuid().as_raw();
        std::fs::metadata(dir).is_ok_and(|m| m.uid() == me && m.mode() & 0o300 != 0o300)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

/// Every host saved under two names: a remote on it is then refused, as either could be meant.
fn twice(hosts: &Hosts) -> Vec<(String, Option<Fix>)> {
    let said = |twice: SavedTwice<'_>| {
        let (keep, drop) = twice.names();
        let problem = format!("{keep} and {drop} are saved for the same instance");
        match twice.removal() {
            Some(logout) => (problem, Fix::all(logout.into_iter().map(Fix::rendered))),
            None => (format!("{problem}; {}", twice.choice()), None),
        }
    };
    hosts.saved_twice().into_iter().map(said).collect()
}

// -------------------------------------------------------------------------------- environment

/// The variables fjo reads that choose where a command goes and as whom, in the order a report
/// lists them.
const READ: &[&str] = &[
    "FJO_HOST",
    "FORGEJO_HOST",
    "FJ_FALLBACK_HOST",
    "FJO_TOKEN",
    "FORGEJO_TOKEN",
    "FJO_WEB_SESSION",
    "FJO_REPO",
    "FORGEJO_REPO",
    "FJO_USER",
    "FORGEJO_USER",
    "FJO_CONFIG_DIR",
    "FJO_CREDENTIAL_STORE",
    "FJO_ERROR_FORMAT",
    "FJO_PROMPT_DISABLED",
];

/// Proxy variables, reported with any password removed.
const PROXIES: &[&str] =
    &["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];

/// The variables that are set (names only; a proxy's address without its credentials), and the
/// combinations that will not do what they look like.
pub fn environment(env: &dyn Env, hosts: Option<&Hosts>) -> Check {
    let set: Vec<&str> = READ.iter().copied().filter(|k| env.get(k).is_some()).collect();
    let proxies: Vec<String> = PROXIES
        .iter()
        .filter_map(|k| {
            env.get(k)
                .map(|v| format!("{k}={}", forgejo_core::http::redact::without_credentials(&v)))
        })
        .collect();
    let mut detail = match set.as_slice() {
        [] => "none of the variables fjo reads are set".to_owned(),
        names => format!("set: {}", names.join(", ")),
    };
    if crate::env::in_actions(env) {
        let server = env.get("FORGEJO_SERVER_URL").or_else(|| env.get("GITHUB_SERVER_URL"));
        let server = server.map(|url| forgejo_core::http::redact::without_credentials(&url));
        detail
            .push_str(&format!("; a job on {}", server.as_deref().unwrap_or("no known instance")));
    }
    if !proxies.is_empty() {
        detail.push_str(&format!("; proxy: {}", proxies.join(", ")));
    }

    // A variable to clear is named and has no fix: `unset` is no command of every shell, and
    // which one this is nothing says for sure (`$SHELL` is the one a login starts).
    let mut problems: Vec<(String, Option<Fix>)> = Vec::new();
    if let (Some(a), Some(b)) = (env.get("FJO_TOKEN"), env.get("FORGEJO_TOKEN"))
        && a != b
    {
        problems.push((
            "FJO_TOKEN and FORGEJO_TOKEN differ, and where no login is saved fjo sends FJO_TOKEN's"
                .to_owned(),
            None,
        ));
    }
    problems.extend(host_problems(env, hosts));
    problems.extend(unread_values(env));
    warn_of(CheckName::Environment, detail, "; ", problems)
}

/// The variables that name a host fjo cannot use.
fn host_problems(env: &dyn Env, hosts: Option<&Hosts>) -> Vec<(String, Option<Fix>)> {
    let mut problems = Vec::new();
    let named = |var: &'static str| env.get(var).map(|value| (var, value));
    if let Some((var, value)) = named("FJO_HOST").or_else(|| named("FORGEJO_HOST")) {
        let saved = hosts.is_some_and(|h| matches!(h.typed(&value), Ok(Some(_))));
        let token = forgejo_core::config::secrets::TOKEN_VARS.iter().any(|v| env.get(v).is_some());
        if NamedHost::parse(&value).is_err() {
            problems.push((format!("${var} is not a host"), None));
        } else if !saved && !token {
            let login = Command::new("auth login").with_host(&value);
            problems.push((
                format!("${var} names a host hosts.toml does not save, and no token is set"),
                Some(Fix::fjo(login)),
            ));
        }
    }
    // The last resorts: one that names no host is passed over, and every command warns of it.
    let fallback = named("FJ_FALLBACK_HOST");
    let job = named("FORGEJO_SERVER_URL").filter(|_| crate::env::in_actions(env));
    for (var, value) in fallback.into_iter().chain(job) {
        if HostKey::parse(&value).is_err() {
            let what = format!("${var} is not a host, so it is passed over");
            problems.push((what, None));
        }
    }
    problems
}

/// The variables whose value fjo cannot read. The value of the web session is a secret, and no
/// value is shown.
fn unread_values(env: &dyn Env) -> Vec<(String, Option<Fix>)> {
    let web = |v: &str| forgejo_core::web::WebCredential::parse(v).is_some();
    let store = |v: &str| v.parse::<CredentialStore>().is_ok();
    let format = |v: &str| v.parse::<crate::exit::ErrorFormat>().is_ok();
    let unread = |var: &str, reads: fn(&str) -> bool, why: &str| {
        let bad = env.get(var).is_some_and(|v| !reads(&v));
        bad.then(|| (format!("${var} {why}"), None))
    };
    [
        unread("FJO_WEB_SESSION", web, "is not a session that `fjo auth export --web` printed"),
        unread("FJO_CREDENTIAL_STORE", store, "is none of keyring, file and env"),
        unread("FJO_ERROR_FORMAT", format, "is neither text nor json"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// ------------------------------------------------------------------------------------- host

/// Which host a command here would use, and why. In a checkout that is on one of several saved
/// hosts for all fjo can tell, a command about the repository stops, so that is a warning here.
pub fn host(local: &Local<'_>) -> Check {
    let (chosen, repo) = match &local.selection {
        Some(Ok(found)) => found,
        Some(Err(e)) => return Check::from_error(CheckName::Host, None, e),
        // `config` already failed, and said why.
        None => return Check::skipped(CheckName::Host, "the configuration did not load"),
    };
    let detail = match local.hosts() {
        Some(hosts) => format!("{} ({})", chosen.host, chosen.why(repo.as_ref(), hosts, local.env)),
        None => chosen.host.to_string(),
    };
    let Some(tied) = &chosen.tied else { return Check::ok(CheckName::Host, detail) };
    // Which of them it is only its reader knows, so the ways to settle it are in the detail.
    Check::warning(CheckName::Host, format!("{detail}; {}", explained(&tied.error())), None)
}

// ------------------------------------------------------------------------------- connection

/// The selected host's connection settings, read as a command would read them, through the one
/// constructor every client uses ([`crate::runtime::connection_unsaid`]).
pub fn connection(globals: &GlobalOpts, local: &Local<'_>) -> Check {
    let (Some(selected), Ok(config)) = (local.selected(), &local.config) else {
        return Check::skipped(CheckName::Connection, "no host selected");
    };
    let entry = local.entry();
    let host = selected.host.as_str();
    let timeout = config.http_timeout(Some(host)).get();
    let settings = entry.map(|e| &e.settings);
    let mut said: Vec<String> = Vec::new();
    if let Some(s) = settings {
        if let Some(ca) = &s.ca_file {
            said.push(format!("ca_file {}", ca.as_path().display()));
        }
        if let Some(cert) = &s.client_cert {
            said.push(format!("client_cert {}", cert.as_path().display()));
        }
        if let Some(key) = &s.client_key {
            said.push(format!("client_key {}", key.as_path().display()));
        }
        let headers: Vec<String> = s.headers.iter().map(|(k, _)| k.to_string()).collect();
        if !headers.is_empty() {
            said.push(format!("headers {}", headers.join(", ")));
        }
    }
    if let Some(t) = timeout {
        said.push(format!("http_timeout {}s", t.as_secs()));
    }
    let insecure = globals.insecure_skip_tls_verify
        || settings.is_some_and(|s| s.insecure == Insecure::SkipVerification);
    if said.is_empty() && !insecure {
        return Check::skipped(CheckName::Connection, format!("no connection settings for {host}"));
    }

    let (conn, warnings) = match crate::runtime::connection_unsaid(globals, config, entry) {
        Ok(found) => found,
        Err(e) => return Check::from_error(CheckName::Connection, None, &e),
    };
    let detail = match said.as_slice() {
        [] => host.to_owned(),
        parts => format!("{host}: {}", parts.join("; ")),
    };
    let mut problems: Vec<Error> =
        warnings.into_iter().map(|w| Error::new(ErrorKind::from(w))).collect();
    if let TlsPolicy::AcceptInvalidCerts(source) = conn.tls() {
        problems.push(Error::new(ErrorKind::TlsVerificationDisabled { source: source.clone() }));
    }
    let said = problems.iter().map(|e| (render::error_headline(e), Fix::from_error(e))).collect();
    warn_of(CheckName::Connection, detail, "; ", said)
}

// ---------------------------------------------------------------------------------------- git

/// What git says when it will not read the checkout here, or any (somebody else's, a broken
/// `.git/config`, a broken configuration of the user's own); `None` when it reads it or there is
/// none.
pub fn refusal(git: &dyn GitCtx) -> Option<String> {
    let out = git.try_run(&["rev-parse", "--git-dir"]).ok().filter(|out| !out.ok)?;
    let none = "not a git repository (or any";
    let said = out.stderr.lines().find(|line| !line.trim().is_empty())?;
    (!out.stderr.contains(none)).then(|| said.trim().to_owned())
}

/// git itself, and whether it calls fjo for the selected host's credentials. `refused` is
/// [`refusal`]'s.
pub fn git(git: &dyn GitCtx, local: &Local<'_>, refused: Option<&str>) -> Check {
    // A broken file is to be corrected, and whether to trust somebody else's is a decision. A
    // broken one of the user's own stops `git version` too.
    if let Some(why) = refused {
        return Check::failed(CheckName::Git, format!("git reads nothing here: {why}"), None);
    }
    let version = match git.stdout_of(&["version"]) {
        Ok(v) => v.trim().to_owned(),
        Err(e) => {
            return Check::failed(
                CheckName::Git,
                format!("git could not be run: {}", render::error_headline(&e)),
                None,
            );
        }
    };
    let Some(entry) = local.entry().filter(|e| e.origin == Origin::File) else {
        return Check::ok(CheckName::Git, version);
    };
    let command = |words: &str| Fix::fjo(Command::new(words).with_host(entry.name.as_str()));
    let ssh = local
        .config
        .as_ref()
        .is_ok_and(|c| c.git_protocol(Some(entry.name.as_str())) == GitProtocol::Ssh);
    if crate::cmd::auth::setup_git::active_login_signs(entry) {
        // Git over HTTPS wants a password, and such a login has none.
        let detail = format!("{version}; {} is logged in to with an SSH key", entry.name);
        return match ssh {
            true => Check::ok(CheckName::Git, format!("{detail}, and git uses SSH for it")),
            false => Check::warning(
                CheckName::Git,
                format!("{detail}, which git over HTTPS cannot use"),
                Some(command(&format!("config set {} ssh", PrefKey::GitProtocol.as_str()))),
            ),
        };
    }
    let setup = || command("auth setup-git");
    let helper = git.try_run(&["config", "--get-urlmatch", "credential.helper", &entry.url]);
    match helper {
        Ok(out) if out.ok => {
            if let Some(path) = crate::cmd::auth::setup_git::fjo_of_helper(out.stdout.trim()) {
                helper_check(&version, &entry.url, &path, setup())
            } else {
                // Never the value: a helper written inline can carry a password.
                Check::warning(
                    CheckName::Git,
                    format!("{version}; another credential helper answers for {}", entry.url),
                    Some(setup()),
                )
            }
        }
        // Nothing is missing for someone whose remotes are all over SSH.
        Ok(_) if ssh => {
            Check::ok(CheckName::Git, format!("{version}; git uses SSH for {}", entry.name))
        }
        Ok(_) => Check::warning(
            CheckName::Git,
            format!("{version}; no credential helper is set for {}", entry.url),
            Some(setup()),
        ),
        Err(e) => Check::from_error(CheckName::Git, Some(&version), &e),
    }
}

/// fjo is git's credential helper for `url`, by way of `path`: fine while `path` is an
/// executable file, and a warning when it has gone (fjo moved, an old build deleted), since git
/// would then fail every clone, fetch and push of the instance's repositories.
fn helper_check(version: &str, url: &str, path: &Path, setup: Fix) -> Check {
    use is_executable::IsExecutable;
    if path.is_file() && path.is_executable() {
        return Check::ok(
            CheckName::Git,
            format!("{version}; fjo is the credential helper for {url}"),
        );
    }
    Check::warning(
        CheckName::Git,
        format!(
            "{version}; git's credential helper for {url} runs {}, which is not an executable \
             file",
            path.display()
        ),
        Some(setup),
    )
}

// ---------------------------------------------------------------------------------------- ssh

/// Where SSH remotes connect: each SSH remote of the checkout, matched as repository resolution
/// matches it, and, with `git_protocol = ssh`, how the remotes fjo writes will connect. `None`
/// when SSH plays no part here.
///
/// An SSH remote on a host fjo does not know (a GitHub upstream beside the instance's origin) is
/// no problem in itself: it is a warning only when no SSH remote reaches a saved host, or when it
/// is the remote repository resolution would read the repository from.
pub fn ssh(git: &dyn GitCtx, local: &Local<'_>) -> Option<Check> {
    let hosts = local.hosts()?;
    let targets = hosts.remote_targets();
    let remotes = git.remotes().unwrap_or_default();
    let mut matched: Vec<String> = Vec::new();
    let mut unknown: Vec<(String, String)> = Vec::new();
    for remote in &remotes {
        let Some(url) = remote.fetch.as_deref() else { continue };
        if !remote_url::parse(url).is_some_and(|u| u.is_ssh_like()) {
            continue;
        }
        match remote_url::resolve(url, &targets) {
            Resolution::Matched { host, .. } | Resolution::NotARepoPath { host, .. } => {
                matched.push(format!("remote {:?} reaches {host}", remote.name));
            }
            Resolution::Ambiguous { hosts, .. } => {
                let hosts: Vec<&str> = hosts.iter().map(|h| h.as_str()).collect();
                matched.push(format!(
                    "remote {:?} reaches one of {}",
                    remote.name,
                    hosts.join(", ")
                ));
            }
            Resolution::UnknownHost { url } => unknown.push((remote.name.clone(), url.authority())),
            Resolution::Unparseable => {}
        }
    }
    let blocking = unknown
        .iter()
        .find(|(name, _)| local.unresolved_remote.as_deref() == Some(name.as_str()))
        .or_else(|| unknown.first().filter(|_| matched.is_empty()));
    if let Some((name, endpoint)) = blocking {
        let mut detail = format!(
            "remote {name:?} connects over SSH to {endpoint}, which no saved host's ssh_host names"
        );
        if !matched.is_empty() {
            detail.push_str(&format!("; {}", matched.join("; ")));
        }
        // Whose name it is only the reader knows. One that is set works for something already.
        let unset = local.entry().filter(|e| e.settings.ssh_host.is_none());
        if let Some(entry) = unset.filter(|_| may_be_alias(endpoint)) {
            let host = &entry.name;
            let setting =
                Command::new("config set ssh_host").operand(endpoint).with_host(host.as_str());
            detail.push_str(&format!("; if ~/.ssh/config has that name for {host}, `{setting}`"));
        }
        return Some(Check::warning(CheckName::Ssh, detail, None));
    }
    if !matched.is_empty() {
        return Some(Check::ok(CheckName::Ssh, matched.join("; ")));
    }
    let selected = local.selected()?;
    let config = local.config.as_ref().ok()?;
    if config.git_protocol(Some(selected.host.as_str())) != GitProtocol::Ssh {
        return None;
    }
    let to = local
        .entry()
        .and_then(|e| e.settings.ssh_host.as_ref())
        .map_or_else(|| format!("{} on port 22", selected.host), |a| format!("{a} (ssh_host)"));
    Some(Check::ok(
        CheckName::Ssh,
        format!("remotes fjo writes for {} connect to {to}", selected.host),
    ))
}

/// Whether the SSH endpoint `endpoint` (`host[:port]`) may be a name `~/.ssh/config` gives an
/// instance: one plain label (`work-forge`), and not `localhost` or an address. Any other name is
/// a machine of its own.
fn may_be_alias(endpoint: &str) -> bool {
    let name = endpoint.split_once(':').map_or(endpoint, |(name, _)| name);
    let plain = !name.is_empty() && !name.contains(['.', '[']);
    plain && !name.eq_ignore_ascii_case("localhost")
}

// --------------------------------------------------------------------------------- completion

/// The installed completion scripts, each judged by its marker: one this version wrote is
/// current, anything else describes another command tree. One with somebody's own lines in it is
/// not written again for them: the command would lose those.
pub fn completion(files: &[(String, PathBuf, Option<String>)], program: &str) -> Check {
    if files.is_empty() {
        return Check::skipped(
            CheckName::Completion,
            "no completion script where the installers put one; see fjo completion --help",
        );
    }
    // Every stale script, with the command that writes it again. One that cannot be read may hold
    // somebody's own lines too.
    let mut problems: Vec<String> = Vec::new();
    let mut fixes: Vec<Fix> = Vec::new();
    for (shell, path, text) in files {
        let path_shown = path.display();
        let Some(origin) = text.as_deref().map(crate::cmd::completion::origin) else {
            problems.push(format!(
                "cannot read {path_shown}, so whose it is and whether it is current is not known"
            ));
            continue;
        };
        if origin.current {
            continue;
        }
        if origin.edited {
            problems.push(format!(
                "{path_shown} was written by another version of fjo and changed since: replace \
                 fjo's part of it by hand"
            ));
            continue;
        }
        problems.push(format!("{path_shown} was written by another version of fjo"));
        // `--static` for a static one, which one with no marker is.
        let mut words = vec![program];
        words.extend(crate::cmd::completion::regenerate_args(shell, origin.kind));
        let command = Fix::shell(&words);
        fixes.push(match shell.as_str() {
            "powershell" => command.to_file_powershell(path),
            _ => command.to_file(path),
        });
    }
    if !problems.is_empty() {
        return Check::warning(CheckName::Completion, problems.join("; "), Fix::all(fixes));
    }
    let listed: Vec<String> = files.iter().map(|(_, p, _)| p.display().to_string()).collect();
    Check::ok(CheckName::Completion, format!("current: {}", listed.join(", ")))
}

/// The program a completion script is written with: `fjo`, or this executable's path when the
/// `fjo` on `PATH` is another file (or there is none), so the fix writes this version's script.
pub fn program(exe: Option<&Path>, on_path: Option<&Path>) -> String {
    match (exe, on_path) {
        (Some(exe), Some(found)) if same_file(found, exe) => "fjo".to_owned(),
        (Some(exe), _) => exe.to_string_lossy().into_owned(),
        (None, _) => "fjo".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::config::MapEnv;
    use forgejo_core::context::git::FakeGit;

    use super::super::check::Status;

    fn hosts_file(dir: &Path, text: &str) -> Hosts {
        let path = dir.join("hosts.toml");
        std::fs::write(&path, text).unwrap();
        Hosts::load_at(&path).unwrap()
    }

    fn local<'a>(env: &'a dyn Env, hosts: Hosts, git: FakeGit, globals: &GlobalOpts) -> Local<'a> {
        let mut hosts = hosts;
        let selection = Some(crate::runtime::locate(globals, &mut hosts, &git, env));
        Local {
            env,
            dir: Ok((PathBuf::from("/cfg"), ConfigDirSource::FjoConfigDir)),
            config: Ok(Config::empty_at(Path::new("/nonexistent/fjo-test"))),
            hosts: Some(Ok(hosts)),
            file_warnings: Vec::new(),
            selection,
            git: Box::new(git),
            unresolved_remote: None,
        }
    }

    const ONE: &str =
        "active = \"forge.test\"\n[[hosts]]\nname = \"forge.test\"\nurl = \"https://forge.test\"\n";

    #[test]
    fn config_reports_a_parse_error_with_its_line_and_keeps_going() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "pager = \n").unwrap();
        let env = MapEnv::new();
        let l = Local {
            env: &env,
            dir: Ok((dir.path().to_owned(), ConfigDirSource::FjoConfigDir)),
            config: Config::load_from_dir(dir.path()),
            hosts: None,
            file_warnings: Vec::new(),
            selection: None,
            git: Box::new(FakeGit::repo()),
            unresolved_remote: None,
        };
        let c = config(&l);
        assert_eq!(c.status, Status::Failed);
        assert!(c.detail.contains("line 1"), "{}", c.detail);
        assert!(c.fix.is_none(), "no command corrects it: {c:?}");
        // The checks after it still run: the host one says why it has nothing to say.
        assert_eq!(host(&l).status, Status::Skipped);
    }

    #[cfg(unix)]
    #[test]
    fn hosts_toml_readable_by_others_is_a_warning_with_chmod_fix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(&path, ONE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = MapEnv::new();
        let mut l =
            local(&env, Hosts::empty_at(&path), FakeGit::not_a_repo(), &GlobalOpts::default());
        l.file_warnings = hosts.take_warnings().into_iter().map(Error::new).collect();
        let c = config(&l);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        let fix = c.fix.expect("a fix").to_string();
        assert!(fix.starts_with("chmod 600"), "{fix}");
    }

    /// The check of `text` as `hosts.toml`, in a checkout whose one remote is `remote`.
    fn on(text: &str, remote: &str, check: fn(&Local<'_>) -> Check) -> Check {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_version("git version 2.45").with_remote("origin", remote);
        check(&local(&env, hosts_file(dir.path(), text), git, &GlobalOpts::default()))
    }

    /// Two instances on one host name, told apart by their ports alone: an SSH remote names
    /// neither, and every command there stops, so the report says so with a command that settles
    /// it.
    #[test]
    fn a_checkout_on_one_of_two_instances_says_how_to_settle_it() {
        let two = format!(
            "{ONE}[[hosts]]\nname = \"forge.test:3000\"\nurl = \"https://forge.test:3000\"\n"
        );
        let c = on(&two, "git@forge.test:o/r.git", host);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.detail.contains("forge.test:3000"), "{}", c.detail);
        // Either would settle it, and only the reader knows which is right.
        for host in ["forge.test", "forge.test:3000"] {
            let command = format!("`fjo config set ssh_host forge.test --host {host}`");
            assert!(c.detail.contains(&command), "{}", c.detail);
        }
        assert!(c.fix.is_none(), "{c:?}");
        assert_eq!(on(ONE, "git@forge.test:o/r.git", host).status, Status::Ok);
    }

    /// Bug this prevents: `auth logout --yes` as the fix for an instance saved twice, which took
    /// the one copy of a token with it. There is a fix only where the kept entry has all that goes.
    #[test]
    fn an_instance_saved_twice_has_a_fix_only_when_nothing_is_lost() {
        let kept = "active_login = \"ada\"\n[[hosts.logins]]\nuser = \"ada\"\ntoken = 'planted'\n";
        let second = "[[hosts]]\nname = \"forge.test:443\"\nurl = \"https://forge.test:443\"\n";
        let ada = "[[hosts.logins]]\nuser = \"ada\"\ntoken = 'planted'\n";
        let bob = "[[hosts.logins]]\nuser = \"bob\"\ntoken = 'planted-too'\n";
        let logout = "fjo auth logout --host forge.test:443 --login ada --yes";
        for (keeps, drops, fix) in [
            (kept, ada.to_owned(), Some(logout)),
            (kept, String::new(), Some("fjo auth logout --host forge.test:443 --yes")),
            // Somebody else's, on the other entry alone.
            (kept, bob.to_owned(), None),
            (kept, format!("{ada}{bob}"), None),
            // Another token of the same login: which is the good one fjo does not know.
            (kept, ada.replace("planted", "planted-other"), None),
            // In the keyring, so not seen here.
            (kept, ada.replace("token = 'planted'\n", ""), None),
            (kept, format!("{ada}web_session = 'planted-cookie'\n"), None),
            (kept, format!("insecure = true\n{ada}"), None),
            ("", ada.to_owned(), None),
        ] {
            let text = format!("{ONE}{keeps}{second}{drops}");
            let c = on(&text, "https://forge.test/o/r.git", config);
            assert_eq!(c.status, Status::Warning, "{c:?}");
            assert!(c.detail.contains("forge.test and forge.test:443 are saved"), "{}", c.detail);
            assert!(!c.detail.contains("planted"), "{}", c.detail);
            assert_eq!(c.fix.as_ref().map(Fix::as_str), fix, "{text}");
            // The choice is there to make, with no command that would not ask first.
            let choice = "to keep forge.test: `fjo auth logout --host forge.test:443";
            assert_eq!(c.detail.contains(choice), fix.is_none(), "{}", c.detail);
            assert!(!c.detail.contains("--yes"), "{}", c.detail);
        }
        let c = on(&format!("{ONE}{kept}{second}{bob}"), "https://forge.test/o/r.git", config);
        for lost in
            ["--login bob` (forge.test has no login bob)", "(forge.test:443 has no login ada)"]
        {
            assert!(c.detail.contains(lost), "{}", c.detail);
        }
    }

    /// An entry only its exact name selects has the only copy of its token as well.
    #[test]
    fn a_host_entry_whose_name_is_no_host_has_no_fix_that_forgets_its_token() {
        let odd = "[[hosts]]\nname = \"not a host\"\nurl = \"https://forge.test\"\n\
                   [[hosts.logins]]\nuser = \"me\"\ntoken = 'planted'\n";
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let mut hosts = hosts_file(dir.path(), odd);
        let warnings = hosts.take_warnings().into_iter().map(Error::new);
        let mode = |e: &Error| matches!(e.kind(), ErrorKind::CredFilePermissions { .. });
        let warnings = warnings.filter(|e| !mode(e)).collect();
        let mut l = local(&env, hosts, FakeGit::not_a_repo(), &GlobalOpts::default());
        l.file_warnings = warnings;
        let c = config(&l);
        assert!(c.fix.is_none(), "{c:?}");
        let logout = "`fjo auth logout --host 'not a host' --login me`";
        assert!(c.detail.contains(logout), "{}", c.detail);
    }

    /// git over HTTPS wants a password, which a login that signs with an SSH key has none of.
    #[test]
    fn a_login_that_signs_with_a_key_wants_git_over_ssh() {
        let text = format!(
            "{ONE}active_login = \"ada\"\n[[hosts.logins]]\nuser = \"ada\"\n\
             kind = \"{}\"\n",
            crate::cmd::auth::common::SIGNED_KIND
        );
        let c = on(&text, "https://forge.test/o/r.git", git_check);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        let fix = c.fix.expect("a fix").to_string();
        assert_eq!(fix, "fjo config set git_protocol ssh --host forge.test");
    }

    /// A `hosts.toml` in a directory nobody may write to cannot be saved, which the next login
    /// would only find out at its end.
    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_is_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m));
        let hosts = hosts_file(dir.path(), ONE);
        mode(0o500).unwrap();
        let mut detail = String::new();
        let said = saving(Some(&hosts), &mut detail);
        let root = std::fs::write(dir.path().join("probe"), "").is_ok();
        mode(0o700).unwrap();
        if root {
            return; // Root writes anywhere, so nothing is read-only to it.
        }
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].0.contains("fjo may not write to"), "{said:?}");
        assert!(said[0].1.as_ref().is_some_and(|f| f.to_string().starts_with("chmod u+wx ")));
        assert!(saving(Some(&hosts), &mut detail).is_empty(), "writable again");
    }

    /// A value fjo cannot read is said to be one, and not shown: a web session is a secret.
    #[test]
    fn a_web_session_that_does_not_parse_is_not_shown() {
        let c = environment(&MapEnv::new().with("FJO_WEB_SESSION", "planted-cookie"), None);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.detail.contains("FJO_WEB_SESSION") && !c.detail.contains("planted"), "{c:?}");
        assert!(c.fix.is_none(), "{c:?}");
    }

    #[test]
    fn two_disagreeing_token_variables_warn_without_showing_either() {
        let env = MapEnv::new().with("FJO_TOKEN", "secret-one").with("FORGEJO_TOKEN", "secret-two");
        let c = environment(&env, None);
        assert_eq!(c.status, Status::Warning);
        assert!(
            c.detail.contains("FJO_TOKEN") && c.detail.contains("FORGEJO_TOKEN"),
            "{}",
            c.detail
        );
        assert!(!c.detail.contains("secret"), "{}", c.detail);
        // How a variable is cleared depends on the shell, which nothing says.
        assert!(c.fix.is_none(), "{c:?}");
    }

    /// Every problem is reported, with every fix, not only the first.
    #[test]
    fn every_environment_problem_is_reported() {
        let env = MapEnv::new()
            .with("FJO_TOKEN", "one")
            .with("FORGEJO_TOKEN", "two")
            .with("FJO_ERROR_FORMAT", "yaml");
        let c = environment(&env, None);
        assert_eq!(c.status, Status::Warning);
        assert!(
            c.detail.contains("differ") && c.detail.contains("neither text nor json"),
            "{}",
            c.detail
        );
        assert!(c.fix.is_none(), "{c:?}");
    }

    #[test]
    fn a_proxy_is_named_without_its_password() {
        let env = MapEnv::new().with("HTTPS_PROXY", "http://user:hunter2@proxy.example:3128");
        let c = environment(&env, None);
        assert!(c.detail.contains("proxy.example:3128"), "{}", c.detail);
        assert!(!c.detail.contains("hunter2"), "{}", c.detail);
    }

    #[test]
    fn an_unknown_fjo_host_with_no_token_suggests_logging_in() {
        let env = MapEnv::new().with("FJO_HOST", "other.example");
        let c = environment(&env, None);
        assert_eq!(c.status, Status::Warning);
        assert!(c.fix.unwrap().to_string().contains("auth login --host other.example"));
    }

    #[test]
    fn no_host_skips_the_host_checks_but_still_checks_git() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let hosts = Hosts::empty_at(&dir.path().join("hosts.toml"));
        let git = FakeGit::not_a_repo().with_version("git version 2.45.1");
        let l = local(&env, hosts, git, &GlobalOpts::default());
        let h = host(&l);
        assert_eq!(h.status, Status::Failed);
        assert!(h.fix.unwrap().to_string().contains("fjo auth login"));
        assert_eq!(connection(&GlobalOpts::default(), &l).status, Status::Skipped);
        let g = git_check(&l);
        assert_eq!(g.status, Status::Ok, "{g:?}");
    }

    #[test]
    fn an_unset_header_variable_warns_and_names_only_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{ONE}headers = {{ \"X-Proxy-Auth\" = \"$PROXY_SECRET\" }}\n");
        let env = MapEnv::new();
        let l = local(
            &env,
            hosts_file(dir.path(), &text),
            FakeGit::not_a_repo(),
            &GlobalOpts::default(),
        );
        let c = connection(&GlobalOpts::default(), &l);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.detail.to_lowercase().contains("x-proxy-auth"), "{}", c.detail);
        assert!(c.fix.is_none(), "setting it to nothing would remove it: {c:?}");
    }

    #[test]
    fn a_header_value_never_reaches_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{ONE}headers = {{ \"X-Token\" = \"literal-secret-value\" }}\n");
        let env = MapEnv::new();
        let l = local(
            &env,
            hosts_file(dir.path(), &text),
            FakeGit::not_a_repo(),
            &GlobalOpts::default(),
        );
        let c = connection(&GlobalOpts::default(), &l);
        assert_eq!(c.status, Status::Ok, "{c:?}");
        assert!(!c.detail.contains("literal-secret-value"), "{}", c.detail);
    }

    #[test]
    fn git_without_fjo_as_helper_suggests_setup_git() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::not_a_repo().with_version("git version 2.45.1");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = git_check(&l);
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.fix.unwrap().to_string().contains("fjo auth setup-git --host forge.test"));
    }

    /// Bug this prevents: a helper entry naming a fjo that has since moved or been deleted
    /// reported as fine, while git fails every push to the instance.
    #[test]
    fn a_helper_naming_a_missing_fjo_warns_with_setup_git() {
        let setup = Fix::shell(&["fjo", "auth", "setup-git", "--host", "forge.test"]);
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone/fjo");
        let c = helper_check("git version 2.45", "https://forge.test", &gone, setup.clone());
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.detail.contains("gone/fjo"), "{}", c.detail);
        assert_eq!(c.fix, Some(setup.clone()));
        let exe = std::env::current_exe().unwrap();
        let c = helper_check("git version 2.45", "https://forge.test", &exe, setup);
        assert_eq!(c.status, Status::Ok, "{c:?}");
    }

    fn git_check(l: &Local<'_>) -> Check {
        git(l.git.as_ref(), l, refusal(l.git.as_ref()).as_deref())
    }

    #[test]
    fn ssh_remote_on_an_unknown_endpoint_suggests_ssh_host() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("an SSH remote is reported");
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.fix.is_none(), "it may be anybody's name: {c:?}");
        let command = "`fjo config set ssh_host work-forge --host forge.test`";
        assert!(
            c.detail.contains("if ~/.ssh/config has") && c.detail.contains(command),
            "{}",
            c.detail
        );
    }

    /// An `ssh_host` that is set works for something, so nothing says to replace it.
    #[test]
    fn an_ssh_host_that_is_set_is_not_to_be_replaced() {
        let set = format!("{ONE}ssh_host = \"forge-ssh:2222\"\n");
        let c = on(&set, "git@work-forge:o/r.git", |l| ssh(l.git.as_ref(), l).expect("reported"));
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.fix.is_none() && !c.detail.contains("config set"), "{c:?}");
    }

    /// Bug this prevents: a GitHub upstream beside the instance's origin reported as a problem,
    /// with a fix that would point the instance's `ssh_host` at github.com.
    #[test]
    fn an_ssh_remote_on_another_site_beside_one_that_matches_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo()
            .with_remote("origin", "git@forge.test:o/r.git")
            .with_remote("upstream", "git@github.com:them/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("SSH remotes are reported");
        assert_eq!(c.status, Status::Ok, "{c:?}");
        assert!(c.detail.contains("\"origin\" reaches forge.test"), "{}", c.detail);
    }

    /// The unknown remote is the one resolution would use: a warning, naming the matched ones
    /// too, and no fix that would send the instance's SSH traffic to another site.
    #[test]
    fn the_remote_resolution_would_use_warns_and_offers_no_fix_for_another_site() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo()
            .with_remote("origin", "git@github.com:them/r.git")
            .with_remote("mirror", "git@forge.test:o/r.git");
        let mut l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        l.unresolved_remote = Some("origin".to_owned());
        let c = ssh(l.git.as_ref(), &l).expect("reported");
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.detail.contains("github.com") && c.detail.contains("\"mirror\""), "{}", c.detail);
        assert!(c.fix.is_none(), "{c:?}");
    }

    /// An endpoint on a neighbouring name is still reported, but given no fix: it may be the
    /// instance's, and it may as well be someone else's.
    #[test]
    fn a_neighbouring_endpoint_warns_with_no_fix() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "git@ssh.forge.test:o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("reported");
        assert_eq!(c.status, Status::Warning, "{c:?}");
        assert!(c.fix.is_none(), "{c:?}");
    }

    #[test]
    fn only_a_plain_label_may_be_an_alias() {
        assert!(may_be_alias("work-forge") && may_be_alias("work-forge:2222"));
        for other in ["localhost", "[::1]:22", "[fe80::1]", "10.0.0.1", "ssh.example.org"] {
            assert!(!may_be_alias(other), "{other}");
        }
    }

    #[test]
    fn no_ssh_remote_and_https_protocol_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "https://forge.test/o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        assert!(ssh(l.git.as_ref(), &l).is_none());
    }

    /// A whole script of `kind`, as `version` wrote it.
    fn script(kind: crate::cmd::completion::Kind, version: &str) -> String {
        let marker = crate::cmd::completion::marker(kind, "x\n");
        format!("x\n{}\n", marker.replace(env!("CARGO_PKG_VERSION"), version))
    }

    #[test]
    fn a_completion_file_from_an_older_version_warns_with_the_regenerate_command() {
        let path = PathBuf::from("/home/u/.local/share/bash-completion/completions/fjo");
        use crate::cmd::completion::Kind;
        let old = Some(script(Kind::Dynamic, "0.0.1"));
        let c = completion(&[("bash".to_owned(), path.clone(), old)], "fjo");
        assert_eq!(c.status, Status::Warning);
        let fix = c.fix.unwrap().to_string();
        assert!(fix.contains("fjo completion bash >"), "{fix}");
        let now = Some(script(Kind::Dynamic, env!("CARGO_PKG_VERSION")));
        assert_eq!(completion(&[("bash".to_owned(), path, now)], "fjo").status, Status::Ok);
        assert_eq!(completion(&[], "fjo").status, Status::Skipped);
        let old = || Some(script(Kind::Dynamic, "0.0.1"));
        let both = completion(
            &[
                ("bash".to_owned(), PathBuf::from("/b/fjo"), old()),
                ("fish".to_owned(), PathBuf::from("/f/fjo.fish"), old()),
            ],
            "fjo",
        );
        assert!(
            both.detail.contains("/b/fjo") && both.detail.contains("/f/fjo.fish"),
            "{}",
            both.detail
        );
        assert_eq!(
            both.fix.unwrap().to_string(),
            "fjo completion bash > /b/fjo; fjo completion fish > /f/fjo.fish"
        );
        // PowerShell 5.1 has no `&&`, and its `>` writes UTF-16: the fix pipes to Set-Content.
        let ps = completion(
            &[("powershell".to_owned(), PathBuf::from("C:/fjo/fjo.completion.ps1"), old())],
            "fjo",
        );
        assert_eq!(
            ps.fix.unwrap().to_string(),
            "fjo completion powershell | Set-Content -Encoding utf8 'C:/fjo/fjo.completion.ps1'"
        );
        // No marker: written by a fjo that wrote only static scripts, regenerated as one.
        let unmarked = completion(
            &[(
                "bash".to_owned(),
                PathBuf::from("/b/fjo"),
                Some("complete -F _fjo fjo\n".to_owned()),
            )],
            "fjo",
        );
        assert_eq!(unmarked.fix.unwrap().to_string(), "fjo completion bash --static > /b/fjo");
        let static_old = Some(script(Kind::Static, "0.0.1"));
        let c = completion(&[("zsh".to_owned(), PathBuf::from("/f/_fjo"), static_old)], "fjo");
        assert_eq!(c.fix.unwrap().to_string(), "fjo completion zsh --static > /f/_fjo");
        // One somebody changed is not written over, whatever else is.
        let mine = Some(format!("{}alias f=fjo\n", script(Kind::Dynamic, "0.0.1")));
        let c = completion(
            &[
                ("bash".to_owned(), PathBuf::from("/b/fjo"), mine),
                ("fish".to_owned(), PathBuf::from("/f/fjo.fish"), old()),
            ],
            "fjo",
        );
        assert!(c.detail.contains("/b/fjo was written by another version"), "{}", c.detail);
        assert!(c.detail.contains("changed since"), "{}", c.detail);
        assert_eq!(c.fix.unwrap().to_string(), "fjo completion fish > /f/fjo.fish");
        // One fjo cannot read may be somebody's own: it is not written over.
        let unread = || ("bash".to_owned(), PathBuf::from("/b/fjo"), None);
        let c = completion(&[unread()], "fjo");
        assert_eq!((c.status, c.fix), (Status::Warning, None));
        assert!(c.detail.starts_with("cannot read /b/fjo, so whose it is"), "{}", c.detail);
        let c = completion(
            &[unread(), ("fish".to_owned(), PathBuf::from("/f/fjo.fish"), old())],
            "fjo",
        );
        assert_eq!(c.fix.unwrap().to_string(), "fjo completion fish > /f/fjo.fish");
        // When `fjo` on PATH is another file, the fix runs this one, by its quoted path.
        let c =
            completion(&[("bash".to_owned(), PathBuf::from("/b/fjo"), old())], "/opt/my fjo/fjo");
        assert_eq!(c.fix.unwrap().to_string(), "'/opt/my fjo/fjo' completion bash > /b/fjo");
    }

    #[test]
    fn the_completion_fix_runs_this_fjo_when_path_has_another() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        assert_eq!(program(Some(&a), Some(&a)), "fjo");
        assert_eq!(program(Some(&a), Some(&b)), a.to_string_lossy());
        assert_eq!(program(Some(&a), None), a.to_string_lossy());
        assert_eq!(program(None, None), "fjo");
    }

    #[test]
    fn windows_looks_fjo_up_with_each_pathext_extension() {
        assert_eq!(command_names(false, Some(".EXE")), ["fjo"]);
        assert_eq!(command_names(true, Some(".EXE;.CMD")), ["fjo.exe", "fjo.cmd"]);
        assert_eq!(command_names(true, None), ["fjo.com", "fjo.exe", "fjo.bat", "fjo.cmd"]);
        assert_eq!(command_names(true, Some(" ")).len(), 4);
    }

    /// Bug this prevents: a stray non-executable file named `fjo` (a download, a note) taken
    /// for the `fjo` a shell would run.
    #[cfg(unix)]
    #[test]
    fn a_file_on_path_without_the_execute_bit_is_not_fjo() {
        use std::os::unix::fs::PermissionsExt;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let plain = first.path().join("fjo");
        std::fs::write(&plain, "").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let exe = second.path().join("fjo");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(find_on_path(Some(path), None), Some(exe));
        let only_plain = std::env::join_paths([first.path()]).unwrap();
        assert_eq!(find_on_path(Some(only_plain), None), None);
    }

    #[test]
    fn fjo_on_path_that_is_another_file_warns() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        assert_eq!(fjo(Some(&a), Some(&a)).status, Status::Ok);
        assert_eq!(fjo(Some(&a), Some(&b)).status, Status::Warning);
        assert_eq!(fjo(Some(&a), None).status, Status::Warning);
    }
}
