//! Working out which repository, host, and login a command is about.
//!
//! The resolution order below is fixed, and every miss records an [`Attempt`] so that a
//! failure can *show its work*. "could not determine which repository to use" is a useless
//! message; "I checked -R, then $FJO_REPO, then git config, then 3 remotes, and here is what
//! each one said" is a message someone can act on.
//!
//! 1. `-R/--repo` — a [`RepoRef`], so `owner/name`, `host/owner/name`, or a URL. No git
//!    repository required, which is what makes `fjo pr list -R other/repo` work from `$HOME`.
//! 2. `$FJO_REPO`, then `$FORGEJO_REPO`.
//! 3. Not inside a git work tree → [`ErrorKind::RepoNotResolved`] carrying the attempts.
//! 4. git config `remote.<name>.fjo-resolved`, written by `fjo repo set-default`.
//! 5. Remote-name scoring: `upstream` 3, `forgejo` 2, `codeberg` 2, `origin` 1, everything
//!    else 0. Highest wins; a tie at the top is [`ErrorKind::AmbiguousRemote`].
//! 6. Remotes exist but none names a configured host →
//!    [`ErrorKind::RemoteHostUnknown`].
//!
//! # The host is decided here, and only here
//!
//! [`RepoContext::host`] is not decoration: it is the host the request is *sent to*, and the
//! caller must not resolve one of its own. `hosts.toml`'s `active` is the **last** resort, below
//! the checkout's own remotes, because a clone of `code.example/them/proj` is a statement about
//! which server the command is about — far more specific than a global default that was last
//! set by whichever `fjo auth switch` ran most recently.
//!
//! Getting that order wrong is not a cosmetic bug. Resolving the *slug* from the remote and the
//! *host* from `active` sends `them/proj` to a server nobody named; the visible outcome is a
//! 404, and the invisible one — when that server happens to hold a repository of the same name
//! — is a confident, green answer about the wrong repository on the wrong instance.
//!
//! So the host precedence is:
//!
//! 1. `--host`, `$FJO_HOST`, `$FORGEJO_HOST` — the explicit instruments, and they win
//!    everywhere. A remote on another instance is then no answer to which *repository*: its
//!    `owner/name` is one there, so it is [`ErrorKind::Usage`], and `-R` names one here.
//! 2. A host named inside `-R`/`$FJO_REPO` (`host/owner/name` or a URL). Disagreeing with 1 is
//!    [`ErrorKind::Usage`] rather than a silent preference.
//! 3. The git remotes, via [`host_from_remotes`] — `fjo-resolved` first, then remote-name
//!    scoring, the same walk and the same order this module uses for the repository.
//! 4. `active`, or the sole configured host.

pub mod git;
mod remote_on;
pub mod remote_url;

use crate::config::{Env, HostKey, Hosts, Instance, NamedHost};
use crate::error::render::Command;
use crate::error::{Attempt, Error, ErrorKind, RemoteCandidate, Result, SharedName, usage};
use crate::http::redact;
use crate::types::{RepoRef, RepoSlug};

pub use git::{FakeGit, GitCli, GitCtx, Remote};
pub use remote_on::{JobCheckout, RemoteOn, Way};
pub use remote_url::{RemoteTarget, RemoteUrl, Resolution};

/// The git config key suffix `fjo repo set-default` writes.
///
/// Namespaced per remote (`remote.origin.fjo-resolved`) exactly as `gh` does with
/// `gh-resolved`, so both tools can coexist in one clone without fighting.
pub const RESOLVED_SUFFIX: &str = "fjo-resolved";

/// The `fjo-resolved` value meaning "this remote is the repository".
pub const RESOLVED_BASE: &str = "base";

/// The `fjo-resolved` value meaning "the user said none of these remotes".
pub const RESOLVED_NONE: &str = "NONE";

/// `remote.<name>.fjo-resolved`.
pub fn resolved_key(remote: &str) -> String {
    format!("remote.{remote}.{RESOLVED_SUFFIX}")
}

/// How much we prefer a remote by name.
///
/// `upstream` outranks `origin` so that in a fork checkout — the normal contributor setup —
/// `fjo pr create` and `fjo issue list` default to the upstream project rather than to the
/// contributor's own fork, which is where the pull request needs to go and where the issues
/// live. `forgejo` and `codeberg` sit between them because a user who names a remote after
/// the forge is naming the canonical one.
pub fn remote_score(name: &str) -> u8 {
    match name {
        "upstream" => 3,
        "forgejo" | "codeberg" => 2,
        "origin" => 1,
        _ => 0,
    }
}

/// The order remotes are considered in: highest [`remote_score`] first, then alphabetically.
///
/// Shared by [`resolve_repo`] and [`host_from_remotes`] precisely so the host and the
/// repository cannot be decided by two different remotes. Alphabetical second means a
/// `--debug` transcript is reproducible rather than dependent on git's output order.
fn by_preference(a: &Remote, b: &Remote) -> std::cmp::Ordering {
    remote_score(&b.name).cmp(&remote_score(&a.name)).then_with(|| a.name.cmp(&b.name))
}

/// The host this checkout is on, or `None` when its remotes say nothing usable.
///
/// "Nothing usable" covers every shape that is not an answer: outside a work tree, no remotes,
/// remotes that are local paths, remotes on a host no `hosts.toml` entry matches, and a remote
/// the user opted out of with `fjo repo set-default --none`. All of them return `Ok(None)`
/// rather than an error, because every caller has a documented fallback (`active`) and because
/// failing here would break `fjo api user` inside an unrelated clone — a GitHub checkout is not
/// a reason for fjo to stop working.
///
/// This reads the tree in the same order as [`resolve_repo`] and honours the same
/// `fjo-resolved` override, so the two always name the same host.
pub fn host_from_remotes(hosts: &Hosts, git: &dyn GitCtx) -> Result<Option<HostKey>> {
    if git.git_dir()?.is_none() {
        return Ok(None);
    }
    let mut remotes = git.remotes()?;
    remotes.sort_by(by_preference);
    let keys = hosts.remote_targets();

    // `fjo repo set-default` is the documented escape hatch, so it has to be able to move the
    // host as well as the repository.
    let configured = git.config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$"))?;
    let mut saved = None;
    for remote in &remotes {
        let key = resolved_key(&remote.name);
        let Some((_, value)) = configured.iter().find(|(k, _)| *k == key) else {
            continue;
        };
        match value.trim() {
            // The user said "none of these remotes". Inferring a host from one of them anyway
            // would be re-asking the question they already answered.
            RESOLVED_NONE => return Ok(None),
            RESOLVED_BASE => {
                if let Some((host, _)) = place_of_remote(hosts, remote, &keys)? {
                    return Ok(Some(host));
                }
            }
            // `host/owner/name` names the host outright. A bare `owner/name` names only the
            // repository, so it is no answer to *this* question and the walk continues — which
            // is also what keeps this function from recursing back into `host_from_pref`.
            other => {
                let Ok(r) = other.parse::<RepoRef>() else { continue };
                match hosts.resolve_repo(&r) {
                    // On an instance fjo does not know: it says nothing here.
                    Err(e) if matches!(e.kind(), ErrorKind::UnknownHost { .. }) => {}
                    Err(e) => return Err(e),
                    Ok(Some(key)) => return Ok(Some(key)),
                    Ok(None) => {
                        saved.get_or_insert(r.slug);
                    }
                }
            }
        }
    }

    // As many as rank the same: [`resolve_repo`] takes none of several, and the first by name would
    // be a guess when they are on different instances.
    let mut top: Vec<(HostKey, &Remote, RepoSlug)> = Vec::new();
    for remote in &remotes {
        if top.first().is_some_and(|(_, r, _)| remote_score(&r.name) > remote_score(&remote.name)) {
            break;
        }
        if let Some((host, slug)) = place_of_remote(hosts, remote, &keys)? {
            top.push((host, remote, slug));
        }
    }
    if top.windows(2).any(|two| !hosts.same_instance(&two[0].0, &two[1].0)) {
        let candidates = top.iter().map(|(host, remote, slug)| candidate(remote, host, slug));
        return Err(Error::new(ErrorKind::AmbiguousRemote {
            candidates: candidates.collect(),
            saved: saved.map(|slug| slug.to_string()),
        }));
    }
    Ok(top.into_iter().next().map(|(host, ..)| host))
}

