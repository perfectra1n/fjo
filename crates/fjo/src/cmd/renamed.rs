//! What renaming an account or an organization leaves behind: shared by `admin user rename` and
//! `org rename`, which Forgejo does with one function.
//!
//! The old name is kept as a redirect, for as long as nobody takes it (and no longer than the
//! instance's `MAX_USER_REDIRECTS` allows). The web and the API follow it for whoever may see the
//! owner (`services/redirect/user.go`). Git often cannot: over SSH Forgejo looks the owner up by
//! its name alone (`routers/private/serv.go`), and over HTTP git asks as nobody first, so the name
//! of an owner that is not public is not found and git never sends its credentials. So every
//! remote is to be changed. A name that differs only in case needs none of this.

use forgejo_client::{Api, query};
use forgejo_core::config::Instance;
use forgejo_core::context::{GitCtx, Remote, RemoteOn, Way, remote_url};
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::{Paging, redact};
use forgejo_core::types::{RepoRef, RepoSlug};

use crate::cmd::repo::set_default;
use crate::cmd::support::{self, Reach, steps};
use crate::runtime::Runtime;

/// "its 3 repositories", for the question. `name` is a user or an organization.
pub async fn repository_count(api: &Api, name: &str) -> Result<String> {
    let q = query::UserListReposQuery::default();
    let paging = Paging { limit: Some(1), per_page: Some(1) };
    let (first, info) = match api.user().list_repos_page(name, &q, paging).await {
        Ok(page) => page,
        // A token may be allowed to rename and not to read repositories.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            return Ok("its repositories".to_owned());
        }
        Err(e) => return Err(e),
    };
    Ok(match info.total_count {
        Some(1) => "its 1 repository".to_owned(),
        Some(n) => format!("its {n} repositories"),
        None if first.is_empty() => "its 0 repositories".to_owned(),
        None => "its repositories".to_owned(),
    })
}

/// The report of a rename that went through: what still leads from the old name to the new one.
pub fn done(old: &str, new: &str) -> String {
    if same(old, new) {
        return format!("renamed {old} to {new}");
    }
    format!(
        "renamed {old} to {new}. The web and the API lead from {old} to it until somebody else \
         takes that name, but git may not: change every remote that names {old}"
    )
}

