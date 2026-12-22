//! The TLS settings git uses for an instance, and which roots they cover.
//!
//! One rule, for every git process fjo runs: the instance's TLS settings — certificate checks off
//! (`--insecure-skip-tls-verify`, or `insecure` on the host), its own CA (`ca_file`), a client
//! certificate (`client_cert`, `client_key`) — apply to URLs under an [`InstanceRoot`] of the
//! instance, and to nothing else. git's own `http.<url>.*` configuration does the matching — by
//! scheme, host, port and path prefix — so one `-c http.<root>.<setting>=…` per root covers every
//! repository URL on the instance (`origin`, `upstream`, a fork, a remote found for a pull
//! request) and nothing on another host or outside the instance's path prefix.
//!
//! # Which roots
//!
//! 1. The configured instance URL, the one the API client talks to.
//! 2. The root of the instance's `ROOT_URL`, which is what its clone URLs are built from and can
//!    differ in scheme, port or path. No API route reports `ROOT_URL` itself (`/settings/api` does
//!    not; checked against the v17.0.4 specification), so it is derived from a `clone_url` the API
//!    returned, by removing the `owner/name.git` the URL ends with.
//!
//! (2) counts only on the **same host name** as (1). With checks off, that answer arrived over a
//! connection whose certificate nobody checked, so whoever answers it chooses the URL: taking its
//! word for another host would switch verification off there, and git would then ask the
//! credential helper for that host's password and send it. With them on, the client certificate
//! and the CA are still for the host the user configured, not for one the server names.
//!
//! # No redirects
//!
//! git applies these settings to a request and to every redirect it leads to, on any host. So each
//! root also gets `followRedirects=false`: git stops with the redirect's status instead of
//! following it somewhere unverified, or presenting the client certificate there, or taking the
//! instance's private CA as proof of who that host is. Only a user's own `followRedirects` for a longer URL beats
//! this, because git ranks `http.<url>` keys by how specific they are.
//!
//! # Never a credential in argv
//!
//! A root is built from a parsed URL with userinfo, query and fragment removed, so a token
//! embedded in a remote or clone URL can never reach the `-c` argument every git process gets —
//! and with it `ps` and shell history. File *paths* do appear there (`sslCAInfo`, `sslCert`,
//! `sslKey`); configured header values never do, which is why git is not given those headers.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::config::{Insecure, InstanceSettings, PemPath};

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

/// An instance's TLS settings as git needs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitTls {
    /// Whether git checks the server's certificate.
    pub insecure: Insecure,
    /// `http.sslCAInfo`: the CA bundle git trusts for the instance.
    pub ca_file: Option<PathBuf>,
    /// `http.sslCert`: the client certificate.
    pub client_cert: Option<PathBuf>,
    /// `http.sslKey`: the client key. Without it git is given `client_cert` as the key too, the
    /// way the API client reads a PEM holding both.
    pub client_key: Option<PathBuf>,
}

/// Why git was told to follow no redirect: see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectsOff {
    /// Certificate checks are off for the instance.
    Unverified,
    /// The instance has a CA or a client certificate of its own.
    OwnTls,
}

impl GitTls {
    /// A host's stored settings as git needs them, with certificate checks as `insecure` says
    /// (the global flag can turn them off where the setting does not).
    pub fn for_settings(settings: &InstanceSettings, insecure: Insecure) -> Self {
        let path = |p: &Option<PemPath>| p.as_ref().map(|p| p.as_path().to_owned());
        Self {
            insecure,
            ca_file: path(&settings.ca_file),
            client_cert: path(&settings.client_cert),
            client_key: path(&settings.client_key),
        }
    }

    /// Whether git needs nothing beyond its defaults.
    pub fn is_default(&self) -> bool {
        self.redirects_off().is_none()
    }

    /// Why these settings have git follow no redirect, or `None` when they ask for nothing.
    fn redirects_off(&self) -> Option<RedirectsOff> {
        if self.insecure == Insecure::SkipVerification {
            return Some(RedirectsOff::Unverified);
        }
        (*self != Self::default()).then_some(RedirectsOff::OwnTls)
    }

