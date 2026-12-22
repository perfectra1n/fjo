//! Finding a release and fetching it: every byte `fjo upgrade` reads from the network.
//!
//! # None of the Forgejo plumbing is attached
//!
//! These requests go to github.com, and `fjo`'s whole client stack exists to talk to somebody's
//! Forgejo instance with their credentials. So this module takes a bare
//! [`forgejo_core::http::Transport`] — the layer *below* auth, host configuration, retry and
//! the web session — and builds each [`HttpRequest`] itself, with no headers beyond `Accept`.
//! There is no `Client`, no `Runtime` and no `Credentials` in scope, so there is no token to
//! leak by mistake: sending one would take new code, not a missed check. The `User-Agent` is
//! `fjo/<version>` and nothing else.
//!
//! Reusing the transport rather than building a `reqwest::Client` here keeps one TLS
//! configuration (rustls, the OS trust store) and one error classification for the binary, and
//! means every function below runs against `FakeTransport` in a unit test.
//!
//! # Why the list, and why not `releases/latest`
//!
//! This repository's releases include ones tagged `gea-vX.Y.Z`, from the time a sibling tool
//! was published here, and "the repository's latest release" can be one of them. So the list is
//! read and filtered, exactly as `install.sh` does. An explicit version skips the list entirely
//! and asks `github.com/…/releases/download/<tag>/…` directly, which is why "pass a version" is
//! the standing advice when the API is rate limited: it is a different host with a different
//! limit.

use std::io::Write;
use std::time::Duration;

use forgejo_core::error::{FetchFailure, UpgradeProblem, usage};
use forgejo_core::http::{HttpRequest, Method, OutBody, Redirects, Transport};
use forgejo_core::{Error, ErrorKind, Result};
use futures::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::target;
use super::version::Version;

const OFFICIAL_API: &str = "https://api.github.com/repos/perfectra1n/fjo/releases?per_page=100";
const OFFICIAL_DOWNLOAD: &str = "https://github.com/perfectra1n/fjo/releases/download";

/// The environment variables that redirect the two base URLs, **in debug builds only**.
///
/// They exist so the end-to-end tests can point the real binary at a stub server on
/// `127.0.0.1`. An override like this is a way to make `fjo upgrade` install an arbitrary
/// binary, so it is not a flag, it is not documented in `--help`, and it is not compiled into a
/// release build at all: these constants and the code that reads them are behind
/// `cfg(debug_assertions)`, and `mise run override-check` fails if either name can be found in
/// the release binary. When one is honoured, [`Endpoints::overridden`] makes the command say
/// so on stderr every time, so it cannot be in effect silently either.
#[cfg(debug_assertions)]
pub const API_OVERRIDE: &str = "FJO_UPGRADE_TEST_API_URL";
#[cfg(debug_assertions)]
pub const DOWNLOAD_OVERRIDE: &str = "FJO_UPGRADE_TEST_DOWNLOAD_URL";

/// Where releases are listed and downloaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// The release list.
    pub api: String,
    /// The prefix a `<tag>/<asset>` is appended to.
    pub download: String,
    /// True only in a debug build with an override set. Always false in a release build.
    pub overridden: bool,
}

impl Endpoints {
    pub fn official() -> Self {
        Self {
            api: OFFICIAL_API.to_owned(),
            download: OFFICIAL_DOWNLOAD.to_owned(),
            overridden: false,
        }
    }

    /// The endpoints this process uses.
    pub fn resolve() -> Self {
        #[cfg(debug_assertions)]
        if let Some(overridden) = Self::from_test_env(|k| std::env::var(k).ok()) {
            return overridden;
        }
        Self::official()
    }

    /// The debug-build override. Both variables or neither: a half-set pair would list from a
    /// stub and download from github.com, which is a confusing test and nothing else.
    #[cfg(debug_assertions)]
    fn from_test_env(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let set = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let (api, download) = (set(API_OVERRIDE)?, set(DOWNLOAD_OVERRIDE)?);
        Some(Self { api, download: download.trim_end_matches('/').to_owned(), overridden: true })
    }

    pub fn asset_url(&self, tag: &str, asset: &str) -> String {
        format!("{}/{tag}/{asset}", self.download)
    }
}

