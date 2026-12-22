//! Remote addresses: whether one may carry a credential, and the address a server-side import
//! clones.
//!
//! An `@` is where a username or token hides, and parsers disagree about which `@` ends a
//! userinfo (`https://user:1234/56/78@host/…` is a host and a path to the URL standard, a
//! password to others). So no shape is guessed at: an address for an import with an unencoded
//! `@` anywhere in it is refused, and a literal `@` in a path is written `%40`, which Forgejo
//! decodes. What is left is read by the WHATWG URL standard through [`TypedUrl`], as reqwest
//! reads it.

use std::fmt;
use std::str::FromStr;

use forgejo_core::http::redact;
use forgejo_core::types::{TypedUrl, is_scheme};

use super::Refusal;

/// The schemes Forgejo's migration clones from. `file://` and local paths are an administrator's
/// feature that Forgejo refuses for everyone else, and `ssh://` needs a key the server does not have.
const CLONE_SCHEMES: &[&str] = &["http", "https", "git"];

/// Where the administrator's imports [`CLONE_SCHEMES`] leaves out can still be made.
const SERVER_PATHS: &str =
    "a path on the server is an administrator's import, which fjo raw repo migrate still sends";

/// Why an address with an `@` in it is refused.
const AT_REFUSED: &str =
    "an `@` in an address can hide a username or token; write a literal @ in a path as %40";

/// Why a remote address may carry a credential, each with its own fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRisk {
    /// An unencoded `@` (one that can end a username or password), or a userinfo the URL
    /// standard reads.
    Userinfo,
    /// A query or fragment parameter named for a credential (`?token=`, `#access_token=`).
    Query,
}

impl CredentialRisk {
    /// What to do about it, for a warning before the address is stored.
    pub fn advice(self) -> &'static str {
        match self {
            Self::Userinfo => {
                "this address has an `@` that can end a username or password, which your shell \
                 keeps in its history and Forgejo refuses in an http address; give the user \
                 with --username and the password at the prompt instead (a literal @ in a path \
                 is written %40)"
            }
            Self::Query => {
                "this address has a parameter named for a credential (token=, password=, …), \
                 which Forgejo saves with the mirror and your shell keeps in its history; drop it \
                 from the address and give the credential with --username and the password \
                 prompt instead"
            }
        }
    }
}

/// Why a remote address may carry a credential, for a warning before it is stored; empty when
/// nothing in it looks like one.
///
/// [`CredentialRisk::Userinfo`] for any unencoded `@`, wherever it stands, or a userinfo the URL
/// standard reads, whatever else is wrong with the address; [`CredentialRisk::Query`] for a
/// parameter named for a credential ([`carries_credential_query`]). A warning that may be
/// needless beats one that is missing. The one exception to the `@` rule is how ssh names its
/// user, a login with no secret in it: `git@host:o/r` and `ssh://git@host/o/r`, also under
/// `git+ssh://` and `ssh+git://` ([`ssh_login_only`]).
pub fn credential_risks(address: &str) -> Vec<CredentialRisk> {
    let address = address.trim();
    let at = address.contains('@')
        || TypedUrl::parse(address).is_ok_and(|typed| typed.has_credentials());
    [
        (at && !ssh_login_only(address), CredentialRisk::Userinfo),
        (carries_credential_query(address), CredentialRisk::Query),
    ]
    .into_iter()
    .filter_map(|(found, risk)| found.then_some(risk))
    .collect()
}

