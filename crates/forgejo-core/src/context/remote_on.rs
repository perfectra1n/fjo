//! Whether a git remote is on the instance a command is about, and which repository it is there.

use super::git::Remote;
use super::remote_url::{self, RemoteTarget, RemoteUrl, Resolution};
use crate::config::{HostKey, HostPart, Instance, hosts};
use crate::types::RepoSlug;

/// Where a remote is, as far as its URLs say, against one [`Instance`].
///
/// Choosing the repository, trusting the branch checked out, saving a default and refusing a
/// checkout of another instance all ask [`Instance::remote_on`], so they cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteOn {
    /// That instance, where it is this repository; `None` when its path names none.
    This(Option<RepoSlug>),
    /// They do not say. The host of an SSH remote may be an alias in `~/.ssh/config`, or the
    /// separate name an instance serves SSH under, and its path never has the instance's prefix.
    /// With the repository its path names.
    Unsaid(Option<RepoSlug>),
    /// Another one, called this: a saved one, or any that an `http(s)` URL gives a different
    /// address.
    Another(String),
}

impl RemoteOn {
    /// Whether the remote is `slug` on the instance, or may be: an SSH remote of a host that is
    /// not known counts when its path is that repository's.
    pub fn is(&self, slug: &RepoSlug) -> bool {
        match self {
            Self::This(Some(there)) | Self::Unsaid(Some(there)) => there.same_repo(slug),
            Self::This(None) | Self::Unsaid(None) | Self::Another(_) => false,
        }
    }

    /// How much this says, least first: of a remote's several URLs the one that says most counts.
    fn rank(&self) -> u8 {
        match self {
            Self::This(Some(_)) => 0,
            Self::This(None) => 1,
            Self::Unsaid(Some(_)) => 2,
            Self::Another(_) => 3,
            Self::Unsaid(None) => 4,
        }
    }
}

/// What git uses a remote for. In a triangular workflow it is two repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Fetch,
    Push,
}

/// What a Forgejo Actions job checked out: its own repository, by the address the runner uses.
///
/// That may be an internal one, `http://forgejo:3000`, of an instance the workflow names by its
/// public address. So a remote that is this one is on the instance the user named, whichever
/// name that is. This is about the repository only; which instance the job's token may go to is
/// decided elsewhere, and by the name alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobCheckout {
    pub server: HostKey,
    pub repo: RepoSlug,
}

impl JobCheckout {
    fn is_at(&self, url: &str) -> bool {
        matches!(
            remote_url::resolve(url, &[RemoteTarget { key: &self.server, ssh_host: None }]),
            Resolution::Matched { slug, .. } if slug.same_repo(&self.repo)
        )
    }
}

impl Instance {
    /// Where `remote` is. It is on this instance when any of its URLs is.
    pub fn remote_on(&self, remote: &Remote) -> RemoteOn {
        let each = remote.urls().map(|url| self.url_on(url));
        each.min_by_key(RemoteOn::rank).unwrap_or(RemoteOn::Unsaid(None))
    }