    /// The `http.<root>.<setting>` keys and values for one root, as the settings ask: empty when
    /// they ask for nothing.
    pub fn settings_for(&self, root: &InstanceRoot) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.is_default() {
            return out;
        }
        let mut set = |name: &str, value: String| out.push((http_key(root, name), value));
        if self.insecure == Insecure::SkipVerification {
            set("sslVerify", "false".to_owned());
        }
        if let Some(ca) = &self.ca_file {
            set("sslCAInfo", ca.display().to_string());
        }
        if let Some(cert) = &self.client_cert {
            set("sslCert", cert.display().to_string());
            set("sslKey", self.client_key.as_ref().unwrap_or(cert).display().to_string());
        }
        set("followRedirects", "false".to_owned());
        out
    }

    /// Every key [`GitTls::settings_for`] may write for `root`, set or not: what a writer of git's
    /// configuration clears first, so a setting since removed from the host does not linger there.
    pub fn keys_for(root: &InstanceRoot) -> impl Iterator<Item = String> + '_ {
        ["sslVerify", "sslCAInfo", "sslCert", "sslKey", "followRedirects"]
            .into_iter()
            .map(move |name| http_key(root, name))
    }

    /// What to tell the user about `host`'s `ca_file` as git takes it: as its whole bundle for
    /// the instance (`sslCAInfo`), not beside the system's CAs, as fjo's own requests take it.
    /// The one wording, for every command that sets the file or writes it for git.
    pub fn ca_file_note(host: &str) -> String {
        format!(
            "note: git trusts {host}'s ca_file alone for it (http.sslCAInfo), in place of the \
             system's CAs, where fjo adds it to them: for git, the file must hold every CA the \
             instance's certificate chains to"
        )
    }
}

/// `http.<root>.<name>`.
fn http_key(root: &InstanceRoot, name: &str) -> String {
    format!("http.{}.{name}", root.as_str())
}

/// The instance builds its clone URLs on a host name other than the configured one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherHost {
    pub configured: String,
    pub clone_url: String,
}

/// The roots one fjo invocation applies its [`GitTls`] to. Cheap to clone and shared: every
/// [`super::GitCli`] the runtime hands out holds the same set, so a root learned partway through a
/// command — from the first repository the API returns — reaches git processes started afterwards
/// by any of them.
///
/// The same roots are where git is told the login that `--login` or a variable chose
/// ([`TrustedRoots::acting_as`]), so that a credential helper answers for that one.
///
/// Empty means git's defaults, which is what a default `GitCli` has.
#[derive(Debug, Clone, Default)]
pub struct TrustedRoots {
    tls: Arc<GitTls>,
    login: Option<Arc<str>>,
    roots: Arc<Mutex<Vec<InstanceRoot>>>,
}

impl TrustedRoots {
    /// A set holding the configured instance's root, and its `https` twin when it is configured
    /// over plain `http`: a remote may use either, and fjo matches remotes to hosts ignoring the
    /// scheme. Empty when `tls` asks for nothing.
    pub fn for_instance(instance_url: &str, tls: GitTls) -> Self {
        Self::acting_as(instance_url, tls, None)
    }

    /// [`TrustedRoots::for_instance`], where git asks for the credential of `login`: without one
    /// it names nobody, and fjo's helper answers for the host's active login. Empty when there is
    /// no `login` either.
    pub fn acting_as(instance_url: &str, tls: GitTls, login: Option<&str>) -> Self {
        if tls.is_default() && login.is_none() {
            return Self::default();
        }
        let roots = Self { tls: Arc::new(tls), login: login.map(Arc::from), roots: Arc::default() };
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
    /// empty set, where git has its defaults and there is nothing to widen, and for a URL on any
    /// host but the configured one: see the module docs. That host is returned, because git will
    /// verify it, without the instance's settings, and the user should know why those did not
    /// apply.
    pub fn learn_from_clone_url(&self, clone_url: &str, full_name: &str) -> Option<OtherHost> {
        let root = InstanceRoot::from_clone_url(clone_url, full_name)?;
        let configured = self.lock().first()?.host.clone();
        if configured == root.host {
            self.add(root);
            return None;
        }
        // That git sends the helper's answer for nobody there is no news.
        (!self.tls.is_default()).then_some(OtherHost { configured, clone_url: root.host })
    }

    /// Why git follows no redirect from the instance's URLs, or `None` when it has its defaults.
    pub fn redirects_off(&self) -> Option<RedirectsOff> {
        self.tls.redirects_off().filter(|_| !self.lock().is_empty())
    }

    /// The `-c` arguments for a git process: per root, the settings and no redirects, and the
    /// login.
    pub fn git_args(&self) -> Vec<String> {
        let login = |root: &InstanceRoot| {
            let key = format!("credential.{}.username", root.as_str().trim_end_matches('/'));
            self.login.as_ref().map(|login| (key, login.to_string()))
        };
        self.lock()
            .iter()
            .flat_map(|root| self.tls.settings_for(root).into_iter().chain(login(root)))
            .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")])
            .collect()
    }

    /// A poisoned lock still holds a valid list — pushing a `String` cannot leave it half
    /// written — so it is recovered rather than turned into a panic.
    fn lock(&self) -> MutexGuard<'_, Vec<InstanceRoot>> {
        self.roots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insecure() -> GitTls {
        GitTls { insecure: Insecure::SkipVerification, ..GitTls::default() }
    }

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

        let on = TrustedRoots::for_instance("https://git.example.org/api/v1", insecure());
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
        let on = TrustedRoots::for_instance("https://git.example.org", insecure());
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
        let roots = settings(&TrustedRoots::for_instance("http://git.example.org/sub", insecure()));
        assert!(roots.contains(&"http.https://git.example.org/sub/.sslVerify=false".to_owned()));
        assert!(roots.contains(&"http.http://git.example.org/sub/.sslVerify=false".to_owned()));
    }