/// Whether `address` is an ssh address whose only `@` ends a bare login name: scp's
/// `user@host:path`, or `ssh://user@host/…` with no password. The login holds no `:`, `/` or
/// other `@`, so nothing in it can be a password or the end of one.
fn ssh_login_only(address: &str) -> bool {
    if address.matches('@').count() != 1 {
        return false;
    }
    let login = |user: &str| {
        !user.is_empty()
            && user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    match address.split_once("://") {
        Some((scheme, rest)) => {
            ["ssh", "git+ssh", "ssh+git"].iter().any(|ssh| scheme.eq_ignore_ascii_case(ssh))
                && TypedUrl::parse(address).is_ok()
                && rest.split_once('@').is_some_and(|(user, after)| {
                    login(user) && !after.is_empty() && !after.starts_with(['/', ':'])
                })
        }
        // scp's form: `user@host:path`, the host free of `/` (a `/` before the `:` makes it a
        // local path to git, and then the `@` is anyone's guess).
        None => address.split_once('@').is_some_and(|(user, after)| {
            login(user)
                && after.split_once(':').is_some_and(|(host, path)| {
                    !host.is_empty() && !host.contains('/') && !path.is_empty()
                })
        }),
    }
}

/// An address for a server-side import: `http`, `https` or `git`, a host, and no credentials,
/// `@` or fragment in it.
///
/// Credentials are refused rather than warned about: Forgejo refuses a user in the address itself
/// (`The URL contains credentials.`) and stores and shows the rest of it, so a token in the query
/// is published with the repository; `repo migrate` has `--auth-user`/`--auth-token-file` to carry
/// them instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneUrl(String);

impl CloneUrl {
    /// The address as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The last path segment without `.git`: the name a repository imported from here gets when
    /// none is given, when Forgejo takes it ([`forgejo_repo_name`]). `None` otherwise.
    pub fn repo_name(&self) -> Option<&str> {
        self.last_segment().filter(|name| forgejo_repo_name(name))
    }

    /// The last path segment without `.git`, whatever it holds. `None` for an address with no
    /// path.
    pub fn last_segment(&self) -> Option<&str> {
        let (_, rest) = self.0.split_once("://")?;
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let (_, path) = rest.split_once('/')?;
        let last = path.trim_end_matches('/').rsplit('/').next()?;
        let name = last.strip_suffix(".git").unwrap_or(last);
        (!name.is_empty()).then_some(name)
    }
}

impl FromStr for CloneUrl {
    type Err = Refusal;

    /// As `repo migrate` reads it: credentials belong in its `--auth-*` flags.
    fn from_str(s: &str) -> Result<Self, Refusal> {
        Self::parse_or(s, || {
            "the address carries credentials, which do not belong in it; drop them and \
             pass --auth-user or --auth-token-file instead"
                .to_owned()
        })
    }
}

impl CloneUrl {
    /// Parse `s`, answering an address with credentials in it with `credentials()`: each flag
    /// that takes an address points at its own way of giving them. A refusal names the address
    /// masked ([`redact::url`]), or not at all when it has an `@`.
    pub fn parse_or(s: &str, credentials: impl FnOnce() -> String) -> Result<Self, Refusal> {
        let s = s.trim();
        let shown = redact::url(s);
        // A scheme is named back only when it is one (RFC 3986): the text before a `://` that
        // comes later (`user:TOKEN@host/…?next=https://…`) is the address's own, unmasked.
        let scheme = s.split_once("://").map(|(scheme, _)| scheme);
        let Some(scheme) = scheme.filter(|scheme| is_scheme(scheme)) else {
            return Err(Refusal::new(format!(
                "{shown} is not an address Forgejo can clone; write it as \
                 https://host/owner/name.git ({SERVER_PATHS})"
            )));
        };
        if !CLONE_SCHEMES.iter().any(|known| scheme.eq_ignore_ascii_case(known)) {
            return Err(Refusal::new(format!(
                "Forgejo clones from http, https or git addresses, not {scheme}:// ({SERVER_PATHS})"
            )));
        }
        if s.contains('@') {
            // Where the standard reads a userinfo, the flag's own way of giving credentials is
            // named too.
            let userinfo = TypedUrl::parse(s).is_ok_and(|typed| typed.has_credentials());
            let and = if userinfo { format!("; {}", credentials()) } else { String::new() };
            // Not named even masked: a parser that reads the `@` as part of a path masks nothing.
            return Err(Refusal::new(format!("{AT_REFUSED}{and}")));
        }
        let typed = TypedUrl::parse(s).map_err(|why| {
            Refusal::new(format!("{shown} is not an address Forgejo can clone: {why}"))
        })?;
        if typed.has_credentials() || carries_credential_query(s) {
            return Err(Refusal::new(credentials()));
        }
        if s.contains('#') {
            return Err(Refusal::new(format!(
                "{shown} has a #fragment, which git does not clone; drop it"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

/// Repository names Forgejo reserves (`reservedRepoNames`).
const RESERVED_NAMES: &[&str] = &[".", "..", "-"];

/// Endings Forgejo refuses in a repository name (`reservedRepoPatterns`), compared ignoring case.
const RESERVED_ENDINGS: &[&str] = &[".git", ".wiki", ".rss", ".atom"];

/// The longest repository name Forgejo takes, in bytes.
const MAX_NAME: usize = 100;

/// Whether Forgejo takes `name` as a repository name, as its `IsUsableRepoName` and the form's
/// size limit decide: `[-.\w]+` (ASCII letters, digits, `_`, `-` and `.`), at most [`MAX_NAME`]
/// bytes, not one of [`RESERVED_NAMES`], and not ending in one of [`RESERVED_ENDINGS`].
pub fn forgejo_repo_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        && !RESERVED_NAMES.contains(&name)
        && !RESERVED_ENDINGS.iter().any(|ending| lower.ends_with(ending))
}

/// Whether the query or the fragment names a credential (`?private_token=..`,
/// `#access_token=..`, `?password=..`): Forgejo stores the whole address. Read as the masking reads
/// it ([`redact::url`]): from the first `?` or `#`, pairs split on `&`, `?` and `#`, each name
/// percent-decoded, as the server reads it (`?%74oken=` is `token`).
fn carries_credential_query(address: &str) -> bool {
    let Some(start) = address.find(['?', '#']) else { return false };
    address[start + 1..].split(['&', '?', '#']).any(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        redact::is_sensitive_query(key, value)
    })
}

/// Printed with [`redact::without_credentials`], which reads the address as the parser does: an
/// accepted address has none to leave out, so it prints whole, its host included.
impl fmt::Display for CloneUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact::without_credentials(&self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a password typed into the address being accepted, then stored by
    /// Forgejo beside the repository it cloned.
    #[test]
    fn clone_url_refuses_credentials_and_odd_schemes() {
        for bad in [
            "ftp://h/x",
            "file:///x",
            "ssh://git@h/x",
            "https://h/x#frag",
            "https://h/o/r.git?private_token=glpat-x",
            "https://h/o/r.git?ref=main&access_token=x",
            "https://h/o/r?Password=x",
            "https://h/o/r.git?refresh_token=x",
            "https://h/o/r?a=1?code_verifier=x",
            // A query key is read decoded, as the server reads it.
            "https://h/o/r?%74oken=x",
            "https://h/o/r?pass%77ord=x",
            "https://h:port/o/r",
            "h/x",
            "https:///x",
        ] {
            assert!(bad.parse::<CloneUrl>().is_err(), "{bad} should be refused");
        }
        for good in [
            "https://h/o/r.git",
            "http://h:3000/o/r",
            "git://h/o/r",
            "HTTPS://h/o/r",
            "https://h/o/r?ref=main",
            "https://h/o/r?author=me&keyword=x",
            "https://[::1]:3000/o/r",
        ] {
            assert_eq!(good.parse::<CloneUrl>().unwrap().as_str(), good);
        }
    }

    /// Bug this prevents: an `@` that one parser reads as ending a userinfo and another as part
    /// of a path accepted, so a secret reaches Forgejo. No shape is guessed at: every unencoded
    /// `@` is refused, wherever it stands, and `%40` is how a path says one.
    #[test]
    fn every_unencoded_at_is_refused_and_percent_40_is_accepted() {
        for bad in [
            "https://user:s3cret@host/o/r.git",
            "https://user@host/o/r.git",
            "https://user:1234/5678@host/o/r.git",
            "https://user:1234/56/78@host/o/r.git",
            "https://abc/def@host/o/r.git",
            "https://abc/def/ghi@host/o/r.git",
            "https://host/team/lib@v2.git",
            "https://host/o/r.git?ref=a@b",
            "https://host/o/r.git#a@b",
        ] {
            let said = bad.parse::<CloneUrl>().unwrap_err().to_string();
            assert!(
                said.contains("an `@` in an address can hide a username or token")
                    && said.contains("%40"),
                "{bad}: {said}"
            );
            for secret in ["s3cret", "1234", "5678", "def", "ghi"] {
                assert!(!said.contains(secret), "{bad} leaked {secret}: {said}");
            }
        }
        let url: CloneUrl = "https://host/team/lib%40v2.git".parse().unwrap();
        assert_eq!(url.to_string(), "https://host/team/lib%40v2.git");
    }

    /// Bug this prevents: a refusal printing the address it refused, credentials and all.
    #[test]
    fn every_refusal_prints_the_address_masked() {
        for (bad, secret) in [
            ("u:s3cret@h/o/r", "s3cret"),
            ("h/o/r?token=s3cret", "s3cret"),
            ("https://h/o/r#access_token=s3cret", "s3cret"),
            ("https://h:99999/o/r?token=s3cret", "s3cret"),
            // The other forges' credential names are masked as well as refused: one list.
            ("https://h:99999/o/r?password=s3cret", "s3cret"),
            ("https://h:99999/o/r?api_key=s3cret", "s3cret"),
            ("https://h/o/r#passwd=s3cret", "s3cret"),
            ("h/o/r?secret=s3cret", "s3cret"),
            ("h/o/r?apikey=s3cret&auth_token=t0ken&oauth_token=0auth", "s3cret"),
            ("h/o/r?apikey=s3cret&auth_token=t0ken&oauth_token=0auth", "t0ken"),
            ("h/o/r?apikey=s3cret&auth_token=t0ken&oauth_token=0auth", "0auth"),
            // No real scheme before `://`: the text before it is not named as one.
            ("user:T0KEN@host/o/r?next=https://x", "T0KEN"),
        ] {
            let said = bad.parse::<CloneUrl>().unwrap_err().to_string();
            assert!(!said.contains(secret), "{bad}: {said}");
        }
    }

    /// Bug this prevents: a default name Forgejo refuses sent, for a 422 to come back. Forgejo's
    /// `IsUsableRepoName`: `[-.\w]+`, not `.`, `..` or `-`, not ending `.git`, `.wiki`, `.rss` or
    /// `.atom`.
    #[test]
    fn a_name_forgejo_would_refuse_is_not_offered_as_the_default() {
        let long = "a".repeat(101);
        for (name, ok) in [
            ("my-lib_2.0", true),
            ("a..b", true),
            ("...", true),
            (long.as_str(), false),
            (&long[..100], true),
            ("lib%40v2", false),
            ("..", false),
            (".", false),
            ("-", false),
            ("x.wiki", false),
            ("x.RSS", false),
            ("x.atom", false),
            ("x.git", false),
            ("wiki", true),
        ] {
            assert_eq!(forgejo_repo_name(name), ok, "{name}");
        }
        let name = |s: &str| s.parse::<CloneUrl>().unwrap().repo_name().map(str::to_owned);
        assert_eq!(name("https://h/team/lib%40v2.git"), None);
        assert_eq!(name("https://h/o/proj.wiki.git"), None);
        assert_eq!(name("https://h/o/my-lib_2.0.git").as_deref(), Some("my-lib_2.0"));
    }

    #[test]
    fn clone_url_names_the_repository() {
        let name = |s: &str| s.parse::<CloneUrl>().unwrap().repo_name().map(str::to_owned);
        assert_eq!(name("https://h/o/proj.git").as_deref(), Some("proj"));
        assert_eq!(name("https://h/o/proj/").as_deref(), Some("proj"));
        assert_eq!(name("https://h/o/proj?x=1").as_deref(), Some("proj"));
        assert_eq!(name("https://h"), None);
        assert_eq!(name("https://h/"), None);
        // The query is cut before the path is looked for: a `/` in it is not a path.
        assert_eq!(name("https://h?next=/o/proj"), None);
        assert_eq!(name("https://h/o/p?x=a/b").as_deref(), Some("p"));
    }

    /// Bug this prevents: `mirror add` storing a credential without a word, for an address no
    /// parser read cleanly. The warning covers every unencoded `@` and every userinfo the
    /// parser reads, whatever else is wrong with the address.
    #[test]
    fn mirror_warns_for_any_at_or_userinfo_whatever_the_parse() {
        for warned in [
            "https://me:hunter2@github.com/me/proj.git",
            "https://me@github.com/me/proj.git",
            "https://me:pw@h:port/o/r",
            "https://me:p w@h/o/r",
            "https://me:p\\w@h/o/r",
            "https://u:1234/56/78@h/o/r",
            // ssh with a password, or an `@` besides the login's.
            "git:pw@codeberg.org:me/proj.git",
            "ssh://git:pw@h/o/r",
            "git@h:o/r@x",
            "ssh://git@h/o/r@x",
            "a/b@h:o/r",
            "https://git@h/o/r",
            "git+ssh://git:pw@h/o/r",
            // A credential in the query, with no `@` anywhere.
            "https://h/o/r?private_token=x",
            "https://h/o/r?%70assword=x",
            "https://abc/def/ghi@h/o/r",
            "https://h/team/lib@v2.git",
        ] {
            assert!(!credential_risks(warned).is_empty(), "{warned}");
        }
        for quiet in [
            "https://github.com/me/proj.git",
            "https://github.com/me/proj:x.git",
            "https://h/team/lib%40v2.git",
            // A login name alone is how ssh names its user: no secret in it.
            "git@codeberg.org:me/proj.git",
            "ssh://git@h/o/r",
            "ssh://git@h:2222/o/r.git",
            "SSH://git@h/o/r",
            "git+ssh://git@h/o/r",
            "SSH+GIT://git@h/o/r",
        ] {
            assert!(credential_risks(quiet).is_empty(), "{quiet}");
        }
    }

    /// Each cause has its own advice: a userinfo is moved to `--username` and the prompt, a
    /// credential parameter is dropped from the address. Both are named when both are there.
    #[test]
    fn each_cause_of_a_credential_warning_is_named_with_its_own_fix() {
        use CredentialRisk::{Query, Userinfo};
        for (address, want) in [
            ("https://me:pw@h/o/r", &[Userinfo][..]),
            ("https://h/o/r?private_token=x", &[Query]),
            ("https://me:pw@h/o/r?token=x", &[Userinfo, Query]),
            // A fragment is read for parameters too, as the masking reads it.
            ("https://h/o/r#access_token=x", &[Query]),
            ("https://h/o/r?ref=main#token=x", &[Query]),
            ("https://h/o/r", &[]),
        ] {
            assert_eq!(credential_risks(address), want, "{address}");
        }
        assert!(Userinfo.advice().contains("--username"), "{}", Userinfo.advice());
        assert!(Userinfo.advice().contains("%40"), "{}", Userinfo.advice());
        assert!(Query.advice().contains("drop"), "{}", Query.advice());
        assert!(!Query.advice().contains("%40"), "{}", Query.advice());
    }

    /// Bug this prevents: a credential after `#` accepted into an import address, which the
    /// masking would hide but Forgejo would store.
    #[test]
    fn a_credential_parameter_after_a_fragment_mark_is_found() {
        assert!(carries_credential_query("https://h/o/r#access_token=x"));
        assert!(carries_credential_query("https://h/o/r?a=1#b=2&password=x"));
        assert!(!carries_credential_query("https://h/o/r#readme"));
        let said = "https://h/o/r#token=s3cret".parse::<CloneUrl>().unwrap_err().to_string();
        assert!(said.contains("credentials") && !said.contains("s3cret"), "{said}");
    }
}