    /// [`Instance::remote_on`] for what git uses the remote for, each URL with where it is: the
    /// URLs for that decide, as they do for git, which fetches from one and pushes to them all. The
    /// others count where one does not say which repository it is, such as the path of a local
    /// mirror or the alias of an SSH host.
    pub fn remote_on_for<'r>(&self, remote: &'r Remote, way: Way) -> Vec<(&'r str, RemoteOn)> {
        let fetch = remote.fetch.as_deref();
        let push = || remote.push.iter().map(String::as_str);
        let urls: Vec<&str> = match way {
            Way::Fetch => fetch.or_else(|| push().next()).into_iter().collect(),
            Way::Push if remote.push.is_empty() => fetch.into_iter().collect(),
            Way::Push => push().collect(),
        };
        // One of several that says nothing is not where the others are.
        let alone = urls.len() == 1;
        let on = |url: &str| match (self.url_on(url), self.remote_on(remote)) {
            (RemoteOn::Unsaid(None), any) if alone => any,
            (RemoteOn::Unsaid(Some(path)), RemoteOn::This(Some(there)))
                if path.same_repo(&there) =>
            {
                RemoteOn::This(Some(there))
            }
            (on, _) => on,
        };
        urls.into_iter().map(|url| (url, on(url))).collect()
    }

    /// [`Instance::remote_on`] for one URL of a remote, whose others may be elsewhere.
    pub fn url_on(&self, url: &str) -> RemoteOn {
        let Some(parsed) = remote_url::parse(url) else { return RemoteOn::Unsaid(None) };
        if parsed.is_http() { self.http_url_on(url) } else { self.ssh_url_on(url, &parsed) }
    }

    /// An HTTP(S) URL has the instance's own address, the longest saved one it starts with.
    fn http_url_on(&self, url: &str) -> RemoteOn {
        if let Some(job) = self.job().filter(|job| job.is_at(url)) {
            return RemoteOn::This(Some(job.repo.clone()));
        }
        let known = self.known_targets();
        let on = |host: &HostKey, slug: Option<RepoSlug>| {
            if self.is_same(host) {
                RemoteOn::This(slug)
            } else {
                RemoteOn::Another(host.to_string())
            }
        };
        match remote_url::resolve(url, &known) {
            Resolution::Matched { host, slug } => on(host, Some(slug)),
            Resolution::NotARepoPath { host, .. } => on(host, None),
            Resolution::UnknownHost { url } => RemoteOn::Another(url.authority()),
            // Of an SSH URL alone.
            Resolution::Ambiguous { .. } | Resolution::Unparseable => RemoteOn::Unsaid(None),
        }
    }

    /// An SSH URL has the hostname at most, which several instances may share, so this one is
    /// asked first. One whose `ssh_host` is that name is it, whoever else has the hostname.
    fn ssh_url_on(&self, url: &str, parsed: &RemoteUrl) -> RemoteOn {
        let known = self.known_targets();
        let unsaid = || RemoteOn::Unsaid(parsed.path.parse().ok());
        let on_hostname = |t: &&RemoteTarget<'_>| t.key.same_host(&parsed.host, HostPart::Hostname);
        // Of two that go by the name, the one asked about was named by the user.
        let named = remote_url::called(parsed, &known);
        let this = RemoteTarget { key: self.key(), ssh_host: self.ssh_host() };
        let this_called = named.iter().any(|t| self.is_same(t.key));
        if this_called || on_hostname(&&this) {
            // Forgejo leaves an instance's path prefix out of its SSH URLs, so a path without it
            // may be about another instance on the hostname, if there is one.
            let whole = hosts::split_segments(&self.key().read_subpath()).len() + 2;
            let says = this_called
                || hosts::split_segments(&parsed.path).len() == whole
                || known.iter().filter(on_hostname).count() <= 1;
            return match (remote_url::resolve(url, &[this]), named.first()) {
                (Resolution::Matched { slug, .. }, _) if says => RemoteOn::This(Some(slug)),
                (_, Some(other)) if !this_called => RemoteOn::Another(other.key.to_string()),
                _ => unsaid(),
            };
        }
        match remote_url::resolve(url, &known) {
            Resolution::Matched { host, .. } | Resolution::NotARepoPath { host, .. } => {
                RemoteOn::Another(host.to_string())
            }
            Resolution::Ambiguous { hosts, .. } => {
                let hosts: Vec<&str> = hosts.iter().map(|h| h.as_str()).collect();
                RemoteOn::Another(hosts.join(" or "))
            }
            Resolution::UnknownHost { .. } => unsaid(),
            Resolution::Unparseable => RemoteOn::Unsaid(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Hosts, InstanceKey};

    /// `asked` among `saved` (space-separated).
    fn instance(saved: &str, asked: &str) -> Instance {
        let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        for host in saved.split(' ') {
            hosts.add_host(host).unwrap();
        }
        Instance::new(hosts.lookup(asked).unwrap(), &hosts)
    }

    fn slug(s: &str) -> RepoSlug {
        s.parse().unwrap()
    }

    /// Bug this prevents: the repository, the branch, the saved default and the refusal of
    /// another instance's checkout each reading the remotes in a way of its own, so that an
    /// ordinary checkout works for one command and is refused by the next.
    #[test]
    fn where_a_remote_is() {
        let this = |s: &str| RemoteOn::This(Some(slug(s)));
        let unsaid = |s: &str| RemoteOn::Unsaid(Some(slug(s)));
        let another = |s: &str| RemoteOn::Another(s.to_owned());
        let two = "https://h.test:3000 https://h.test:4000";
        let prefixes = "https://h.test/f1 https://h.test/f2";
        for (saved, asked, url, expected) in [
            // HTTP, whose address is the instance's: the scheme does not count, the port does.
            ("a.test b.test", "a.test", "https://a.test/o/r.git", this("o/r")),
            ("a.test b.test", "b.test", "https://a.test/o/r.git", another("a.test")),
            ("a.test", "a.test", "http://a.test/o/r", this("o/r")),
            ("a.test", "a.test", "https://a.test:443/o/r", this("o/r")),
            ("a.test", "a.test", "https://a.test:8443/o/r", another("a.test:8443")),
            ("a.test", "a.test", "https://github.com/o/r.git", another("github.com")),
            ("a.test", "a.test", "https://a.test/o", RemoteOn::This(None)),
            // SSH: the instance's hostname, a saved one's, an alias or a separate SSH host.
            ("a.test b.test", "a.test", "git@a.test:o/r.git", this("o/r")),
            ("a.test b.test", "a.test", "ssh://git@a.test:2222/o/r.git", this("o/r")),
            ("a.test b.test", "b.test", "git@a.test:o/r.git", another("a.test")),
            ("a.test", "a.test", "git@work-forge:o/r.git", unsaid("o/r")),
            ("a.test", "a.test", "ssh://git@ssh.a.test:22/o/r.git", unsaid("o/r")),
            // Two instances on one hostname, which SSH does not tell apart.
            (two, "h.test:3000", "git@h.test:o/r.git", this("o/r")),
            (two, "h.test:4000", "git@h.test:o/r.git", this("o/r")),
            (two, "h.test:4000", "https://h.test:3000/o/r.git", another("h.test:3000")),
            // An instance under a prefix, which its SSH URLs do not have.
            (prefixes, "h.test/f1", "https://h.test/f1/o/r.git", this("o/r")),
            (prefixes, "h.test/f2", "https://h.test/f1/o/r.git", another("h.test/f1")),
            (prefixes, "h.test/f2", "git@h.test:o/r.git", unsaid("o/r")),
            // The only one there is the one meant, whatever the path begins with.
            ("https://h.test/f1", "h.test/f1", "git@h.test:o/r.git", this("o/r")),
            ("https://h.test/f1", "h.test/f1", "git@h.test:f1/r.git", this("f1/r")),
            (prefixes, "h.test/f1", "git@h.test:f1/r.git", unsaid("f1/r")),
            ("h.test h.test/f1", "h.test/f1", "git@h.test:o/r.git", unsaid("o/r")),
            ("h.test h.test/f1", "h.test", "https://h.test/f1/o/r", another("h.test/f1")),
            // Not on any forge.
            ("a.test", "a.test", "/srv/mirrors/r.git", RemoteOn::Unsaid(None)),
        ] {
            let at = instance(saved, asked);
            let remote = Remote { name: "origin".into(), fetch: Some(url.into()), push: vec![] };
            assert_eq!(at.remote_on(&remote), expected, "{url} against {asked} of {saved}");
        }
    }

    /// Bug this prevents: `ssh_host` choosing the instance a remote is on for one command and not
    /// for the next, or an alias of one instance taken for a remote of another.
    #[test]
    fn ssh_host_says_which_instance_an_alias_is() {
        let at = |asked: &str| {
            let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
            for (host, alias) in [
                ("https://a.test", "work-forge"),
                ("https://b.test", ""),
                ("https://h.test/f1", "h.test"),
                ("https://h.test/f2", ""),
            ] {
                let key = hosts.add_host(host).unwrap().name.clone();
                if !alias.is_empty() {
                    let cwd = std::path::Path::new("/");
                    hosts.instance_set(&key, InstanceKey::SshHost, alias, cwd).unwrap();
                }
            }
            Instance::new(hosts.lookup(asked).unwrap(), &hosts)
        };
        for (asked, url, expected) in [
            ("a.test", "git@work-forge:o/r.git", RemoteOn::This(Some(slug("o/r")))),
            ("a.test", "https://work-forge/o/r.git", RemoteOn::Another("work-forge".into())),
            ("b.test", "git@work-forge:o/r.git", RemoteOn::Another("a.test".into())),
            ("h.test/f1", "git@h.test:o/r.git", RemoteOn::This(Some(slug("o/r")))),
            ("h.test/f2", "git@h.test:o/r.git", RemoteOn::Another("h.test/f1".into())),
        ] {
            assert_eq!(at(asked).url_on(url), expected, "{url} against {asked}");
        }
    }

    /// Bug this prevents: an instance that has the bare name claiming a remote on the port another
    /// one names, so `--host` on the first acted on the second's repository.
    #[test]
    fn a_name_with_its_port_is_the_nearer_one() {
        let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        for (host, alias) in [("a.test", "forge"), ("b.test", "forge:2222"), ("c.test", "")] {
            let key = hosts.add_host(host).unwrap().name.clone();
            hosts.get_mut(&key).unwrap().settings.ssh_host = alias.parse().ok();
        }
        let at = |asked: &str| Instance::new(hosts.lookup(asked).unwrap(), &hosts);
        let (bare, ported) = ("git@forge:o/r.git", "ssh://git@forge:2222/o/r.git");
        let this = || RemoteOn::This(Some(slug("o/r")));
        assert_eq!(at("a.test").url_on(bare), this());
        assert_eq!(at("a.test").url_on(ported), RemoteOn::Another("b.test".into()));
        assert_eq!(at("b.test").url_on(ported), this());

        let tied = |hosts: &mut Hosts| {
            let b = HostKey::parse("b.test").unwrap();
            hosts.get_mut(&b).unwrap().settings.ssh_host = "forge".parse().ok();
        };
        tied(&mut hosts);
        let at = |asked: &str| Instance::new(hosts.lookup(asked).unwrap(), &hosts);
        // Named by the user, it is the one meant.
        assert_eq!(at("b.test").url_on(bare), this());
        assert_eq!(at("c.test").url_on(bare), RemoteOn::Another("a.test or b.test".into()));
    }

    /// Bug this prevents: a remote that fetches from one instance and pushes to another refused
    /// for the second, or an SSH push URL hiding what the fetch URL says.
    #[test]
    fn a_remote_is_on_an_instance_when_any_of_its_urls_is() {
        let (a, b) = ("https://a.test/them/proj.git", "https://b.test/me/fork.git");
        let alias = "git@work-forge:me/fork.git";
        for (fetch, push, asked, expected) in [
            (a, b, "a.test", RemoteOn::This(Some(slug("them/proj")))),
            (a, b, "b.test", RemoteOn::This(Some(slug("me/fork")))),
            (b, alias, "a.test", RemoteOn::Unsaid(Some(slug("me/fork")))),
            ("/srv/cache.git", a, "a.test", RemoteOn::This(Some(slug("them/proj")))),
            ("/srv/cache.git", a, "b.test", RemoteOn::Another("a.test".into())),
        ] {
            let at = instance("a.test b.test", asked);
            let name = "origin".to_owned();
            let remote = Remote { name, fetch: Some(fetch.into()), push: vec![push.into()] };
            assert_eq!(at.remote_on(&remote), expected, "{fetch} and {push} against {asked}");
        }
    }

    /// Bug this prevents: a backport or an AGit pull request pushed to the fork that `origin` pushes
    /// to, because `origin` fetches from the repository.
    #[test]
    fn the_url_for_what_a_remote_is_used_for_says_where_it_is() {
        let (base, fork) = ("https://a.test/them/proj.git", "https://a.test/me/fork.git");
        let this = |s: &str| RemoteOn::This(Some(slug(s)));
        let at = instance("a.test b.test", "a.test");
        for (fetch, push, fetches, pushes) in [
            (Some(base), Some(fork), this("them/proj"), this("me/fork")),
            (Some("/srv/cache.git"), Some(base), this("them/proj"), this("them/proj")),
            (Some(base), Some("git@work:them/proj.git"), this("them/proj"), this("them/proj")),
            (
                Some(base),
                Some("git@work:me/fork.git"),
                this("them/proj"),
                RemoteOn::Unsaid(Some(slug("me/fork"))),
            ),
            (
                Some(base),
                Some("https://b.test/me/fork.git"),
                this("them/proj"),
                RemoteOn::Another("b.test".into()),
            ),
            (Some(base), None, this("them/proj"), this("them/proj")),
        ] {
            let url = |url: Option<&str>| url.map(str::to_owned);
            let push = url(push).into_iter().collect();
            let remote = Remote { name: "origin".into(), fetch: url(fetch), push };
            let on = |way: Way| {
                let on = at.remote_on_for(&remote, way);
                on.into_iter().map(|(_, on)| on).collect::<Vec<_>>()
            };
            assert_eq!(on(Way::Fetch), [fetches], "{remote:?}");
            assert_eq!(on(Way::Push), [pushes], "{remote:?}");
        }
        // git pushes to each of several.
        let push = vec![base.to_owned(), fork.to_owned(), "/srv/mirror.git".to_owned()];
        let remote = Remote { name: "origin".into(), fetch: Some(fork.into()), push };
        assert_eq!(
            at.remote_on_for(&remote, Way::Push),
            [
                (base, this("them/proj")),
                (fork, this("me/fork")),
                ("/srv/mirror.git", RemoteOn::Unsaid(None)),
            ]
        );
    }

    /// Bug this prevents: a workflow that names the instance by its public address refused in
    /// the job's own checkout, which the runner made over an internal one.
    #[test]
    fn the_jobs_own_checkout_is_on_the_instance_named() {
        let job = JobCheckout {
            server: HostKey::parse("http://forgejo:3000").unwrap(),
            repo: slug("o/r"),
        };
        let at = instance("https://git.test http://forgejo:3000", "git.test").in_job(Some(job));
        for (url, expected) in [
            ("http://forgejo:3000/o/r", RemoteOn::This(Some(slug("o/r")))),
            ("http://forgejo:3000/o/other", RemoteOn::Another("forgejo:3000".into())),
            ("https://github.com/o/r", RemoteOn::Another("github.com".into())),
        ] {
            let remote = Remote { name: "origin".into(), fetch: Some(url.into()), push: vec![] };
            assert_eq!(at.remote_on(&remote), expected, "{url}");
        }
    }
}