/// The two fields of a release this command reads. Everything else GitHub sends is ignored.
#[derive(Debug, Deserialize)]
struct Listed {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// True for a tag that is a release of fjo: `v` followed by a digit.
///
/// **Required, not cosmetic.** The same list holds `gea-v0.2.3` and `gea-v0.2.4`, and without
/// this rule the newest release of this repository can be a different program.
fn is_fjo_tag(tag: &str) -> bool {
    tag.strip_prefix('v').and_then(|rest| rest.bytes().next()).is_some_and(|b| b.is_ascii_digit())
}

/// The newest release of fjo in a release list.
///
/// "Newest" is the **highest version**, not the first entry. GitHub orders the list by creation
/// date, and a patch release cut for an older line would then sit above a newer version;
/// comparing versions is what stops `fjo upgrade` ever moving backwards on its own.
///
/// A list that cannot be read, and a list with no release of fjo in it, are both errors. Neither
/// may be mistaken for "nothing newer": that would report a broken check as good news.
pub fn newest(body: &[u8], url: &str) -> Result<Version> {
    let listed: Vec<Listed> = serde_json::from_slice(body).map_err(|e| {
        problem(UpgradeProblem::ReleaseList {
            url: url.to_owned(),
            cause: format!("the response is not a list of releases ({e})"),
            failure: FetchFailure::Other,
        })
    })?;
    listed
        .iter()
        .filter(|r| !r.draft && !r.prerelease && is_fjo_tag(&r.tag_name))
        .filter_map(|r| Version::parse(&r.tag_name))
        .max()
        .ok_or_else(|| {
            problem(UpgradeProblem::NoRelease { url: url.to_owned(), listed: listed.len() })
        })
}

/// The SHA-256 in a published `.sha256` file, lowercased.
///
/// Two formats are published, because two tools write them (`release.yaml`): `shasum -a 256`
/// on Linux and macOS prints `<hash>  <filename>`, and the Windows job strips `certutil`'s
/// output down to a bare hash. Both start with the hash, so the first whitespace-separated
/// word is it — provided it really is 64 hex digits, which is what stops an HTML error page
/// served with a 200 from being taken for one.
pub fn parse_checksum(text: &str) -> Option<String> {
    let word = text.trim_start_matches('\u{feff}').split_whitespace().next()?;
    // `shasum -b` marks binary mode with a `*` before the filename, never before the hash, but a
    // BSD-style `SHA256 (file) = hash` line would put a word here that is not a hash at all.
    (word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| word.to_ascii_lowercase())
}

fn problem(p: UpgradeProblem) -> Error {
    Error::new(ErrorKind::Upgrade(p))
}

/// What came back for a small text asset.
enum Small {
    Found(String),
    /// HTTP 404: the asset is not there, which for a release asset is an answer, not a failure.
    Missing,
}

/// What a finished download was.
#[derive(Debug, PartialEq, Eq)]
pub struct Fetched {
    /// Lowercase hex SHA-256 of the bytes written.
    pub sha256: String,
    pub bytes: u64,
}

/// The release list is one JSON document; 32 MiB is far beyond a hundred releases and still
/// bounded.
const LIST_CAP: usize = 32 << 20;
/// A checksum file is under 200 bytes.
const CHECKSUM_CAP: usize = 64 << 10;
/// The binary is about 13 MiB. This is the "something is very wrong" ceiling, not an estimate.
const BINARY_CAP: u64 = 512 << 20;

/// The network side of an upgrade: a transport, the two base URLs, and whether to trace.
pub struct Source<'a> {
    pub transport: &'a dyn Transport,
    pub endpoints: &'a Endpoints,
    /// `--debug`: name each URL on stderr as it is requested.
    pub debug: bool,
}