    #[test]
    fn default_git_tls_adds_no_args() {
        let roots = TrustedRoots::for_instance("https://git.example.org", GitTls::default());
        roots.learn_from_clone_url("https://git.example.org:3000/them/proj.git", "them/proj");
        assert!(roots.git_args().is_empty());
        assert_eq!(roots.redirects_off(), None);
    }

    fn own_tls() -> GitTls {
        GitTls {
            ca_file: Some("/ca.pem".into()),
            client_cert: Some("/c.pem".into()),
            ..GitTls::default()
        }
    }

    /// Bug this prevents: the API trusting a configured CA and presenting a client certificate
    /// while `git clone` of the same instance fails the handshake. Checks stay on, and the
    /// redirects that would carry both to another host stay off.
    #[test]
    fn a_ca_and_a_client_certificate_reach_git_for_each_root_of_the_instance() {
        let roots = TrustedRoots::for_instance("https://h", own_tls());
        roots.learn_from_clone_url("https://h:3000/them/proj.git", "them/proj");
        assert_eq!(
            settings(&roots),
            [
                "http.https://h/.sslCAInfo=/ca.pem",
                "http.https://h/.sslCert=/c.pem",
                "http.https://h/.sslKey=/c.pem",
                "http.https://h/.followRedirects=false",
                "http.https://h:3000/.sslCAInfo=/ca.pem",
                "http.https://h:3000/.sslCert=/c.pem",
                "http.https://h:3000/.sslKey=/c.pem",
                "http.https://h:3000/.followRedirects=false",
            ]
        );
        assert_eq!(roots.redirects_off(), Some(RedirectsOff::OwnTls));
        let both = GitTls { insecure: Insecure::SkipVerification, ..own_tls() };
        let roots = TrustedRoots::for_instance("https://h", both);
        assert_eq!(roots.redirects_off(), Some(RedirectsOff::Unverified));
    }

    /// Bug this prevents: a client certificate presented to, or a private CA trusted for, a host
    /// the API merely named in a clone URL.
    #[test]
    fn another_host_gets_no_ca_or_client_certificate() {
        let roots = TrustedRoots::for_instance("https://h/sub", own_tls());
        let told = roots.learn_from_clone_url("https://int:3000/them/proj.git", "them/proj");
        assert_eq!(told.map(|o| o.clone_url).as_deref(), Some("int"));
        assert!(settings(&roots).iter().all(|s| s.starts_with("http.https://h/sub/.")));
    }

    /// Whatever may be written for a root is cleared with it.
    #[test]
    fn every_written_key_is_one_a_writer_clears() {
        let root = InstanceRoot::from_instance_url("https://h").expect("a root");
        let all = GitTls { insecure: Insecure::SkipVerification, ..own_tls() };
        let known: Vec<String> = GitTls::keys_for(&root).collect();
        assert!(all.settings_for(&root).iter().all(|(key, _)| known.contains(key)));
        assert_eq!(all.settings_for(&root).len(), known.len());
    }

    /// Bug this prevents: a login chosen with `--login` for the API, and git sent the active
    /// one's token.
    #[test]
    fn a_chosen_login_is_named_for_the_instance_and_for_no_other_host() {
        let url = "https://git.example.org/forgejo/api/v1";
        let named = |roots: &TrustedRoots| roots.git_args().join(" ");
        let bob = TrustedRoots::acting_as(url, GitTls::default(), Some("bob"));
        let there = "-c credential.https://git.example.org/forgejo.username=bob";
        assert_eq!(named(&bob), there);
        assert_eq!(bob.redirects_off(), None, "nothing but the login is asked for");
        assert_eq!(bob.learn_from_clone_url("https://other.example/o/r.git", "o/r"), None);
        assert_eq!(named(&bob), there);
        bob.learn_from_clone_url("https://git.example.org:8443/o/r.git", "o/r");
        assert!(named(&bob).ends_with(" -c credential.https://git.example.org:8443.username=bob"));
        assert!(TrustedRoots::acting_as(url, GitTls::default(), None).git_args().is_empty());
    }
}