fn candidate(remote: &Remote, host: &HostKey, slug: &RepoSlug) -> RemoteCandidate {
    RemoteCandidate { remote: remote.name.clone(), host: host.to_string(), slug: slug.to_string() }
}

/// The known instance the first of `remote`'s URLs that is on one is on, and the repository there.
/// An error when its name is that of several: the next remote, or the active host, would be a
/// guess.
fn place_of_remote(
    hosts: &Hosts,
    remote: &Remote,
    keys: &[RemoteTarget<'_>],
) -> Result<Option<(HostKey, RepoSlug)>> {
    for url in remote.urls() {
        match remote_url::resolve(url, keys) {
            Resolution::Matched { host, slug } => {
                return hosts.lookup_seen(host.as_str()).map(|host| Some((host, slug)));
            }
            Resolution::Ambiguous { url, hosts: named } => {
                return Err(remote_ambiguous(hosts, &remote.name, &url, &named));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Which rule produced a [`RepoContext`]. Surfaced by `--debug` and by
/// `fjo repo set-default --view`, both of which exist to answer "why is fjo talking to
/// *that* repository?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoSource {
    /// `-R/--repo`.
    Flag,
    /// `$FJO_REPO` or `$FORGEJO_REPO`.
    Env { var: &'static str },
    /// A web URL on the command line, of a page in the repository.
    Url,
    /// git config `remote.<remote>.fjo-resolved = <value>`.
    GitConfig { remote: String, value: String },
    /// Remote-name scoring picked this remote.
    Remote { remote: String, score: u8 },
}

impl RepoSource {
    /// Whether the repository was inferred from the current checkout's remotes, so that the
    /// checkout's objects and branches are that repository's.
    ///
    /// `-R`, `$FJO_REPO` and a URL can name any repository, whatever is checked out here, and so
    /// can a repository saved by name in `fjo-resolved`: only `base` says it is the remote's.
    pub fn is_checkout(&self) -> bool {
        match self {
            Self::Remote { .. } => true,
            Self::GitConfig { value, .. } => value == RESOLVED_BASE,
            Self::Flag | Self::Env { .. } | Self::Url => false,
        }
    }
}

impl std::fmt::Display for RepoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flag => f.write_str("-R/--repo"),
            Self::Env { var } => write!(f, "${var}"),
            Self::Url => f.write_str("the URL given"),
            Self::GitConfig { remote, value } => {
                // A URL is a legal value, and one with a password in it is what git allows too.
                write!(f, "git config remote.{remote}.{RESOLVED_SUFFIX}={}", redact::typed(value))
            }
            Self::Remote { remote, score } => write!(f, "remote {remote:?} (score {score})"),
        }
    }
}

/// The resolved target of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoContext {
    pub host: Instance,
    /// `None` when the host has no login yet. Deliberately not an error here: a missing
    /// credential is the HTTP layer's problem to report, with its own remedy, and failing
    /// during *repository* resolution would print the wrong advice.
    pub login: Option<String>,
    pub slug: RepoSlug,
    pub source: RepoSource,
}

impl RepoContext {
    /// This repository as a follow-up command names it: `--host <saved name> -R owner/name`
    /// through [`command`](crate::error::render::command), so the advice reaches this
    /// instance from wherever it is pasted.
    pub fn repo_ref(&self) -> RepoRef {
        RepoRef { host: Some(NamedHost::from(self.host.key())), slug: self.slug.clone() }
    }

    /// `fjo <words> --host <saved name> -R owner/name`: a command a hint names next for this
    /// repository, through [`command`](crate::error::render::command), so it reaches this
    /// repository on this instance from wherever it is pasted.
    pub fn command(&self, words: &str) -> String {
        self.command_with(words, &[]).to_string()
    }

    /// [`RepoContext::command`] for a command with operands the user named, which are quoted,
    /// and put behind `--` when one starts with `-`; see
    /// [`command_with`](crate::error::render::command_with). A flag to add goes through
    /// [`Command::flag`](crate::error::render::Command::flag).
    pub fn command_with(&self, words: &str, operands: &[&str]) -> crate::error::render::Command {
        crate::error::render::command_with(
            words,
            operands,
            Some(&self.host.to_string()),
            Some(&self.slug),
        )
    }
}

/// Command-line inputs to resolution. All optional; everything else comes from the
/// environment, git, and `hosts.toml`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ResolveOptions<'a> {
    pub repo: Option<&'a RepoRef>,
    pub host: Option<&'a str>,
    pub login: Option<&'a str>,
    /// The host for a repository whose host nothing names, ahead of `hosts.toml`'s `active`:
    /// inside a Forgejo Actions job, the instance the job runs on.
    pub default_host: Option<&'a HostKey>,
    /// What the Forgejo Actions job this is part of checked out.
    pub job: Option<&'a JobCheckout>,
}

/// Requires a git work tree, for commands that genuinely cannot work without one
/// (`fjo repo set-default`, `fjo pr checkout`).
///
/// [`resolve_repo`] deliberately does *not* use this: it reports
/// [`ErrorKind::RepoNotResolved`] instead, because that variant carries the list of things it
/// tried, and "not a git repository" is only the last of them.
pub fn require_git_repo(git: &dyn GitCtx) -> Result<std::path::PathBuf> {
    git.git_dir()?.ok_or_else(|| Error::new(ErrorKind::NotAGitRepo))
}

/// Resolves the repository a command is about. See the module docs for the order.
pub fn resolve_repo(
    opts: &ResolveOptions<'_>,
    hosts: &Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    let found = find_repo(opts, hosts, git, env)?;
    Ok(RepoContext { host: found.host.in_job(opts.job.cloned()), ..found })
}