/// `e` from renaming an organization, with what Forgejo's `500` without a reason may mean: every
/// refusal it has a word for is a `422`. An administrator is told the reason, and may take a name
/// that is kept, so `admin user rename` has no use for this.
pub fn refused(e: Error, new: &str) -> Error {
    if !support::gave_no_reason(&e) {
        return e;
    }
    e.with_hint(format!(
        "Forgejo does not say why; it answers like this when {new} was somebody else's name until \
         recently and the instance keeps it for them a while (USERNAME_COOLDOWN_PERIOD)"
    ))
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Say what in this checkout still names `old`: the addresses of its remotes, and the repository
/// saved with `repo set-default`. The rename is done, so nothing here fails it.
pub fn warn_of_old_name(rt: &Runtime, old: &str, new: &str, reach: Reach<'_>) {
    if same(old, new) || !matches!(rt.git().git_dir(), Ok(Some(_))) {
        return;
    }
    match left_behind(rt, old, new, reach) {
        Ok(lines) => lines.iter().for_each(|line| support::warn(line)),
        Err(e) => support::warn(&format!("could not look for {old} in this checkout: {e}")),
    }
}

fn left_behind(rt: &Runtime, old: &str, new: &str, reach: Reach<'_>) -> Result<Vec<String>> {
    let mut lines = remotes_left(rt.host(), rt.git(), old, new)?;
    for (_, value) in set_default::saved(rt.git())? {
        if let Some(name) = default_of(rt, &value, old) {
            let now = RepoSlug::new(new, &name);
            let line = format!(
                "the default repository saved in this checkout is still {old}/{name}; `{}` \
                 changes it",
                reach.command("repo set-default").operand(&now.to_string())
            );
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
    }
    Ok(lines)
}

/// The name of the repository of `old` on this instance that a saved default is, if it is one.
fn default_of(rt: &Runtime, value: &str, old: &str) -> Option<String> {
    let saved: RepoRef = value.parse().ok()?;
    let here = match &saved.host {
        None => rt.is_the_checkouts_host(),
        Some(_) => {
            matches!(rt.known_hosts().resolve_repo(&saved), Ok(Some(key)) if key == *rt.host().key())
        }
    };
    (here && same(&saved.slug.owner, old)).then(|| saved.slug.name.clone())
}

/// What to do about each address of a remote that names a repository of `old`.
///
/// The addresses are the configured ones, which `git remote set-url` changes. `git remote -v` has
/// them after `insteadOf`, which is how it is known where they are, and lists what git pushes to
/// without saying whether that is a `pushurl` or a `url`.
fn remotes_left(host: &Instance, git: &dyn GitCtx, old: &str, new: &str) -> Result<Vec<String>> {
    let urls = git.config_get_regexp(r"^remote\..*\.url$")?;
    let push_urls = git.config_get_regexp(r"^remote\..*\.pushurl$")?;
    let mut lines = Vec::new();
    for remote in git.remotes()? {
        let of = |all: &[(String, String)], key: &str| -> Vec<String> {
            let key = format!("remote.{}.{key}", remote.name);
            all.iter().filter(|(k, _)| *k == key).map(|(_, url)| url.clone()).collect()
        };
        let (urls, push_urls) = (of(&urls, "url"), of(&push_urls, "pushurl"));
        // Where each is: git fetches from the first `url`, and pushes to every one without a
        // `pushurl`.
        let on = |url: &str, i: usize, push: bool| {
            let pushes = push || push_urls.is_empty();
            let fetched = remote.fetch.as_deref().filter(|_| i == 0 && !push);
            let pushed = remote.push.get(i).map(String::as_str).filter(|_| pushes);
            let seen: Vec<&str> = fetched.into_iter().chain(pushed).collect();
            let seen = if seen.is_empty() { vec![url] } else { seen };
            seen.into_iter().find_map(|url| named(host, &remote, url, old))
        };
        for (values, push) in [(&urls, false), (&push_urls, true)] {
            for (i, url) in values.iter().enumerate() {
                if let Some(at) = on(url, i, push) {
                    let change = change(&remote.name, url, values.len() > 1, push, old, new);
                    let line = said(&remote.name, &at, &change, host, old);
                    if !lines.contains(&line) {
                        lines.push(line);
                    }
                }
            }
        }
    }
    Ok(lines)
}

/// Where an address that names a repository of `old` is.
#[derive(Debug, PartialEq, Eq)]
enum At {
    Here,
    /// An SSH host whose name may be this instance's: an alias, or one of its domain.
    Perhaps,
    /// An SSH host with a name that has nothing of this instance's.
    Elsewhere(String),
}

fn named(host: &Instance, remote: &Remote, url: &str, old: &str) -> Option<At> {
    let known = [Way::Fetch, Way::Push].into_iter().flat_map(|w| host.remote_on_for(remote, w));
    let on = known
        .into_iter()
        .find(|(seen, _)| *seen == url)
        .map_or_else(|| host.url_on(url), |(_, on)| on);
    let (at, slug) = match on {
        RemoteOn::This(slug) => (At::Here, slug?),
        RemoteOn::Unsaid(slug) => {
            let there = remote_url::parse(url)?.host;
            let at =
                if may_be(&there, host.key().host()) { At::Perhaps } else { At::Elsewhere(there) };
            (at, slug?)
        }
        RemoteOn::Another(_) => return None,
    };
    same(&slug.owner, old).then_some(at)
}

/// Whether an SSH host may be the instance at `host`: a name without a dot is an alias from
/// `~/.ssh/config`, and an instance that serves SSH under another name has it in its own domain,
/// as `ssh.example.org` for `git.example.org`.
fn may_be(ssh: &str, host: &str) -> bool {
    let within =
        |name: &str, of: &str| name.strip_suffix(of).is_some_and(|rest| rest.ends_with('.'));
    let domain = |name: &str| {
        let (_, domain) = name.split_once('.')?;
        domain.contains('.').then(|| domain.to_owned())
    };
    let numbers = |name: &str| name.parse::<std::net::Ipv4Addr>().is_ok();
    if numbers(ssh) || numbers(host) {
        return ssh == host;
    }
    !ssh.contains('.')
        || within(ssh, host)
        || within(host, ssh)
        || domain(ssh).is_some_and(|its| domain(host) == Some(its))
}

/// What changes `url` to the new name.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Command(String),
    /// With a password in it, or a form that hides the owner: for the user to retype.
    ByHand(String),
}

fn change(remote: &str, url: &str, several: bool, push: bool, old: &str, new: &str) -> Change {
    let set = |words: &[&str]| {
        let mut all = vec!["remote", "set-url"];
        all.extend(push.then_some("--push"));
        all.push(remote);
        all.extend(words);
        steps::git(None, &all).to_string()
    };
    let shown = redact::url_or_urls_in(url) == url;
    // Of several, git changes the one its last argument matches, a regular expression.
    match moved(url, old, new).filter(|_| shown) {
        Some(to) if several => Change::Command(set(&[&to, &format!("^{}$", literally(url))])),
        Some(to) => Change::Command(set(&[&to])),
        None if several => Change::ByHand(set(&["NEW-URL", "OLD-URL"])),
        None => Change::ByHand(set(&["NEW-URL"])),
    }
}

fn said(remote: &str, at: &At, change: &Change, host: &Instance, old: &str) -> String {
    let here = host.key();
    let change = match (at, change) {
        (At::Elsewhere(there), _) => {
            return format!(
                "remote {remote} names {old} too, at {there}; if that is {here} by another name, \
                 change it there as well"
            );
        }
        (_, Change::Command(command)) => format!("`{command}` changes it"),
        (_, Change::ByHand(command)) => format!("change the owner in its address with `{command}`"),
    };
    match at {
        At::Here => format!("remote {remote} still names {old}; {change}"),
        _ => format!("remote {remote} names {old} too, if it is on {here}; {change}"),
    }
}

/// `text` as an extended regular expression that matches it alone.
fn literally(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if r".[](){}*+?^$|\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `url` with `new` for `old` as the owner: the last but one part of its path.
fn moved(url: &str, old: &str, new: &str) -> Option<String> {
    let (before, name) = url.rsplit_once('/')?;
    let at = before.rfind(['/', ':']).map_or(0, |at| at + 1);
    let (host, owner) = (before.get(..at)?, before.get(at..)?);
    same(owner, old).then(|| format!("{host}{new}/{name}"))
}

#[cfg(test)]
mod tests;