impl Source<'_> {
    async fn get(&self, url: &str, timeout: Duration) -> Result<forgejo_core::http::Response> {
        if self.debug {
            let _ = writeln!(crate::output::stderr(), "* GET {url}");
        }
        let mut request = HttpRequest {
            method: Method::GET,
            url: url
                .parse()
                .map_err(|e| usage(format!("{url:?} is not an address to ask: {e}")))?,
            headers: Default::default(),
            body: OutBody::Empty,
            timeout: Some(timeout),
            instance: None,
            signer: None,
            redirects: Redirects::Anywhere,
        };
        // The one header beyond the transport's `User-Agent`. No `Authorization`, ever.
        if let Ok(accept) =
            "application/vnd.github+json, application/octet-stream;q=0.9, */*;q=0.1".parse()
        {
            request.headers.insert("accept", accept);
        }
        self.transport.execute(request).await
    }

    /// The newest released version, from the release list.
    pub async fn latest(&self) -> Result<Version> {
        let url = self.endpoints.api.as_str();
        let list_failed = |cause: String, failure| {
            problem(UpgradeProblem::ReleaseList { url: url.to_owned(), cause, failure })
        };
        let response = self
            .get(url, Duration::from_secs(30))
            .await
            .map_err(|e| list_failed(describe(&e), failure_of(&e)))?;
        let status = response.status.as_u16();
        let exhausted = response.header("x-ratelimit-remaining") == Some("0");
        let body = read_capped(response, LIST_CAP)
            .await
            .map_err(|e| list_failed(describe(&e), failure_of(&e)))?;
        if status != 200 {
            let message = server_message(&body);
            let limited = status == 429
                || (status == 403
                    && (exhausted || message.to_ascii_lowercase().contains("rate limit")));
            let failure = if limited { FetchFailure::RateLimited } else { FetchFailure::Other };
            return Err(list_failed(with_message(status, &message), failure));
        }
        newest(&body, url)
    }

    /// The published SHA-256 of the bare binary for `tag` and `triple`.
    ///
    /// A missing checksum is where "this release has no bare binary" is discovered, so this is
    /// also where it is told apart from "this release does not exist": every release has
    /// published the archive's checksum, so its presence means the release is real and merely
    /// older than self-update.
    pub async fn published_checksum(
        &self,
        tag: &str,
        triple: &str,
        install_dir: &std::path::Path,
    ) -> Result<String> {
        let url =
            self.endpoints.asset_url(tag, &format!("{}.sha256", target::binary_asset(tag, triple)));
        match self.small(&url).await? {
            Small::Found(text) => parse_checksum(&text).ok_or_else(|| {
                problem(UpgradeProblem::Download {
                    url,
                    cause: "the checksum file does not contain a SHA-256".to_owned(),
                    failure: FetchFailure::Other,
                })
            }),
            Small::Missing => {
                let archive = format!("{}.sha256", target::archive_asset(tag, triple));
                let (tag, target) = (tag.to_owned(), triple.to_owned());
                Err(problem(match self.small(&self.endpoints.asset_url(&tag, &archive)).await? {
                    Small::Found(_) => UpgradeProblem::PredatesSelfUpdate {
                        tag,
                        target,
                        install_dir: install_dir.to_path_buf(),
                    },
                    Small::Missing => UpgradeProblem::NoSuchRelease { tag, target },
                }))
            }
        }
    }

    async fn small(&self, url: &str) -> Result<Small> {
        let failed = |cause: String, failure| {
            problem(UpgradeProblem::Download { url: url.to_owned(), cause, failure })
        };
        let response = self
            .get(url, Duration::from_secs(30))
            .await
            .map_err(|e| failed(describe(&e), failure_of(&e)))?;
        match response.status.as_u16() {
            200 => {
                let body = read_capped(response, CHECKSUM_CAP)
                    .await
                    .map_err(|e| failed(describe(&e), failure_of(&e)))?;
                Ok(Small::Found(String::from_utf8_lossy(&body).into_owned()))
            }
            404 => Ok(Small::Missing),
            status => Err(failed(format!("HTTP {status}"), status_failure(status))),
        }
    }

    /// Stream one asset into `dest`, hashing as it goes.
    ///
    /// Nothing here decides whether the bytes are *right* — that is the caller comparing
    /// [`Fetched::sha256`] with the published one. What is checked here is that they are
    /// *all there*: not empty, not past the ceiling, and as many as `Content-Length` promised,
    /// so a connection that dropped at 9 of 13 MiB is reported as that rather than as a
    /// checksum mismatch.
    pub async fn download(&self, url: &str, dest: &mut dyn Write) -> Result<Fetched> {
        let failed = |cause: String, failure| {
            problem(UpgradeProblem::Download { url: url.to_owned(), cause, failure })
        };
        let response = self
            .get(url, Duration::from_secs(900))
            .await
            .map_err(|e| failed(describe(&e), failure_of(&e)))?;
        let status = response.status.as_u16();
        if status != 200 {
            return Err(failed(format!("HTTP {status}"), status_failure(status)));
        }
        let promised: Option<u64> = response.header("content-length").and_then(|v| v.parse().ok());
        let (_, _, mut body) = response.into_parts();
        let mut hasher = Sha256::new();
        let mut bytes: u64 = 0;
        while let Some(chunk) = body.next().await {
            // The head arrived and the body did not finish: the connection, not the release.
            let chunk = chunk.map_err(|e| {
                failed(
                    format!("the connection was lost after {bytes} bytes ({})", cut_detail(&e)),
                    FetchFailure::Network,
                )
            })?;
            bytes += chunk.len() as u64;
            if bytes > BINARY_CAP {
                return Err(failed(
                    format!("the download is larger than {} MiB", BINARY_CAP >> 20),
                    FetchFailure::Other,
                ));
            }
            hasher.update(&chunk);
            dest.write_all(&chunk)?;
        }
        dest.flush()?;
        match promised {
            _ if bytes == 0 => Err(failed("the download is empty".to_owned(), FetchFailure::Other)),
            Some(n) if n != bytes => Err(failed(
                format!("the download stopped at {bytes} of {n} bytes"),
                FetchFailure::Other,
            )),
            _ => Ok(Fetched { sha256: hex(&hasher.finalize()), bytes }),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Buffer a body that is expected to be small, refusing one that is not.
async fn read_capped(response: forgejo_core::http::Response, cap: usize) -> Result<Vec<u8>> {
    let (_, _, mut body) = response.into_parts();
    let mut buf = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if buf.len() + chunk.len() > cap {
            return Err(Error::new(ErrorKind::Io(std::io::Error::other(format!(
                "the response is larger than {} KiB",
                cap >> 10
            )))));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// The `message` of a GitHub error body, or nothing. Never the raw body: an HTML error page
/// from a proxy is not worth a screenful.
fn server_message(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Message {
        message: String,
    }
    serde_json::from_slice::<Message>(body).map(|m| m.message).unwrap_or_default()
}

fn with_message(status: u16, message: &str) -> String {
    match message.trim() {
        "" => format!("HTTP {status}"),
        m => format!("HTTP {status}: {m}"),
    }
}

fn status_failure(status: u16) -> FetchFailure {
    if status == 429 { FetchFailure::RateLimited } else { FetchFailure::Other }
}

/// Which bucket a transport error belongs in. The transport has already classified it; this
/// only reads the answer off the exit code it would have had.
fn failure_of(e: &Error) -> FetchFailure {
    if e.exit_code() == 6 { FetchFailure::Network } else { FetchFailure::Other }
}

/// What the transport reported for a body that stopped arriving, without the headline that says
/// so again.
fn cut_detail(e: &Error) -> String {
    match e.kind() {
        ErrorKind::BodyCut { cause, .. } => cause.clone(),
        _ => e.to_string(),
    }
}

/// A transport error in one line, with the underlying cause where the variant carries one.
///
/// The transport's own *advice* is written for a Forgejo instance and is dropped on purpose;
/// its *diagnosis* — which host, and what the TLS or socket layer said — is kept whole.
fn describe(e: &Error) -> String {
    let detail = match e.kind() {
        ErrorKind::Connect { cause, .. }
        | ErrorKind::Tls { cause, .. }
        | ErrorKind::BodyCut { cause, .. }
        | ErrorKind::Proxy { cause, .. } => Some(cause.as_str()),
        _ => None,
    };
    match detail.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => format!("{e} ({d})"),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;

    const API: &str = "https://api.example.test/releases";

    fn release(tag: &str, draft: bool, prerelease: bool) -> String {
        format!(
            r#"{{"url":"https://api.github.com/repos/perfectra1n/fjo/releases/1","tag_name":"{tag}","name":"{tag}","draft":{draft},"prerelease":{prerelease},"assets":[{{"name":"x","size":1}}]}}"#
        )
    }

    fn list(entries: &[String]) -> Vec<u8> {
        format!("[{}]", entries.join(",")).into_bytes()
    }

    fn upgrade_problem(e: &Error) -> &UpgradeProblem {
        match e.kind() {
            ErrorKind::Upgrade(p) => p,
            other => panic!("expected an upgrade problem, got {other:?}"),
        }
    }

    /// Bug this prevents: installing gea. This repository's release list holds `gea-v0.2.3` and
    /// `gea-v0.2.4`; here one is both the first entry and the highest number in the list.
    #[test]
    fn a_gea_release_is_never_chosen_however_new_it_is() {
        let body = list(&[
            release("gea-v9.9.9", false, false),
            release("v0.3.4", false, false),
            release("gea-v0.2.4", false, false),
            release("v0.3.3", false, false),
        ]);
        assert_eq!(newest(&body, API).unwrap().to_string(), "0.3.4");
    }

    #[test]
    fn drafts_and_prereleases_are_skipped() {
        let body = list(&[
            release("v0.5.0", true, false),
            release("v0.4.0", false, true),
            release("v0.3.5", false, false),
            release("v0.3.4", false, false),
        ]);
        assert_eq!(newest(&body, API).unwrap().to_string(), "0.3.5");

        let body = list(&[release("v0.5.0", true, false), release("v0.3.5", false, false)]);
        assert_eq!(newest(&body, API).unwrap().to_string(), "0.3.5");
    }

    /// Bug this prevents: `fjo upgrade` moving backwards. GitHub lists by creation date, so a
    /// patch release for an older line sits above a newer version.
    #[test]
    fn the_highest_version_wins_not_the_first_listed() {
        let body = list(&[
            release("v0.2.9", false, false),
            release("v0.10.0", false, false),
            release("v0.9.0", false, false),
        ]);
        assert_eq!(newest(&body, API).unwrap().to_string(), "0.10.0");
    }

    /// Bug this prevents: a broken check reported as "up to date". An empty list, a list with
    /// nothing of fjo's in it, and a body that is not a list are all errors.
    #[test]
    fn an_empty_or_unreadable_list_is_an_error_never_up_to_date() {
        let e = newest(b"[]", API).unwrap_err();
        assert!(
            matches!(upgrade_problem(&e), UpgradeProblem::NoRelease { listed: 0, .. }),
            "{e:?}"
        );

        let only_gea = list(&[release("gea-v0.2.4", false, false), release("v1.0.0", true, false)]);
        let e = newest(&only_gea, API).unwrap_err();
        assert!(
            matches!(upgrade_problem(&e), UpgradeProblem::NoRelease { listed: 2, .. }),
            "{e:?}"
        );

        for garbage in [
            &b"<html>502 Bad Gateway</html>"[..],
            b"",
            b"{\"message\":\"Not Found\"}",
            b"[{\"id\":1}]",
        ] {
            let e = newest(garbage, API).unwrap_err();
            let UpgradeProblem::ReleaseList { failure, url, .. } = upgrade_problem(&e) else {
                panic!("{e:?}")
            };
            assert_eq!(*failure, FetchFailure::Other);
            assert_eq!(url, API);
        }
    }

    /// Both published formats: `shasum -a 256` output, and the bare hash the Windows job writes.
    #[test]
    fn both_published_checksum_formats_parse() {
        let hash = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let shasum = format!("{hash}  fjo-v0.3.5-x86_64-unknown-linux-gnu\n");
        assert_eq!(parse_checksum(&shasum).as_deref(), Some(hash));
        assert_eq!(parse_checksum(&format!("{hash}\n")).as_deref(), Some(hash));
        assert_eq!(parse_checksum(&format!("{hash}\r\n")).as_deref(), Some(hash));
        assert_eq!(parse_checksum(hash).as_deref(), Some(hash));
        // certutil prints upper case on some Windows versions; the comparison is on lower.
        assert_eq!(parse_checksum(&hash.to_ascii_uppercase()).as_deref(), Some(hash));
        assert_eq!(parse_checksum(&format!("{hash} *fjo.exe")).as_deref(), Some(hash));
    }

    /// Bug this prevents: an error page served with a 200 being accepted as a checksum, after
    /// which every download "mismatches" for a reason nobody can see.
    #[test]
    fn something_that_is_not_a_sha256_is_not_a_checksum() {
        for bad in [
            "",
            "\n",
            "<html>",
            "Not Found",
            "abc123  file",
            &"g".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            assert_eq!(parse_checksum(bad), None, "{bad:?}");
        }
    }

    fn source<'a>(t: &'a FakeTransport, e: &'a Endpoints) -> Source<'a> {
        Source { transport: t, endpoints: e, debug: false }
    }

    fn endpoints() -> Endpoints {
        Endpoints {
            api: API.to_owned(),
            download: "https://dl.example.test/download".to_owned(),
            overridden: false,
        }
    }

    fn block<T>(f: impl std::future::Future<Output = T>) -> T {
        crate::runtime::block_on_value(f)
    }

    /// Bug this prevents: a credential reaching github.com. Nothing but `Accept` is set here,
    /// and the transport underneath has no token to add.
    #[test]
    fn requests_carry_no_credentials() {
        let t = FakeTransport::new().on(
            Method::GET,
            "/releases",
            Canned::json(200, String::from_utf8(list(&[release("v0.3.5", false, false)])).unwrap()),
        );
        let e = endpoints();
        assert_eq!(block(source(&t, &e).latest()).unwrap().to_string(), "0.3.5");
        let calls = t.calls();
        assert_eq!(calls.len(), 1);
        let names: Vec<&str> = calls[0].headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["accept"], "only Accept may be set by this module");
    }

    /// GitHub's unauthenticated limit answers 403 with `x-ratelimit-remaining: 0`. That has to
    /// read as "wait or name a version" (exit 8), not as a permission problem.
    #[test]
    fn a_rate_limited_list_is_reported_as_that() {
        let t = FakeTransport::new().on(
            Method::GET,
            "/releases",
            Canned::json(403, r#"{"message":"API rate limit exceeded for 203.0.113.7."}"#)
                .with_header("x-ratelimit-remaining", "0"),
        );
        let e = endpoints();
        let err = block(source(&t, &e).latest()).unwrap_err();
        let UpgradeProblem::ReleaseList { failure, cause, .. } = upgrade_problem(&err) else {
            panic!("{err:?}")
        };
        assert_eq!(*failure, FetchFailure::RateLimited);
        assert!(cause.contains("API rate limit exceeded"), "the server's words are kept: {cause}");
        assert_eq!(err.exit_code(), 8);

        // A 403 that is not the rate limit, and a 500, are failures of the ordinary kind.
        for status in [403, 500] {
            let t = FakeTransport::new().on(Method::GET, "/releases", Canned::text(status, "nope"));
            let err = block(source(&t, &e).latest()).unwrap_err();
            let UpgradeProblem::ReleaseList { failure, cause, .. } = upgrade_problem(&err) else {
                panic!("{err:?}")
            };
            assert_eq!(*failure, FetchFailure::Other, "{status}");
            assert_eq!(cause, &format!("HTTP {status}"));
        }
    }

    const TRIPLE: &str = "x86_64-unknown-linux-gnu";

    /// Every release up to v0.3.4 has archives and no bare binary. That must be explained, with
    /// the directory to hand the installer, rather than reported as a 404.
    #[test]
    fn a_release_with_only_archives_is_reported_as_predating_self_update() {
        let t = FakeTransport::new()
            .on(
                Method::GET,
                "/download/v0.3.4/fjo-v0.3.4-x86_64-unknown-linux-gnu.sha256",
                Canned::text(404, "Not Found"),
            )
            .on(
                Method::GET,
                "/download/v0.3.4/fjo-v0.3.4-x86_64-unknown-linux-gnu.tar.gz.sha256",
                Canned::text(200, "aa  x"),
            );
        let e = endpoints();
        let dir = std::path::Path::new("/opt/bin");
        let err = block(source(&t, &e).published_checksum("v0.3.4", TRIPLE, dir)).unwrap_err();
        assert_eq!(
            upgrade_problem(&err),
            &UpgradeProblem::PredatesSelfUpdate {
                tag: "v0.3.4".into(),
                target: TRIPLE.into(),
                install_dir: dir.to_path_buf(),
            }
        );
    }

    #[test]
    fn a_release_with_neither_asset_does_not_exist() {
        let t = FakeTransport::new().fallback(Canned::text(404, "Not Found"));
        let e = endpoints();
        let err =
            block(source(&t, &e).published_checksum("v9.9.9", TRIPLE, std::path::Path::new("/x")))
                .unwrap_err();
        assert_eq!(
            upgrade_problem(&err),
            &UpgradeProblem::NoSuchRelease { tag: "v9.9.9".into(), target: TRIPLE.into() }
        );
    }

    #[test]
    fn a_download_is_hashed_as_it_is_written() {
        let t = FakeTransport::new().on(
            Method::GET,
            "/download/v1/x",
            Canned::bytes(200, "application/octet-stream", &b"test"[..]),
        );
        let e = endpoints();
        let mut out = Vec::new();
        let got = block(source(&t, &e).download("https://dl.example.test/download/v1/x", &mut out))
            .unwrap();
        assert_eq!(out, b"test");
        assert_eq!(got.bytes, 4);
        // sha256("test")
        assert_eq!(got.sha256, "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08");
    }

    /// The size check: a body shorter than `Content-Length` is a truncated download and says so,
    /// and an empty 200 is not a binary.
    #[test]
    fn a_truncated_or_empty_download_is_refused_by_size() {
        let e = endpoints();
        let url = "https://dl.example.test/download/v1/x";
        let t = FakeTransport::new().on(
            Method::GET,
            "/download/v1/x",
            Canned::bytes(200, "application/octet-stream", &b"only nine"[..])
                .with_header("content-length", "13000000"),
        );
        let err = block(source(&t, &e).download(url, &mut Vec::new())).unwrap_err();
        let UpgradeProblem::Download { cause, .. } = upgrade_problem(&err) else {
            panic!("{err:?}")
        };
        assert_eq!(cause, "the download stopped at 9 of 13000000 bytes");

        let t = FakeTransport::new().on(Method::GET, "/download/v1/x", Canned::new(200));
        let err = block(source(&t, &e).download(url, &mut Vec::new())).unwrap_err();
        let UpgradeProblem::Download { cause, .. } = upgrade_problem(&err) else {
            panic!("{err:?}")
        };
        assert_eq!(cause, "the download is empty");

        let t = FakeTransport::new().on(
            Method::GET,
            "/download/v1/x",
            Canned::text(502, "bad gateway"),
        );
        let err = block(source(&t, &e).download(url, &mut Vec::new())).unwrap_err();
        let UpgradeProblem::Download { cause, .. } = upgrade_problem(&err) else {
            panic!("{err:?}")
        };
        assert_eq!(cause, "HTTP 502");
    }

    /// The override is a pair, and it is marked: a caller can always tell it is in effect.
    #[test]
    #[cfg(debug_assertions)]
    fn the_test_override_needs_both_urls_and_marks_itself() {
        let both = |k: &str| match k {
            API_OVERRIDE => Some("http://127.0.0.1:9/api".to_owned()),
            DOWNLOAD_OVERRIDE => Some("http://127.0.0.1:9/dl/".to_owned()),
            _ => None,
        };
        let e = Endpoints::from_test_env(both).unwrap();
        assert!(e.overridden);
        assert_eq!(e.asset_url("v1", "x"), "http://127.0.0.1:9/dl/v1/x");

        let one = |k: &str| (k == API_OVERRIDE).then(|| "http://127.0.0.1:9/api".to_owned());
        assert_eq!(Endpoints::from_test_env(one), None);
        assert_eq!(Endpoints::from_test_env(|_| Some("  ".to_owned())), None);
        assert!(!Endpoints::official().overridden);
        assert!(
            Endpoints::official()
                .api
                .starts_with("https://api.github.com/repos/perfectra1n/fjo/releases")
        );
    }
}