fn find_repo(
    opts: &ResolveOptions<'_>,
    hosts: &Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    let mut tried: Vec<Attempt> = Vec::new();

    // The host the user asked for, and where they asked for it — the label is needed so a
    // conflict can name both sides.
    let host_pref: Option<(String, &'static str)> = opts
        .host
        .map(|h| (h.to_owned(), "--host"))
        .or_else(|| env.get("FJO_HOST").map(|v| (v, "$FJO_HOST")))
        .or_else(|| env.get("FORGEJO_HOST").map(|v| (v, "$FORGEJO_HOST")));

    let login_pref: Option<String> = opts
        .login
        .map(str::to_owned)
        .or_else(|| env.get("FJO_USER"))
        .or_else(|| env.get("FORGEJO_USER"));

    // ---------------------------------------------------------------- 1. -R/--repo
    if let Some(r) = opts.repo {
        let host = repo_host(hosts, r, "-R", &host_pref, opts.default_host, git, env)?;
        return finish(hosts, host, login_pref.as_deref(), r.slug.clone(), RepoSource::Flag);
    }
    tried.push(Attempt::new("-R/--repo", "not given"));

    // ------------------------------------------------------- 2. $FJO_REPO, $FORGEJO_REPO
    for (var, label) in [("FJO_REPO", "$FJO_REPO"), ("FORGEJO_REPO", "$FORGEJO_REPO")] {
        let Some(value) = env.get(var) else {
            tried.push(Attempt::new(label, "not set"));
            continue;
        };
        let r: RepoRef =
            value.parse().map_err(|e| usage(format!("${var} is not a repository: {e}")))?;
        let host = repo_host(hosts, &r, label, &host_pref, opts.default_host, git, env)?;
        let var: &'static str = if var == "FJO_REPO" { "FJO_REPO" } else { "FORGEJO_REPO" };
        return finish(hosts, host, login_pref.as_deref(), r.slug, RepoSource::Env { var });
    }

    // -------------------------------------------------------------- 3. a git work tree?
    if git.git_dir()?.is_none() {
        tried.push(Attempt::new(
            "git work tree",
            "not inside one, so there are no remotes to inspect",
        ));
        return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
    }

    let remotes = git.remotes()?;
    // Highest score first, then alphabetically, so the order this walks in is deterministic
    // and a `--debug` transcript is reproducible.
    let mut ordered: Vec<&Remote> = remotes.iter().collect();
    ordered.sort_by(|a, b| by_preference(a, b));

    let keys = hosts.remote_targets();
    // The client is built for the instance named, and the `owner/name` in a remote's URL is a
    // repository on the remote's: `fjo run delete 7 --host other.example` inside a clone of
    // `code.example/them/proj` would delete from whatever `them/proj` is on `other.example`. So
    // with one named, only the remotes on it say anything.
    let asked = match &host_pref {
        Some((host, _)) => {
            Some(Instance::new(hosts.lookup(host)?, hosts).in_job(opts.job.cloned()))
        }
        None => None,
    };
    let host_of = |matched: HostKey| match &asked {
        Some(asked) => Ok(asked.key().clone()),
        // Matched from a remote, which names the instance: refused when it is saved twice.
        None => hosts.lookup_seen(matched.as_str()),
    };
    let mut elsewhere: Option<(String, String)> = None;

    // ------------------------------------------- 4. remote.<name>.fjo-resolved
    let configured = git.config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$"))?;
    for remote in &ordered {
        let key = resolved_key(&remote.name);
        let Some((_, value)) = configured.iter().find(|(k, _)| *k == key) else {
            continue;
        };
        let value = value.trim();

        // A name saved with its host is on that one, whatever the remote says.
        if !matches!(value.parse::<RepoRef>(), Ok(r) if r.host.is_some())
            && let Some(RemoteOn::Another(there)) = asked.as_ref().map(|a| a.remote_on(remote))
        {
            elsewhere.get_or_insert((remote.name.clone(), there));
            continue;
        }

        if value == RESOLVED_NONE {
            // The user explicitly said "none of these remotes". Stop, rather than falling
            // through to scoring and re-asking the question they already answered.
            tried.push(Attempt::new(
                "git config fjo-resolved",
                format!(
                    "{key} is {RESOLVED_NONE}: you opted out for this remote. Pass \
                     -R owner/name, or run `fjo repo set-default` to choose one"
                ),
            ));
            return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
        }

        if value == RESOLVED_BASE {
            // This remote *is* the repository, so its URL is authoritative.
            match seen_on(remote, asked.as_ref(), &keys) {
                Seen::Repo(host, slug) => {
                    return finish(
                        hosts,
                        host_of(host)?,
                        login_pref.as_deref(),
                        slug,
                        RepoSource::GitConfig {
                            remote: remote.name.clone(),
                            value: value.to_owned(),
                        },
                    );
                }
                Seen::UnknownHost(url) => {
                    return Err(remote_host_unknown(hosts, asked.as_ref(), &remote.name, &url));
                }
                Seen::Ambiguous(url, named) => {
                    let named: Vec<&HostKey> = named.iter().collect();
                    return Err(remote_ambiguous(hosts, &remote.name, &url, &named));
                }
                Seen::Elsewhere(_) | Seen::Nothing => {}
            }
            tried.push(Attempt::new(
                "git config fjo-resolved",
                format!(
                    "{key} is `{RESOLVED_BASE}`, but {}'s URL is not a repository URL",
                    remote.name
                ),
            ));
            continue;
        }

        // `owner/name` or `host/owner/name`, used verbatim — no URL parsing at all, which is
        // exactly why `set-default` is the documented escape hatch for SSH aliases and for
        // any URL shape this parser gets wrong.
        let r: RepoRef = value.parse().map_err(|e| {
            usage(format!(
                "git config {key} is {:?}, which is not `{RESOLVED_BASE}`, \
                 `{RESOLVED_NONE}`, `owner/name`, or `host/owner/name`: {e}",
                redact::typed(value)
            ))
        })?;
        let named_by = format!("git config {key}");
        let host = repo_host(hosts, &r, &named_by, &host_pref, opts.default_host, git, env)?;
        return finish(
            hosts,
            host,
            login_pref.as_deref(),
            r.slug,
            RepoSource::GitConfig { remote: remote.name.clone(), value: value.to_owned() },
        );
    }
    tried.push(Attempt::new("git config fjo-resolved", "not set on any remote"));

    // ------------------------------------------------------ 5. and 6. remote-name scoring
    let mut matched: Vec<(u8, &Remote, HostKey, RepoSlug)> = Vec::new();
    let mut unknown: Option<(&str, RemoteUrl)> = None;

    for remote in &ordered {
        match seen_on(remote, asked.as_ref(), &keys) {
            Seen::Repo(host, slug) => {
                matched.push((remote_score(&remote.name), remote, host, slug));
            }
            // Remember the first (highest-scoring) one, so the error names the remote the user
            // most likely meant.
            Seen::UnknownHost(url) => {
                unknown.get_or_insert((&remote.name, url));
            }
            // One that outranks it is the answer without it.
            Seen::Ambiguous(url, named) => {
                if matched.iter().all(|(score, ..)| *score <= remote_score(&remote.name)) {
                    let named: Vec<&HostKey> = named.iter().collect();
                    return Err(remote_ambiguous(hosts, &remote.name, &url, &named));
                }
            }
            Seen::Elsewhere(there) => {
                elsewhere.get_or_insert((remote.name.clone(), there));
            }
            Seen::Nothing => {}
        }
    }

    if matched.is_empty() {
        if let Some(there) = elsewhere {
            return Err(remote_elsewhere(&host_pref, there));
        }
        if let Some((remote, url)) = unknown {
            return Err(remote_host_unknown(hosts, asked.as_ref(), remote, &url));
        }
        tried.push(Attempt::new(
            "git remotes",
            if remotes.is_empty() {
                "this repository has no remotes".to_owned()
            } else {
                format!(
                    "none of {} named a repository on a known host",
                    remotes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
                )
            },
        ));
        return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
    }

    let top = matched.iter().map(|(s, ..)| *s).max().unwrap_or(0);
    let at_top: Vec<&(u8, &Remote, HostKey, RepoSlug)> =
        matched.iter().filter(|(s, ..)| *s == top).collect();

    if at_top.len() > 1 {
        // Two equally-plausible remotes. Guessing would silently operate on the wrong
        // repository, so name them all and let `fjo repo set-default` settle it.
        return Err(Error::new(ErrorKind::AmbiguousRemote {
            candidates: at_top
                .iter()
                .map(|(_, remote, host, slug)| candidate(remote, host, slug))
                .collect(),
            saved: None,
        }));
    }

    let (score, remote, host, slug) = at_top[0];
    finish(
        hosts,
        host_of(host.clone())?,
        login_pref.as_deref(),
        slug.clone(),
        RepoSource::Remote { remote: remote.name.clone(), score: *score },
    )
}

/// The host `repo` is on: the one it names, or [`host_from_pref`]'s answer. `named_by` is what
/// named it (`-R`, `$FJO_REPO`, a git config key), for the refusal.
///
/// A host `repo` names must be the one `--host` or `$FJO_HOST` names when either does: the
/// client is built for that one, so [`RepoContext::host`] would otherwise be an instance the
/// command does not talk to, and a repository of the same name on the other would be acted on.
/// Silently preferring either would send the request to a host the user did not name.
fn repo_host(
    hosts: &Hosts,
    repo: &RepoRef,
    named_by: &str,
    pref: &Option<(String, &'static str)>,
    default_host: Option<&HostKey>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<HostKey> {
    // A host inside a repository is looked up as typed, as `--host` is ([`Hosts::lookup`]):
    // exactly a saved name selects that entry, any other spelling of an instance saved twice is
    // refused.
    if let (Some(named), Some((from_host, label))) = (&repo.host, pref) {
        let asked = hosts.lookup(from_host)?;
        return match hosts.resolve_repo(repo) {
            // One instance: the entry is the one `--host` spells, as the runtime that builds the
            // client reads it, so the two share credentials.
            Ok(Some(on)) if hosts.same_instance(&on, &asked) => Ok(asked),
            Ok(_) => Err(disagree(named_by, named, label, from_host)),
            Err(e) if matches!(e.kind(), ErrorKind::UnknownHost { .. }) => {
                Err(disagree(named_by, named, label, from_host))
            }
            Err(e) => Err(e),
        };
    }
    match hosts.resolve_repo(repo)? {
        Some(named) => Ok(named),
        // Without a host, `owner/name` inside a checkout picks up that checkout's host instead of
        // `active`.
        None => host_from_pref(hosts, pref, default_host, git, env),
    }
}

fn disagree(named_by: &str, named: &NamedHost, label: &str, from_host: &str) -> Error {
    let from_host = redact::typed(from_host);
    usage(format!(
        "{named_by} names host {named}, but {label} says {from_host}; they must agree, so drop \
         one of them, or name the repository with -R owner/name"
    ))
}

/// The repository the URLs of `remote` name, and the known instance it is on, when nothing else
/// names one: what `fjo-resolved = base` on it stands for.
pub fn base_of(hosts: &Hosts, remote: &Remote) -> Option<(HostKey, RepoSlug)> {
    match seen_on(remote, None, &hosts.remote_targets()) {
        Seen::Repo(host, slug) => Some((hosts.lookup_seen(host.as_str()).ok()?, slug)),
        Seen::UnknownHost(_) | Seen::Ambiguous(..) | Seen::Elsewhere(_) | Seen::Nothing => None,
    }
}

/// What a remote says about the repository, for [`resolve_repo`].
enum Seen {
    Repo(HostKey, RepoSlug),
    /// On a host fjo does not know.
    UnknownHost(RemoteUrl),
    /// On a name several known instances go by, these.
    Ambiguous(RemoteUrl, Vec<HostKey>),
    /// On another instance than the one named, this one.
    Elsewhere(String),
    Nothing,
}

/// The repository `remote` is: on `asked`, the instance `--host` or `$FJO_HOST` names, or on
/// whichever known one its URLs match first when neither does.
fn seen_on(remote: &Remote, asked: Option<&Instance>, keys: &[RemoteTarget<'_>]) -> Seen {
    let on = asked.map(|asked| (asked, asked.remote_on(remote)));
    if let Some((asked, RemoteOn::This(slug))) = on {
        return slug.map_or(Seen::Nothing, |slug| Seen::Repo(asked.key().clone(), slug));
    }
    let mut unknown = None;
    for url in remote.urls() {
        match remote_url::resolve(url, keys) {
            Resolution::Matched { host, slug } if on.is_none() => {
                return Seen::Repo(host.clone(), slug);
            }
            Resolution::Ambiguous { url, hosts } if on.is_none() => {
                return Seen::Ambiguous(url, hosts.into_iter().cloned().collect());
            }
            Resolution::UnknownHost { url } => {
                unknown.get_or_insert(url);
            }
            // Skip rather than fail: a local-path remote, or a `file://` mirror, is not an error,
            // it is just not a forge.
            _ => {}
        }
    }
    match (unknown, on) {
        (Some(url), _) => Seen::UnknownHost(url),
        (None, Some((_, RemoteOn::Another(there)))) => Seen::Elsewhere(there),
        _ => Seen::Nothing,
    }
}

/// [`ErrorKind::RemoteHostUnknown`] for `remote`, whose `url` matched no configured host. That of
/// an SSH remote is most likely an `~/.ssh/config` alias for the instance the command is about,
/// when the user named one, or for the only one there is, so the error says how to tell fjo.
fn remote_host_unknown(
    hosts: &Hosts,
    asked: Option<&Instance>,
    remote: &str,
    url: &RemoteUrl,
) -> Error {
    let only = match hosts.hosts() {
        [only] => Some(&only.name),
        _ => None,
    };
    let ssh_alias_for = asked.map(Instance::key).or(only).filter(|_| url.is_ssh_like());
    Error::new(ErrorKind::RemoteHostUnknown {
        remote: remote.to_owned(),
        host: url.authority(),
        ssh_alias_for: ssh_alias_for.map(ToString::to_string),
    })
}

/// The refusal of `remote`, whose SSH `url` is on a name that all of `named` go by.
fn remote_ambiguous(hosts: &Hosts, remote: &str, url: &RemoteUrl, named: &[&HostKey]) -> Error {
    let is_alias = |key: &&&HostKey| {
        let entry = hosts.get(key);
        entry.and_then(|h| h.settings.ssh_host.as_ref()).is_some_and(|a| url.matches_alias(a))
    };
    // Two that are called the same by their settings are told apart by taking the name from one;
    // two on one hostname by giving it to one.
    let aliased: Vec<&HostKey> = named.iter().filter(is_alias).copied().collect();
    let settle = if aliased.is_empty() {
        named.iter().map(|key| name_in_ssh(url, key)).collect()
    } else {
        let unset = |key: &&HostKey| Command::new("config unset ssh_host").with_host(key.as_str());
        aliased.iter().map(unset).collect()
    };
    Error::new(ErrorKind::RemoteOnSeveralHosts(SharedName {
        remote: remote.to_owned(),
        name: url.host.clone(),
        hosts: named.iter().map(ToString::to_string).collect(),
        aliased: !aliased.is_empty(),
        settle,
    }))
}

/// The command that says that an SSH remote on `url`'s host and port is on `host`.
fn name_in_ssh(url: &RemoteUrl, host: &HostKey) -> Command {
    let name = match url.port {
        Some(port) => format!("{}:{port}", url.host),
        None => url.host.clone(),
    };
    Command::new("config set ssh_host").operand(&name).with_host(host.as_str())
}

/// The command that makes a remote at `url` one of `host`'s, when nothing in it says so: an SSH
/// URL on a hostname that other saved hosts have too, or on one that is no host's. `None` when fjo
/// finds `host` by it.
pub fn unfindable(hosts: &Hosts, host: &HostKey, url: &str) -> Option<Command> {
    let parsed = remote_url::parse(url).filter(RemoteUrl::is_ssh_like)?;
    match remote_url::resolve(url, &hosts.remote_targets()) {
        Resolution::Matched { host: found, .. } if hosts.same_instance(found, host) => None,
        _ => Some(name_in_ssh(&parsed, host)),
    }
}

/// How [`remote_elsewhere`] starts.
const ELSEWHERE: &str = "this checkout's remote ";

/// Whether `e`, from [`resolve_repo`], says that there is no repository of this instance here:
/// no checkout, no remote on a known host, or none on the instance that was named. Any other
/// failure is about one there is, or several.
pub fn none_here(e: &Error) -> bool {
    match e.kind() {
        ErrorKind::NotAGitRepo
        | ErrorKind::RepoNotResolved { .. }
        | ErrorKind::RemoteHostUnknown { .. } => true,
        ErrorKind::Usage(said) => said.starts_with(ELSEWHERE),
        _ => false,
    }
}

/// The refusal of a checkout none of whose remotes is on the instance named: `remote` is on
/// `there`.
fn remote_elsewhere(
    pref: &Option<(String, &'static str)>,
    (remote, there): (String, String),
) -> Error {
    let (from_host, label) = match pref {
        Some((host, label)) => (redact::typed(host), *label),
        None => (String::new(), ""),
    };
    usage(format!(
        "{ELSEWHERE}{remote} is on {there}, but {label} says {from_host}; pass \
         -R owner/name to name a repository there, or add a remote for it and choose it with \
         `fjo repo set-default`"
    ))
}

/// The host to use when the repository itself did not name one: the `--host`/env preference if
/// given, then the checkout's own remotes, then the caller's default, and only then `active`.
///
/// The middle step is the one that is easy to leave out, and leaving it out is the bug this
/// module's docs describe: `fjo pr list -R them/sibling` typed inside a clone of
/// `code.example/me/proj` means the sibling repository *on this server*, not the same path on
/// whichever host `fjo auth switch` last made active.
fn host_from_pref(
    hosts: &Hosts,
    pref: &Option<(String, &'static str)>,
    default_host: Option<&HostKey>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<HostKey> {
    match pref {
        Some((h, _)) => hosts.lookup(h),
        None => match host_from_remotes(hosts, git)? {
            Some(key) => Ok(key),
            None => match default_host {
                Some(key) => Ok(key.clone()),
                None => hosts.resolve_host(None, env),
            },
        },
    }
}

/// Validates the host and attaches a login.
fn finish(
    hosts: &Hosts,
    host: HostKey,
    login: Option<&str>,
    slug: RepoSlug,
    source: RepoSource,
) -> Result<RepoContext> {
    // The saved host, under the name its credentials are filed under, however `host` spells it.
    let host = hosts.lookup(host.as_str())?;
    // An explicitly requested login that does not exist is a usage error; an absent default
    // is not, because the auth layer reports that far better than we can here.
    let login = match login {
        Some(u) => Some(hosts.resolve_login(&host, Some(u))?),
        None => hosts.resolve_login(&host, None).ok(),
    };
    Ok(RepoContext { host: Instance::new(host, hosts), login, slug, source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{InstanceKey, MapEnv};
    use crate::error::Tie;

    fn hosts_with(inputs: &[&str]) -> Hosts {
        let mut h = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        for i in inputs {
            let key = h.add_host(i).unwrap().name.clone();
            h.add_login(&key, "me", None, vec![], None).unwrap();
        }
        h
    }

    fn resolve(
        git: &dyn GitCtx,
        hosts: &Hosts,
        env: &MapEnv,
        opts: ResolveOptions<'_>,
    ) -> Result<RepoContext> {
        resolve_repo(&opts, hosts, git, env)
    }

    #[test]
    fn fork_checkout_defaults_to_upstream() {
        // The scoring rule's whole purpose: in a fork, a pull request belongs to the
        // upstream project, not to the contributor's own copy. Getting this backwards means
        // every `fjo pr create` opens a PR against the fork.
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/fork.git")
            .with_remote("upstream", "https://git.example.org/them/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.source, RepoSource::Remote { remote: "upstream".into(), score: 3 });
        assert_eq!(ctx.login.as_deref(), Some("me"));
    }

    #[test]
    fn origin_wins_over_an_unrecognised_name() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/proj.git")
            .with_remote("mirror", "https://git.example.org/backup/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn a_tie_at_the_top_is_ambiguous() {
        // Two zero-score remotes: guessing would silently target the wrong repository.
        let git = FakeGit::repo()
            .with_remote("alpha", "https://git.example.org/a/x.git")
            .with_remote("beta", "https://git.example.org/b/x.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::AmbiguousRemote { candidates, .. } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].remote, "alpha");
                assert_eq!(candidates[1].slug, "b/x");
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// Bug this prevents: a checkout with a default saved without its host, and remotes on two
    /// instances, told to save one of the two remotes' repositories instead of the default.
    #[test]
    fn a_default_without_its_host_is_named_when_the_remotes_leave_the_host_open() {
        let git = FakeGit::repo()
            .with_remote("aa", "https://git.example.org/a/x.git")
            .with_remote("bb", "https://codeberg.org/b/x.git");
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        for (value, want) in [(None, None), (Some("o/r"), Some("o/r"))] {
            let git = match value {
                Some(value) => git.clone().with_config(&resolved_key("bb"), value),
                None => git.clone(),
            };
            let e = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
            let ErrorKind::AmbiguousRemote { candidates, saved } = e.kind() else {
                panic!("wrong kind: {e:?}")
            };
            assert_eq!((candidates.len(), saved.as_deref()), (2, want));
            let Some(Tie::Remotes { saved, .. }) = e.kind().tie() else { panic!("{e:?}") };
            assert_eq!(saved.as_deref(), want, "a command that goes on keeps it");
        }
    }

    #[test]
    fn fjo_resolved_base_uses_that_remotes_url() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/fork.git")
            .with_remote("upstream", "https://git.example.org/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        // `base` on origin beats upstream's higher score: the user said so explicitly.
        assert_eq!(ctx.slug.to_string(), "me/fork");
        assert_eq!(
            ctx.source,
            RepoSource::GitConfig { remote: "origin".into(), value: "base".into() }
        );
    }

    /// Bug this prevents: a URL saved with a password in it printed by `--debug` and by
    /// `repo set-default --view`, or by the refusal of a value that names no repository.
    #[test]
    fn a_saved_url_is_shown_without_its_password() {
        let hosts = hosts_with(&["git.example.org"]);
        let resolved = |value: &str| {
            let git = FakeGit::repo()
                .with_remote("origin", "https://git.example.org/me/fork.git")
                .with_config(&resolved_key("origin"), value);
            resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default())
        };
        let source = resolved("https://me:s3cret@git.example.org/o/r").unwrap().source.to_string();
        assert!(source.ends_with("@git.example.org/o/r"), "{source}");
        assert!(!source.contains("s3cret"), "{source}");
        let refused = resolved("https://me:s3cret@git.example.org/o").unwrap_err().to_string();
        assert!(refused.contains("fjo-resolved") && !refused.contains("s3cret"), "{refused}");
    }

    #[test]
    fn fjo_resolved_owner_name_bypasses_url_parsing() {
        // The escape hatch for an SSH alias: the remote URL is unparseable, and set-default
        // still works because it never looks at the URL.
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "them/proj");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.host.as_str(), "git.example.org");
    }

    #[test]
    fn fjo_resolved_host_owner_name_picks_the_host() {
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "codeberg.org/them/proj");
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "codeberg.org");
        assert_eq!(ctx.slug.to_string(), "them/proj");
    }

    #[test]
    fn fjo_resolved_none_stops_instead_of_prompting_forever() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_NONE);
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RepoNotResolved { tried } => {
                assert!(
                    tried.iter().any(|a| a.outcome.contains("NONE")),
                    "the attempts must say the user opted out: {tried:?}"
                );
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn not_a_git_repo_reports_what_it_tried() {
        let hosts = hosts_with(&["git.example.org"]);
        let err =
            resolve(&FakeGit::not_a_repo(), &hosts, &MapEnv::new(), ResolveOptions::default())
                .unwrap_err();
        match &*err.kind {
            ErrorKind::RepoNotResolved { tried } => {
                let what: Vec<&str> = tried.iter().map(|a| a.what).collect();
                assert_eq!(what, ["-R/--repo", "$FJO_REPO", "$FORGEJO_REPO", "git work tree"]);
            }
            other => panic!("wrong kind: {other:?}"),
        }
        // ...while a command that truly needs a work tree gets the specific variant.
        assert!(matches!(
            *require_git_repo(&FakeGit::not_a_repo()).unwrap_err().kind,
            ErrorKind::NotAGitRepo
        ));
    }

    #[test]
    fn unconfigured_host_names_the_remote_and_the_host() {
        let git = FakeGit::repo().with_remote("origin", "https://other.example/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RemoteHostUnknown { remote, host, ssh_alias_for } => {
                assert_eq!(remote, "origin");
                assert_eq!(host, "other.example");
                assert_eq!(ssh_alias_for, &None, "an HTTPS remote is no SSH alias");
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn unparseable_remotes_are_skipped_not_fatal() {
        // A local mirror alongside a real remote must not break resolution.
        let git = FakeGit::repo()
            .with_remote("backup", "/srv/mirrors/proj.git")
            .with_remote("origin", "https://git.example.org/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn push_url_is_tried_when_the_fetch_url_is_not_a_forge() {
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "/srv/cache/proj.git",
            "https://git.example.org/me/proj.git",
        );
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn fetch_url_wins_over_push_url() {
        // Triangular workflow: fetch from upstream, push to a fork. The command is about
        // what we fetch.
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "https://git.example.org/them/proj.git",
            "https://git.example.org/me/fork.git",
        );
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
    }

    #[test]
    fn repo_flag_needs_no_git_repo() {
        let hosts = hosts_with(&["git.example.org"]);
        let r: RepoRef = "them/proj".parse().unwrap();
        let ctx = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.source, RepoSource::Flag);
    }

    #[test]
    fn repo_flag_host_conflicting_with_host_flag_is_a_usage_error() {
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let r: RepoRef = "codeberg.org/them/proj".parse().unwrap();
        let err = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), host: Some("git.example.org"), ..Default::default() },
        )
        .unwrap_err();
        match &*err.kind {
            // Both values must appear, or the user cannot tell which to change.
            ErrorKind::Usage(m) => {
                assert!(m.contains("codeberg.org"), "{m}");
                assert!(m.contains("git.example.org"), "{m}");
            }
            other => panic!("wrong kind: {other:?}"),
        }
        // The same conflict via the environment is caught too, and names the variable.
        let env = MapEnv::new().with("FORGEJO_HOST", "git.example.org");
        let err = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &env,
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap_err();
        match &*err.kind {
            ErrorKind::Usage(m) => assert!(m.contains("FORGEJO_HOST"), "{m}"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// Bug this prevents: `$FJO_REPO`, `$FORGEJO_REPO` or `fjo-resolved` naming one instance and
    /// `--host` or `$FJO_HOST` another. The context said the first while the client was built for
    /// the second, so a run of the repository named was deleted on the other instance.
    #[test]
    fn a_repository_on_another_host_than_the_one_named_is_refused_wherever_it_is_named() {
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let elsewhere = "https://codeberg.org/them/proj";
        let plain = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let key = resolved_key("origin");
        let pinned = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/proj.git")
            .with_config(&key, "codeberg.org/them/proj");
        let env = |host: &str| MapEnv::new().with("FJO_HOST", host);
        for (git, env, by) in [
            (&plain, env("git.example.org").with("FJO_REPO", elsewhere), "$FJO_REPO"),
            (&plain, env("git.example.org").with("FORGEJO_REPO", elsewhere), "$FORGEJO_REPO"),
            (&pinned, env("git.example.org"), key.as_str()),
        ] {
            let err = resolve(git, &hosts, &env, ResolveOptions::default()).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{by}: {err}");
            let said = err.to_string();
            assert!(said.contains(by) && said.contains("$FJO_HOST"), "{by}: {said}");
            assert!(said.contains("codeberg.org") && said.contains("git.example.org"), "{said}");
        }
        // Naming the same instance twice is agreement, however it is spelled.
        for (git, env) in [
            (&plain, env("https://codeberg.org").with("FJO_REPO", elsewhere)),
            (&pinned, env("codeberg.org")),
        ] {
            let ctx = resolve(git, &hosts, &env, ResolveOptions::default()).unwrap();
            assert_eq!(ctx.host.as_str(), "codeberg.org");
        }
    }

    #[test]
    fn env_repo_precedence_and_shape() {
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");

        // FJO_REPO beats FORGEJO_REPO...
        let env = MapEnv::new().with("FJO_REPO", "a/one").with("FORGEJO_REPO", "b/two");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "a/one");
        assert_eq!(ctx.source, RepoSource::Env { var: "FJO_REPO" });

        // ...and both beat the git remote.
        let env = MapEnv::new().with("FORGEJO_REPO", "codeberg.org/b/two");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "codeberg.org");
        assert_eq!(ctx.slug.to_string(), "b/two");

        // A malformed value is a usage error naming the variable, not a silent fallthrough.
        let env = MapEnv::new().with("FJO_REPO", "justaname");
        match &*resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap_err().kind {
            ErrorKind::Usage(m) => assert!(m.contains("FJO_REPO"), "{m}"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn subpath_install_resolves_through_a_remote() {
        let git = FakeGit::repo().with_remote("origin", "https://example.org/forgejo/me/proj.git");
        let hosts = hosts_with(&["https://example.org/forgejo"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "example.org/forgejo");
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    /// Bug this prevents: `-R` or `$FJO_REPO` naming a repository on a subpath install by its
    /// URL (`https://example.org/forgejo/o/r`) looked up on `example.org`, which is not saved, so
    /// the saved `example.org/forgejo` was never found. The prefix is part of the host.
    #[test]
    fn a_subpath_install_resolves_through_the_repo_flag_and_variable() {
        let hosts = hosts_with(&["https://example.org/forgejo", "example.org"]);
        let outside = FakeGit::not_a_repo();
        for typed in ["https://example.org/forgejo/them/proj", "example.org/forgejo/them/proj.git"]
        {
            let r: RepoRef = typed.parse().unwrap();
            let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
            let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).expect(typed);
            assert_eq!(
                (ctx.host.as_str(), ctx.slug.to_string().as_str()),
                ("example.org/forgejo", "them/proj")
            );
            let env = MapEnv::new().with("FJO_REPO", typed);
            let ctx = resolve(&outside, &hosts, &env, ResolveOptions::default()).expect(typed);
            assert_eq!(ctx.host.as_str(), "example.org/forgejo", "{typed}");
        }
        let r: RepoRef = "https://example.org/them/proj".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
        let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "example.org", "a root install is its own host");
    }

    #[test]
    fn explicit_login_that_does_not_exist_is_a_usage_error() {
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { login: Some("someone-else"), ..Default::default() },
        )
        .unwrap_err();
        assert!(matches!(*err.kind, ErrorKind::Usage(_)));
    }

    #[test]
    fn a_host_with_no_login_still_resolves() {
        // Repository resolution must not fail on an auth problem: the HTTP layer's
        // NotAuthenticated message is far more useful than one from here.
        let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("git.example.org").unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.login, None);
    }

    // ---------------------------------------------------------------------------------
    // Host resolution must follow the remote, not `hosts.toml`'s `active`.
    //
    // The bug these cover, in one sentence: a clone of `code.example/them/proj` with
    // `active = "other.example"` resolved the *slug* from the remote and the *host* from
    // `active`, and sent the request to a server nobody named. A 404 is the lucky outcome;
    // when the other server happens to hold a repository of the same name, the answer comes
    // back green from the wrong instance.
    // ---------------------------------------------------------------------------------

    /// `active` is the *last* resort, so a repository flag with no host must take the host from
    /// the checkout it was typed in.
    #[test]
    fn the_repo_flag_without_a_host_uses_the_remotes_host_not_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");

        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();

        assert_eq!(ctx.host.as_str(), "code.example", "-R must not fall through to `active`");
        assert_eq!(ctx.slug.to_string(), "them/sibling");
    }

    /// The same for `$FJO_REPO`: the variable names a repository, not a server.
    #[test]
    fn an_env_repo_without_a_host_uses_the_remotes_host_not_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");
        let env = MapEnv::new().with("FJO_REPO", "them/sibling");

        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "code.example");
    }

    /// …and an explicit host still wins, or `--host` would have become unusable.
    #[test]
    fn an_explicit_host_still_outranks_the_remote() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");
        let r: RepoRef = "them/sibling".parse().unwrap();

        for (opts, env, why) in [
            (
                ResolveOptions {
                    repo: Some(&r),
                    host: Some("other.example"),
                    login: None,
                    ..Default::default()
                },
                MapEnv::new(),
                "--host",
            ),
            (
                ResolveOptions { repo: Some(&r), ..Default::default() },
                MapEnv::new().with("FJO_HOST", "other.example"),
                "$FJO_HOST",
            ),
            (
                ResolveOptions { repo: Some(&r), ..Default::default() },
                MapEnv::new().with("FORGEJO_HOST", "other.example"),
                "$FORGEJO_HOST",
            ),
        ] {
            let ctx = resolve(&git, &hosts, &env, opts).unwrap();
            assert_eq!(ctx.host.as_str(), "other.example", "{why} must outrank the remote");
        }
    }

    /// Bug this prevents: `FJO_HOST=B fjo run delete 7` in a checkout of `A/them/proj` deleting
    /// from the `them/proj` on B, a repository nobody named.
    #[test]
    fn a_checkout_of_another_instance_than_the_one_named_is_refused() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let at = |git: &FakeGit, host: &str| {
            let opts = ResolveOptions { host: Some(host), ..Default::default() };
            let env = MapEnv::new();
            let by_flag = resolve(git, &hosts, &env, opts);
            let env = MapEnv::new().with("FJO_HOST", host);
            let by_env = resolve(git, &hosts, &env, ResolveOptions::default());
            assert_eq!(by_flag.is_ok(), by_env.is_ok());
            by_flag
        };
        let on = |url: &str, pinned: Option<&str>| {
            let git = FakeGit::repo().with_remote("origin", url);
            match pinned {
                Some(value) => git.with_config(&resolved_key("origin"), value),
                None => git,
            }
        };
        let https = "https://code.example/them/proj.git";
        for (git, there) in [
            (on(https, None), "code.example"),
            (on(https, Some(RESOLVED_BASE)), "code.example"),
            (on(https, Some("p/q")), "code.example"),
            (on("git@code.example:them/proj.git", None), "code.example"),
            (on("git@code.example:them/proj.git", Some("p/q")), "code.example"),
            (on("https://github.com/them/proj.git", Some("p/q")), "github.com"),
        ] {
            let err = at(&git, "other.example").unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            let said = err.to_string();
            for part in ["origin", there, "other.example", "-R owner/name"] {
                assert!(said.contains(part), "{part}: {said}");
            }
        }

        // The instance the remote is on, and an SSH host that may be an alias of it.
        for (git, host, slug) in [
            (on(https, None), "https://code.example", "them/proj"),
            (on(https, Some("p/q")), "code.example", "p/q"),
            (on("git@work-forge:them/proj.git", Some("p/q")), "other.example", "p/q"),
        ] {
            let ctx = at(&git, host).unwrap();
            assert_eq!(ctx.slug.to_string(), slug);
            assert!(host.ends_with(ctx.host.as_str()), "{} for {host}", ctx.host.as_str());
        }
    }

    /// Bug this prevents: `--host B` refused in an ordinary checkout because of a remote that is
    /// not on B, or that B shares a hostname with, when a remote on B says what is meant.
    #[test]
    fn a_named_host_reads_only_the_remotes_that_are_on_it() {
        let hosts = hosts_with(&["code.example", "https://h.test:3000", "https://h.test:4000"]);
        let on = |remotes: &[(&str, &str)]| {
            remotes.iter().fold(FakeGit::repo(), |git, (name, url)| git.with_remote(name, url))
        };
        let (a, b) = ("https://code.example/them/proj.git", "https://h.test:4000/me/fork.git");
        let base = resolved_key("upstream");
        let mirrors = [("upstream", a), ("origin", b)];
        for (git, slug) in [
            (on(&[("origin", "git@h.test:me/fork.git")]), "me/fork"),
            (FakeGit::repo().with_split_remote("origin", a, b), "me/fork"),
            (on(&mirrors), "me/fork"),
            (on(&mirrors).with_config(&base, RESOLVED_BASE), "me/fork"),
            (on(&mirrors).with_config(&base, "p/q"), "me/fork"),
            (on(&mirrors).with_config(&base, "h.test:4000/p/q"), "p/q"),
            (on(&mirrors).with_config(&resolved_key("origin"), "p/q"), "p/q"),
            // Two that would tie are no tie when one is elsewhere.
            (on(&[("alpha", a), ("beta", b)]), "me/fork"),
        ] {
            let opts = ResolveOptions { host: Some("h.test:4000"), ..Default::default() };
            let ctx = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap();
            assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("h.test:4000", slug));
        }

        // Only when there is none is it refused, saying what to do.
        let opts = ResolveOptions { host: Some("h.test:3000"), ..Default::default() };
        let err = resolve(&on(&mirrors), &hosts, &MapEnv::new(), opts).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        for part in ["upstream is on code.example", "-R owner/name", "`fjo repo set-default`"] {
            assert!(err.to_string().contains(part), "{err}");
        }
        assert!(none_here(&err), "{err}");
        assert!(!none_here(&usage("git config remote.origin.fjo-resolved is \"x\"")));
    }

    /// Bug this prevents: `FORGEJO_HOST` naming the instance by its public address refused in the
    /// checkout a job made over the internal one.
    #[test]
    fn a_job_reads_its_own_checkout_under_either_address() {
        let hosts = hosts_with(&["https://git.example", "http://forgejo:3000"]);
        let job = JobCheckout {
            server: HostKey::parse("http://forgejo:3000").unwrap(),
            repo: RepoSlug::new("o", "r"),
        };
        let env = MapEnv::new().with("FORGEJO_HOST", "https://git.example");
        let resolve_in = |url: &str, job: Option<&JobCheckout>| {
            let git = FakeGit::repo().with_remote("origin", url);
            resolve(&git, &hosts, &env, ResolveOptions { job, ..Default::default() })
        };
        let ctx = resolve_in("http://forgejo:3000/o/r", Some(&job)).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("git.example", "o/r"));
        for (url, job) in
            [("http://forgejo:3000/o/r", None), ("http://forgejo:3000/o/other", Some(&job))]
        {
            assert_eq!(resolve_in(url, job).unwrap_err().exit_code(), 2, "{url} {job:?}");
        }
    }

    /// A remote this configuration knows nothing about must not become an error on a path that
    /// never asked about the remote: `fjo issue list -R a/b` inside a GitHub clone still works,
    /// and `active` is the right answer there.
    #[test]
    fn a_remote_on_an_unconfigured_host_falls_back_to_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://github.com/me/proj.git");

        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.host.as_str(), "other.example");
    }

    /// Outside a work tree there is no remote to read, so `active` stands.
    #[test]
    fn outside_a_work_tree_the_repo_flag_uses_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.host.as_str(), "other.example");
    }

    /// An SSH remote on an `~/.ssh/config` alias picks the host whose `ssh_host` names it, and
    /// the whole resolution agrees.
    #[test]
    fn host_from_remotes_uses_ssh_host() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:them/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None, "unnamed, no opinion");

        let other = HostKey::parse("other.example").unwrap();
        let cwd = std::path::Path::new("/");
        hosts.instance_set(&other, InstanceKey::SshHost, "work-forge", cwd).unwrap();
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), Some(other.clone()));
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!((ctx.host.key().clone(), ctx.slug.to_string()), (other, "them/proj".to_owned()));
    }

    /// Bug this prevents: a tie between two hosts passed over, so the command went to the next
    /// remote's instance or the active one. A remote that outranks it, or `--host`, is an answer.
    #[test]
    fn a_remote_two_hosts_go_by_stops_the_command() {
        let mut hosts = hosts_with(&["code.example", "other.example", "third.example"]);
        for name in ["code.example", "other.example"] {
            // As a file from before the setting was refused has it.
            hosts.get_mut(&HostKey::parse(name).unwrap()).unwrap().settings.ssh_host =
                Some("work-forge".parse().unwrap());
        }
        let tied = "git@work-forge:them/proj.git";
        let git = FakeGit::repo()
            .with_remote("origin", tied)
            .with_remote("zz", "https://third.example/x/y.git");
        let ask = |git: &FakeGit, opts: ResolveOptions<'_>| {
            resolve(git, &hosts, &MapEnv::new(), opts).map(|c| c.host.key().to_string())
        };
        for err in [
            ask(&git, ResolveOptions::default()).unwrap_err(),
            host_from_remotes(&hosts, &git).unwrap_err(),
        ] {
            let ErrorKind::RemoteOnSeveralHosts(tie) = err.kind() else { panic!("{err:?}") };
            assert_eq!(tie.hosts, ["code.example", "other.example"]);
            let settle: Vec<String> = tie.settle.iter().map(ToString::to_string).collect();
            assert_eq!(settle[1], "fjo config unset ssh_host --host other.example");
        }
        let named = ResolveOptions { host: Some("other.example"), ..Default::default() };
        assert_eq!(ask(&git, named).unwrap(), "other.example");
        let above = FakeGit::repo()
            .with_remote("origin", tied)
            .with_remote("upstream", "https://third.example/x/y.git");
        assert_eq!(ask(&above, ResolveOptions::default()).unwrap(), "third.example");
        assert_eq!(host_from_remotes(&hosts, &above).unwrap().unwrap().as_str(), "third.example");
    }

    /// Bug this prevents: `-R them/other` in a checkout with two remotes of one rank, each on its
    /// own instance, looked up on the instance of the one whose name comes first. Two on one
    /// instance leave no doubt about it.
    #[test]
    fn remotes_of_one_rank_on_two_hosts_stop_a_repository_without_a_host() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let git = |second: &str, name: &str| {
            FakeGit::repo()
                .with_remote("aa", "https://other.example/me/proj.git")
                .with_remote(name, &format!("https://{second}/them/proj.git"))
        };
        let ask = |git: &FakeGit, repo: &str| {
            let repo: RepoRef = repo.parse().unwrap();
            let opts = ResolveOptions { repo: Some(&repo), ..Default::default() };
            resolve(git, &hosts, &MapEnv::new(), opts).map(|c| c.host.key().to_string())
        };
        let two = git("code.example", "bb");
        let e = ask(&two, "them/other").unwrap_err();
        let Some(Tie::Remotes { candidates: all, .. }) = e.kind().tie() else { panic!("{e:?}") };
        let hosts_named: Vec<&str> = all.iter().map(|c| c.host.as_str()).collect();
        assert_eq!(hosts_named, ["other.example", "code.example"]);
        assert_eq!(ask(&two, "code.example/them/other").unwrap(), "code.example");
        assert_eq!(ask(&git("code.example", "origin"), "them/other").unwrap(), "code.example");
        assert_eq!(ask(&git("other.example", "bb"), "them/other").unwrap(), "other.example");
    }

    /// With one host configured, an SSH remote nobody named is most likely an alias for it, and
    /// the error says which host to name it on. An HTTPS remote is not.
    #[test]
    fn an_unknown_ssh_host_with_one_configured_host_names_it() {
        let hosts = hosts_with(&["code.example"]);
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:them/proj.git");
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RemoteHostUnknown { host, ssh_alias_for, .. } => {
                assert_eq!(host, "work-forge");
                assert_eq!(ssh_alias_for.as_deref(), Some("code.example"));
            }
            other => panic!("wrong kind: {other:?}"),
        }
        let two = hosts_with(&["code.example", "other.example"]);
        let err = resolve(&git, &two, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(
            matches!(&*err.kind, ErrorKind::RemoteHostUnknown { ssh_alias_for: None, .. }),
            "{err:?}"
        );
    }

    /// `host_from_remotes` must read the tree the same way [`resolve_repo`] does, or the host
    /// and the repository could still be decided by two different remotes. `upstream` outranks
    /// `origin` in both.
    #[test]
    fn host_from_remotes_walks_the_same_order_as_repo_resolution() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "https://other.example/me/fork.git")
            .with_remote("upstream", "https://code.example/them/proj.git");

        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("code.example".to_owned())
        );
        // …and the full resolution agrees, which is the property that matters.
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "code.example");
    }

    /// `fjo repo set-default` is the documented override, so it has to move the host too.
    #[test]
    fn host_from_remotes_honours_fjo_resolved() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        // `base` points at the remote whose URL is authoritative, beating `upstream`'s score.
        let git = FakeGit::repo()
            .with_remote("origin", "https://other.example/me/fork.git")
            .with_remote("upstream", "https://code.example/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("other.example".to_owned())
        );

        // An explicit `host/owner/name` names the host outright.
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "code.example/them/proj");
        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("code.example".to_owned())
        );
    }

    /// No remotes, no work tree, and an unparseable remote all mean "no opinion" — never an
    /// error, because every caller has a fallback and a hard failure here would break
    /// commands that need no repository at all.
    #[test]
    fn host_from_remotes_has_no_opinion_rather_than_an_error() {
        let hosts = hosts_with(&["code.example"]);
        assert_eq!(host_from_remotes(&hosts, &FakeGit::not_a_repo()).unwrap(), None);
        assert_eq!(host_from_remotes(&hosts, &FakeGit::repo()).unwrap(), None);
        let git = FakeGit::repo().with_remote("backup", "/srv/mirrors/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None);
        let git = FakeGit::repo().with_remote("origin", "https://github.com/me/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None);
    }

    /// Bug this prevents: a host inside `-R`, `$FJO_REPO` or `fjo repo set-default`'s value read
    /// into its normal spelling before it was looked up, so it selected whichever of two names
    /// saved for one instance was spelled that way, where the same host typed in `--host` is
    /// refused naming both. Each is looked up as typed: exactly a saved name selects that entry,
    /// any other spelling of a host saved twice is refused.
    #[test]
    fn a_host_inside_a_repository_is_looked_up_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let mut text = String::new();
        for n in ["bücher.example", "xn--bcher-kva.example"] {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        std::fs::write(&path, text).unwrap();
        let hosts = Hosts::load_at(&path).unwrap();
        let none = MapEnv::new();
        let outside = FakeGit::not_a_repo();
        let refused = |r: Result<RepoContext>, what: &str| {
            let e = r.expect_err(what).to_string();
            assert!(e.contains("hosts.toml has both"), "{what}: {e}");
        };

        let r: RepoRef = "BÜCHER.example/them/proj".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
        refused(resolve(&outside, &hosts, &none, opts), "-R");
        let env = MapEnv::new().with("FJO_REPO", "https://BÜCHER.example/them/proj");
        refused(resolve(&outside, &hosts, &env, ResolveOptions::default()), "$FJO_REPO");
        let git = FakeGit::repo()
            .with_remote("origin", "https://elsewhere.example/me/proj.git")
            .with_config(&resolved_key("origin"), "BÜCHER.example/them/proj");
        refused(resolve(&git, &hosts, &none, ResolveOptions::default()), "fjo-resolved");

        for name in ["bücher.example", "xn--bcher-kva.example"] {
            let r: RepoRef = format!("{name}/them/proj").parse().unwrap();
            let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
            let ctx = resolve(&outside, &hosts, &none, opts).expect(name);
            assert_eq!(ctx.host.as_str(), name);
            let env = MapEnv::new().with("FJO_REPO", &format!("https://{name}/them/proj"));
            let ctx = resolve(&outside, &hosts, &env, ResolveOptions::default()).expect(name);
            assert_eq!(ctx.host.as_str(), name);
        }
    }

    /// Bug this prevents: `-R host/o/r` with `--host` (or `$FORGEJO_HOST`) naming the same
    /// instance under its other saved name looking the host up as `-R` spelled it, so the
    /// repository was resolved on the entry `-R` named while the client was built for the one
    /// `--host` named, each with its own credentials. The two agree on the instance, and the
    /// entry is the one `--host` names, as the runtime that builds the client reads it.
    #[test]
    fn with_both_the_host_flag_spells_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let mut text = String::new();
        for n in ["bücher.example", "xn--bcher-kva.example"] {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        std::fs::write(&path, text).unwrap();
        let hosts = Hosts::load_at(&path).unwrap();
        let outside = FakeGit::not_a_repo();
        let r: RepoRef = "xn--bcher-kva.example/them/proj".parse().unwrap();
        let opts =
            ResolveOptions { repo: Some(&r), host: Some("bücher.example"), ..Default::default() };
        let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "bücher.example");
        let env = MapEnv::new().with("FORGEJO_HOST", "bücher.example");
        let opts = ResolveOptions { repo: Some(&r), ..Default::default() };
        let ctx = resolve(&outside, &hosts, &env, opts).unwrap();
        assert_eq!(ctx.host.as_str(), "bücher.example");
    }
}
