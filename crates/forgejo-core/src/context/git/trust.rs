//! Which instance roots git may reach with certificate verification off.
//!
//! One rule, for every git process fjo runs under `--insecure-skip-tls-verify`: certificate
//! checks are skipped for URLs under an [`InstanceRoot`] of the instance, and for nothing else.
//! git's own `http.<url>.*` configuration does the matching — by scheme, host, port and path
//! prefix — so one `-c http.<root>.sslVerify=false` per root covers every repository URL on the
//! instance (`origin`, `upstream`, a fork, a remote found for a pull request) and nothing on
//! another host or outside the instance's path prefix.
//!
//! # Which roots
//!
//! 1. The configured instance URL, the one the API client talks to.
//! 2. The root of the instance's `ROOT_URL`, which is what its clone URLs are built from and can
//!    differ in scheme, port or path. No API route reports `ROOT_URL` itself (`/settings/api` does
//!    not; checked against the v17.0.4 specification), so it is derived from a `clone_url` the API
//!    returned, by removing the `owner/name.git` the URL ends with.
//!
//! (2) counts only on the **same host name** as (1). That answer arrived over a connection whose
//! certificate nobody checked, so whoever answers it chooses the URL. Taking its word for another
//! host would switch verification off there, and git would then ask the credential helper for that
//! host's password and send it.
//!
//! # No redirects
//!
//! git applies `sslVerify` to a request and to every redirect it leads to, on any host. So each
//! root also gets `followRedirects=false`: git stops with the redirect's status instead of
//! following it somewhere unverified. Only a user's own `followRedirects` for a longer URL beats
//! this, because git ranks `http.<url>` keys by how specific they are.
//!
//! # Never a credential in argv
//!
//! A root is built from a parsed URL with userinfo, query and fragment removed, so a token
//! embedded in a remote or clone URL can never reach the `-c` argument every git process gets —
//! and with it `ps` and shell history.

use std::sync::{Arc, Mutex, MutexGuard};

/// `scheme://host[:port]/path-prefix/` of a Forgejo instance: no userinfo, query or fragment, and
/// always ending in `/` so that, as a git `http.<url>` key, it matches only paths under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRoot {
    url: String,
    /// The host name alone, as the URL parser normalises it (lowercase).
    host: String,
}

impl InstanceRoot {
    /// The root of a configured instance URL (`https://host/sub`, with or without `/api/v1`).
    /// `None` for anything that is not an `http(s)` URL.
    pub fn from_instance_url(url: &str) -> Option<Self> {
        let parsed = reqwest::Url::parse(url).ok()?;
        let path = parsed.path().trim_end_matches('/').trim_end_matches("/api/v1");
        Self::build(&parsed, path)
    }

    /// The root a `clone_url` was built from, given the repository's `full_name` (`owner/name`):
    /// the URL with the trailing `/owner/name.git` removed, compared case-insensitively as Forgejo
    /// names are. `None` when the URL does not end that way, or is not `http(s)` — an SSH clone
    /// URL says nothing about HTTPS.
    pub fn from_clone_url(clone_url: &str, full_name: &str) -> Option<Self> {
        let parsed = reqwest::Url::parse(clone_url).ok()?;
        let path = parsed.path().trim_end_matches('/');
        let suffix = format!("/{full_name}.git");
        let cut = path.len().checked_sub(suffix.len())?;
        let (prefix, tail) = (path.get(..cut)?, path.get(cut..)?);
        if !tail.eq_ignore_ascii_case(&suffix) {
            return None;
        }
        Self::build(&parsed, prefix)
    }

    fn build(parsed: &reqwest::Url, path_prefix: &str) -> Option<Self> {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        // git splits `-c key=value` at the first `=`, so one in the URL would set another key.
        if path_prefix.contains('=') {
            return None;
        }
        // `*` is legal in a URL's host, and a wildcard to git's `http.<url>` matching.
        let host = parsed.host_str().filter(|h| !h.contains('*'))?;
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let prefix = path_prefix.trim_matches('/');
        let path = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
        Some(Self {
            url: format!("{}://{host}{port}/{path}", parsed.scheme()),
            host: host.to_owned(),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.url
    }
}

/// The instance builds its clone URLs on a host name other than the configured one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherHost {
    pub configured: String,
    pub clone_url: String,
}

/// The roots one fjo invocation relaxes git for. Cheap to clone and shared: every [`super::GitCli`]
/// the runtime hands out holds the same set, so a root learned partway through a command — from
/// the first repository the API returns — reaches git processes started afterwards by any of them.
///
/// Empty means verify everything, which is what a default `GitCli` has.
#[derive(Debug, Clone, Default)]
pub struct TrustedRoots(Arc<Mutex<Vec<InstanceRoot>>>);

impl TrustedRoots {
    /// A set holding the configured instance's root, and its `https` twin when it is configured
    /// over plain `http`: a remote may use either, and fjo matches remotes to hosts ignoring the
    /// scheme.
    pub fn for_instance(instance_url: &str) -> Self {
        let roots = Self::default();
        if let Some(rest) = instance_url.strip_prefix("http://")
            && let Some(twin) = InstanceRoot::from_instance_url(&format!("https://{rest}"))
        {
            roots.add(twin);
        }
        if let Some(root) = InstanceRoot::from_instance_url(instance_url) {
            roots.add(root);
        }
        roots
    }

