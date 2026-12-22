//! What renaming an account or an organization leaves behind: shared by `admin user rename` and
//! `org rename`, which Forgejo does with one function.
//!
//! The old name is kept as a redirect, for as long as nobody takes it (and no longer than the
//! instance's `MAX_USER_REDIRECTS` allows). The web, the API and git over HTTP follow it; git over
//! SSH does not (`routers/private/serv.go` looks the owner up by its name alone), and neither does
//! git told to follow no redirect. A name that differs only in case needs none.

use forgejo_client::{Api, query};
use forgejo_core::config::Instance;
use forgejo_core::context::{Remote, RemoteOn, Way};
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
    let (first, info) = api.user().list_repos_page(name, &q, paging).await?;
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
        "renamed {old} to {new}; {old} leads to it until somebody else takes that name, except \
         for git over SSH"
    )
}

/// `e`, with what Forgejo's bare `500` to a rename may mean: every refusal it has a word for is a
/// `422`.
pub fn refused(e: Error, new: &str) -> Error {
    if !matches!(e.kind(), ErrorKind::ServerError { status: 500, .. }) {
        return e;
    }
    e.with_hint(format!(
        "nothing was renamed. Forgejo answers like this, too, when {new} was somebody else's name \
         until recently and the instance keeps it for them a while (USERNAME_COOLDOWN_PERIOD)"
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
    let remotes = rt.git().remotes()?;
    let mut lines: Vec<String> =
        remotes.iter().flat_map(|remote| addresses(rt.host(), remote, old, new)).collect();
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

/// What to do about each address of `remote` that names a repository of `old`.
fn addresses(host: &Instance, remote: &Remote, old: &str, new: &str) -> Vec<String> {
    let fetch = remote.fetch.as_deref();
    let ways =
        [(Way::Fetch, &["remote", "set-url"][..]), (Way::Push, &["remote", "set-url", "--push"])];
    let mut lines = Vec::new();
    for (way, words) in ways {
        let urls = host.remote_on_for(remote, way);
        let several = urls.len() > 1;
        for (url, on) in urls {
            let (certain, slug) = match on {
                RemoteOn::This(Some(slug)) => (true, slug),
                RemoteOn::Unsaid(Some(slug)) => (false, slug),
                RemoteOn::This(None) | RemoteOn::Unsaid(None) | RemoteOn::Another(_) => continue,
            };
            // `set-url` without `--push` changes where git pushes as well, when that is the same.
            if !same(&slug.owner, old) || (way == Way::Push && fetch == Some(url)) {
                continue;
            }
            let name = &remote.name;
            let whose = match certain {
                true => format!("remote {name} still names {old}"),
                false => format!("remote {name} names {old} too, if it is on {}", host.key()),
            };
            let change = match moved(url, old, new)
                .filter(|_| !several && redact::url_or_urls_in(url) == url)
            {
                Some(to) => {
                    let to = [words, &[name, &to]].concat();
                    format!("`{}` changes it", steps::git(None, &to))
                }
                // An address with a password in it, or one of several, is the user's to retype.
                None => format!(
                    "change {old} to {new} in its address with `{}`",
                    steps::git(None, &[words, &[name, "URL"]].concat())
                ),
            };
            lines.push(format!("{whose}; {change}"));
        }
    }
    lines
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
