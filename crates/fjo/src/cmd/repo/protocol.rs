//! Which URL a remote fjo creates points at: HTTPS or SSH.
//!
//! `repo clone`, `repo fork` and `repo create` all add remotes, and all three choose the same way:
//! `--ssh` or `--https`, else the `git_protocol` preference (a per-host override first), else
//! HTTPS. [`ProtocolArgs`] is the one flag pair and the one chooser, so no command can forget the
//! preference.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::config::{GitProtocol, SshHost};
use forgejo_core::context::remote_url::with_ssh_host;
use forgejo_core::types::RepoSlug;
use forgejo_model::Repository;

use crate::runtime::Runtime;

/// `--ssh` / `--https`, flattened into every command that adds a remote.
#[derive(Debug, Clone, Copy, Default, ClapArgs)]
pub struct ProtocolArgs {
    /// Use SSH for the remote (default: git_protocol in config, else HTTPS)
    #[arg(long, conflicts_with = "https")]
    pub ssh: bool,

    /// Use HTTPS for the remote, overriding git_protocol
    #[arg(long)]
    pub https: bool,
}

impl ProtocolArgs {
    /// The URL a remote for `repo` gets: see [`remote_url`].
    pub fn url_of(self, rt: &Runtime, repo: &Repository) -> String {
        remote_url(repo, self.resolve(rt), rt.host().ssh_host())
    }

    /// [`ProtocolArgs::url_of`] for a repository of this instance that nothing was read about.
    pub fn url_of_slug(self, rt: &Runtime, slug: &RepoSlug) -> Result<String> {
        match self.resolve(rt) {
            // `git@<host>:<owner>/<name>.git` is the shape Forgejo advertises. The host name
            // alone: the API's port is not the SSH server's, its path prefix is not in an SSH
            // path, and in this form whatever follows the `:` is the path.
            GitProtocol::Ssh => {
                Ok(ssh_url(format!("git@{}:{slug}.git", rt.host().host()), rt.host().ssh_host()))
            }
            GitProtocol::Https => Ok(crate::cmd::support::WebUrl::root(rt)
                .segment(&slug.owner)?
                .segment(&format!("{}.git", slug.name))?
                .into()),
        }
    }

    /// The flag as it was given, for a command that is suggested to go on from this one.
    pub fn as_given(self) -> Option<&'static str> {
        match (self.ssh, self.https) {
            (true, _) => Some("--ssh"),
            (false, true) => Some("--https"),
            (false, false) => None,
        }
    }

    /// The flag, then the `git_protocol` preference for this host, then HTTPS.
    fn resolve(self, rt: &Runtime) -> GitProtocol {
        self.or(|| rt.config().git_protocol(Some(rt.host().as_str())))
    }

    /// The flag, else whatever `configured` says.
    fn or(self, configured: impl FnOnce() -> GitProtocol) -> GitProtocol {
        match (self.ssh, self.https) {
            (true, _) => GitProtocol::Ssh,
            (false, true) => GitProtocol::Https,
            (false, false) => configured(),
        }
    }
}

/// The URL a remote for `repo` should carry.
///
/// SSH falls back to HTTPS when the instance advertises no `ssh_url` (`[server] DISABLE_SSH`):
/// cloning "" would fail with a baffling message instead. With the host's `ssh_host` set, the SSH
/// URL goes by that name (`git@work-forge:o/r.git`), so it reaches the instance through the user's
/// `~/.ssh/config` and resolves back to the host.
///
/// Whatever this returns is still subject to the user's `url.<base>.insteadOf` rules, because fjo
/// shells out to `git`; that is the whole reason `git2` is banned. So an instance whose API
/// advertises an unreachable URL still works for anyone who has the rewrite rule their colleagues
/// have.
fn remote_url(repo: &Repository, protocol: GitProtocol, ssh_host: Option<&SshHost>) -> String {
    match protocol {
        GitProtocol::Ssh if !repo.ssh_url.is_empty() => ssh_url(repo.ssh_url.clone(), ssh_host),
        GitProtocol::Ssh | GitProtocol::Https => repo.clone_url.clone(),
    }
}

/// `url`, by the name `ssh_host` gives the instance when there is one.
fn ssh_url(url: String, ssh_host: Option<&SshHost>) -> String {
    ssh_host.and_then(|alias| with_ssh_host(&url, alias)).unwrap_or(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> Repository {
        Repository {
            name: "proj".to_owned(),
            clone_url: "https://git.example.org/them/proj.git".to_owned(),
            ssh_url: "git@git.example.org:them/proj.git".to_owned(),
            ..Repository::default()
        }
    }

    fn flags(words: &[&str]) -> std::result::Result<ProtocolArgs, clap::Error> {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            protocol: ProtocolArgs,
        }
        let argv = std::iter::once("fjo").chain(words.iter().copied());
        <Harness as clap::Parser>::try_parse_from(argv).map(|h| h.protocol)
    }

    /// The order the help promises: the flag, then the preference (a per-host override already
    /// folded in by `Config::git_protocol`), then HTTPS.
    #[test]
    fn flag_beats_host_override_beats_global() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = forgejo_core::config::Config::empty_at(dir.path());
        config.set(None, "git_protocol", "ssh").unwrap();
        let host = forgejo_core::config::HostKey::parse("git.example.org").unwrap();
        config.set(Some(&host), "git_protocol", "https").unwrap();
        let pref = |host: &str| config.git_protocol(Some(host));

        let none = flags(&[]).unwrap();
        assert_eq!(none.or(|| pref("codeberg.org")), GitProtocol::Ssh, "global");
        assert_eq!(none.or(|| pref("git.example.org")), GitProtocol::Https, "host override");
        let ssh = flags(&["--ssh"]).unwrap();
        assert_eq!(ssh.or(|| pref("git.example.org")), GitProtocol::Ssh, "--ssh");
        let https = flags(&["--https"]).unwrap();
        assert_eq!(https.or(|| pref("codeberg.org")), GitProtocol::Https, "--https");
        assert_eq!(none.or(GitProtocol::default), GitProtocol::Https, "nothing set");
        assert!(flags(&["--ssh", "--https"]).is_err(), "the two flags conflict");
    }

    #[test]
    fn ssh_without_ssh_url_falls_back() {
        assert_eq!(
            remote_url(&repo(), GitProtocol::Https, None),
            "https://git.example.org/them/proj.git"
        );
        assert_eq!(
            remote_url(&repo(), GitProtocol::Ssh, None),
            "git@git.example.org:them/proj.git"
        );
        // An instance with SSH disabled sends an empty `ssh_url`.
        let no_ssh = Repository { ssh_url: String::new(), ..repo() };
        let alias: SshHost = "work-forge".parse().unwrap();
        assert_eq!(
            remote_url(&no_ssh, GitProtocol::Ssh, Some(&alias)),
            "https://git.example.org/them/proj.git"
        );
    }

    #[test]
    fn ssh_host_rewrites_the_ssh_url_authority() {
        let alias: SshHost = "work-forge".parse().unwrap();
        assert_eq!(
            remote_url(&repo(), GitProtocol::Ssh, Some(&alias)),
            "git@work-forge:them/proj.git"
        );
        // HTTPS is untouched: ssh_host names the instance in SSH remotes only.
        assert_eq!(
            remote_url(&repo(), GitProtocol::Https, Some(&alias)),
            "https://git.example.org/them/proj.git"
        );
    }
}