    /// Add `root`, once.
    pub fn add(&self, root: InstanceRoot) {
        let mut roots = self.lock();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned. A no-op on an
    /// empty set, where verification is on and there is nothing to widen, and for a URL on any
    /// host but the configured one: see the module docs. That host is returned, because git will
    /// verify it and the user should know why a flag that turns checks off did not.
    pub fn learn_from_clone_url(&self, clone_url: &str, full_name: &str) -> Option<OtherHost> {
        let root = InstanceRoot::from_clone_url(clone_url, full_name)?;
        let configured = self.lock().first()?.host.clone();
        if configured == root.host {
            self.add(root);
            return None;
        }
        Some(OtherHost { configured, clone_url: root.host })
    }

    /// Whether every host is verified.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The `-c` arguments for a git process: per root, no certificate checks and no redirects.
    pub fn git_args(&self) -> Vec<String> {
        self.lock()
            .iter()
            .flat_map(|root| {
                ["sslVerify", "followRedirects"].into_iter().flat_map(|key| {
                    ["-c".to_owned(), format!("http.{}.{key}=false", root.as_str())]
                })
            })
            .collect()
    }

    /// A poisoned lock still holds a valid list — pushing a `String` cannot leave it half
    /// written — so it is recovered rather than turned into a panic.
    fn lock(&self) -> MutexGuard<'_, Vec<InstanceRoot>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(s: &str) -> Option<String> {
        InstanceRoot::from_instance_url(s).map(|r| r.url)
    }

    #[test]
    fn an_instance_root_keeps_its_path_and_drops_the_api_suffix() {
        assert_eq!(root("https://git.example.org"), Some("https://git.example.org/".into()));
        assert_eq!(
            root("https://example.org/forgejo/api/v1/"),
            Some("https://example.org/forgejo/".into())
        );
        assert_eq!(root("http://h:3000/"), Some("http://h:3000/".into()));
        assert_eq!(root("ssh://git@h/x"), None);
    }

    /// Bug this prevents: a token in a URL reaching the argv of every git process.
    #[test]
    fn userinfo_query_and_fragment_never_reach_a_root() {
        let r = InstanceRoot::from_clone_url(
            "https://bot:s3cr3t-token@forgejo.internal:3000/sub/them/proj.git?x=1#frag",
            "them/proj",
        )
        .expect("a root");
        assert_eq!(r.as_str(), "https://forgejo.internal:3000/sub/");
        assert!(!r.as_str().contains("s3cr3t"));
        assert_eq!(
            root("https://user:pw@git.example.org/?a=b"),
            Some("https://git.example.org/".into())
        );
    }

    #[test]
    fn a_clone_url_gives_its_root_only_when_it_ends_in_the_repository() {
        assert_eq!(
            InstanceRoot::from_clone_url("https://h/Them/Proj.git", "them/proj").map(|r| r.url),
            Some("https://h/".into()),
            "names compare case-insensitively"
        );
        assert_eq!(InstanceRoot::from_clone_url("https://h/other/x.git", "them/proj"), None);
        assert_eq!(InstanceRoot::from_clone_url("git@h:them/proj.git", "them/proj"), None);
    }

    /// `-c key=value` pairs, without the `-c`.
    fn settings(roots: &TrustedRoots) -> Vec<String> {
        roots.git_args().into_iter().filter(|a| a != "-c").collect()
    }

    #[test]
    fn learning_widens_only_a_relaxation_already_in_effect_and_only_once() {
        let off = TrustedRoots::default();
        off.learn_from_clone_url("https://git.example.org:3000/them/proj.git", "them/proj");
        assert!(off.git_args().is_empty(), "verification on: nothing learned");
        assert_eq!(off.learn_from_clone_url("https://codeberg.org/a/b.git", "a/b"), None);

        let on = TrustedRoots::for_instance("https://git.example.org/api/v1");
        let shared = on.clone();
        on.learn_from_clone_url("https://GIT.example.org:3000/them/proj.git", "them/proj");
        on.learn_from_clone_url("https://git.example.org:3000/them/other.git", "them/other");
        assert_eq!(
            settings(&shared),
            [
                "http.https://git.example.org/.sslVerify=false",
                "http.https://git.example.org/.followRedirects=false",
                "http.https://git.example.org:3000/.sslVerify=false",
                "http.https://git.example.org:3000/.followRedirects=false",
            ],
            "shared between clones, each root once, and never following a redirect"
        );
    }

    /// Bug this prevents: an unverified API answer naming another host, or a wildcard for many,
    /// and git then sending that host's stored password to whoever gave the answer.
    #[test]
    fn a_clone_url_on_another_host_is_never_trusted() {
        let on = TrustedRoots::for_instance("https://git.example.org");
        let before = on.git_args();
        for (url, other) in [
            ("https://codeberg.org/them/proj.git", Some("codeberg.org")),
            ("https://*.org/them/proj.git", None),
            ("https://git.example.org.evil.test/them/proj.git", Some("git.example.org.evil.test")),
            ("https://git.example.org@evil.test/them/proj.git", Some("evil.test")),
            ("https://git.example.org/.proxy=http://evil.test/them/proj.git", None),
        ] {
            let told = on.learn_from_clone_url(url, "them/proj");
            assert_eq!(told.map(|o| o.clone_url).as_deref(), other, "{url}");
        }
        assert_eq!(on.git_args(), before);
        assert_eq!(root("https://*.org"), None, "nor as the configured instance");
    }

    #[test]
    fn an_instance_configured_over_http_covers_its_https_remotes() {
        let roots = settings(&TrustedRoots::for_instance("http://git.example.org/sub"));
        assert!(roots.contains(&"http.https://git.example.org/sub/.sslVerify=false".to_owned()));
        assert!(roots.contains(&"http.http://git.example.org/sub/.sslVerify=false".to_owned()));
    }
}
