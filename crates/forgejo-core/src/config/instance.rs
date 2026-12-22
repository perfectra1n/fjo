//! The instance a command talks to, and what else fjo knows, to tell whether something a command
//! line names is on it.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use super::hosts::{Address, split_segments};
use super::{HostEntry, HostKey, Hosts, SshHost, longest_subpath_prefix};
use crate::context::JobCheckout;
use crate::context::remote_url::RemoteTarget;
use crate::dry_run::shell_word;
use crate::error::{Result, usage};
use crate::types::{RepoRef, RepoSlug};

/// The instance a command talks to: its [`HostKey`], which it dereferences to, with where every
/// host fjo knows is.
///
/// A key alone cannot say whether a URL is on it. `https://h/o/r` is not on an `h` that fjo
/// reaches over `http`, and `https://h/f1/r` is not on `h` when another instance is at `h/f1`. One
/// client speaks to one instance, so anything that names a host goes through
/// [`Instance::slug_of`] before its `owner/name` is used.
#[derive(Clone)]
pub struct Instance {
    key: HostKey,
    known: Arc<[Known]>,
    job: Option<Arc<JobCheckout>>,
}

/// A host fjo knows: what it is called, where it is, and what SSH remotes call it.
struct Known {
    name: HostKey,
    at: Address,
    ssh_host: Option<SshHost>,
}

impl Known {
    fn of(host: &HostEntry) -> Self {
        Self {
            name: host.name.clone(),
            at: host.address(),
            ssh_host: host.settings.ssh_host.clone(),
        }
    }
}

impl Instance {
    /// `key` among `hosts`.
    pub fn new(key: HostKey, hosts: &Hosts) -> Self {
        let known = hosts.hosts().iter().map(Known::of).collect();
        Self { key, known, job: None }
    }

    /// This instance, for a command in a Forgejo Actions job that checked out `job`.
    pub fn in_job(self, job: Option<JobCheckout>) -> Self {
        Self { job: job.map(Arc::new), ..self }
    }

    /// The one host at `url`, with no other known.
    pub fn alone(url: &str) -> Result<Self> {
        let host = HostEntry::from_input(url)?;
        Ok(Self { key: host.name.clone(), known: Arc::new([Known::of(&host)]), job: None })
    }

    pub fn key(&self) -> &HostKey {
        &self.key
    }

    pub(crate) fn job(&self) -> Option<&JobCheckout> {
        self.job.as_deref()
    }

    /// Every host fjo knows, as a remote's URL is held against it.
    pub(crate) fn known_targets(&self) -> Vec<RemoteTarget<'_>> {
        self.known
            .iter()
            .map(|on| RemoteTarget { key: &on.name, ssh_host: on.ssh_host.as_ref() })
            .collect()
    }

    /// The name this instance goes by in SSH remotes, when its `ssh_host` gives it one.
    pub fn ssh_host(&self) -> Option<&SshHost> {
        self.known.iter().find(|on| on.name == self.key).and_then(|on| on.ssh_host.as_ref())
    }

    /// Whether `on`, a host fjo knows, is this instance: itself, or saved under a second name.
    pub(crate) fn is_same(&self, on: &HostKey) -> bool {
        on == &self.key || self.at(on).is_some_and(|on| self.is_at(on))
    }

    /// The `owner/name` of `repo`, which has to be on this instance if it names a host: the same
    /// path on another is another repository. `typed` is the value it was read from, for the
    /// message.
    pub fn slug_of(&self, typed: &str, repo: &RepoRef) -> Result<RepoSlug> {
        match &repo.host {
            Some(named) if !self.holds(repo) => Err(usage(format!(
                "{typed} names host {named}, but this command is talking to {}; add --host {}",
                self.key,
                shell_word(&named.to_string())
            ))),
            _ => Ok(repo.slug.clone()),
        }
    }

    fn holds(&self, repo: &RepoRef) -> bool {
        let Some(named) = &repo.host else { return true };
        let mut segments = split_segments(named.key().subpath());
        segments.extend([repo.slug.owner.as_str(), repo.slug.name.as_str()]);
        let there = self.known.iter().filter(|on| named.reaches(&on.at));
        let there = there.map(|on| (&on.name, on.name.read_subpath()));
        longest_subpath_prefix(there, &segments)
            .is_some_and(|(on, skip)| segments.len() == skip + 2 && self.is_same(on))
    }

    fn at(&self, key: &HostKey) -> Option<&Address> {
        self.known.iter().find(|on| on.name == *key).map(|on| &on.at)
    }

    fn is_at(&self, other: &Address) -> bool {
        self.at(&self.key).is_some_and(|at| at.is(other))
    }
}

impl Deref for Instance {
    type Target = HostKey;

    fn deref(&self) -> &HostKey {
        &self.key
    }
}

impl PartialEq for Instance {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for Instance {}

impl fmt::Debug for Instance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.key.fmt(f)
    }
}

impl fmt::Display for Instance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.key, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a URL of one instance read as the same `owner/name` of another, which
    /// shares its address and differs in the scheme or in how much of the path is its prefix.
    #[test]
    fn a_repository_is_on_this_instance_only_when_no_other_is_nearer() {
        let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        for url in ["https://h", "https://h/f1", "http://plain"] {
            hosts.add_host(url).unwrap();
        }
        let on = |key: &str, typed: &str| {
            let instance = Instance::new(HostKey::parse(key).unwrap(), &hosts);
            instance.slug_of(typed, &typed.parse().unwrap()).map(|slug| slug.to_string())
        };
        for (key, typed) in [
            ("h", "f1/r"),
            ("h", "h/o/r"),
            ("h", "https://H:443/o/r"),
            ("h/f1", "https://h/f1/o/r"),
            ("http://plain", "plain/o/r"),
            ("http://plain", "http://plain/o/r"),
        ] {
            assert!(on(key, typed).is_ok(), "{typed} on {key}");
        }
        for (key, typed) in [
            ("h", "https://h/f1/r"),
            ("h", "https://h/f1/o/r"),
            ("h/f1", "https://h/o/r"),
            ("h", "http://h/o/r"),
            ("h", "h:3000/o/r"),
            ("h", "https://elsewhere/o/r"),
            ("http://plain", "https://plain/o/r"),
        ] {
            let e = on(key, typed).expect_err(typed);
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains(&format!("{typed} names host")), "{typed}: {e}");
        }
    }
}
