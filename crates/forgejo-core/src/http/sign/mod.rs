//! Signed API requests: HTTP signatures (draft-cavage) made with an SSH key, which Forgejo accepts
//! in place of a token.
//!
//! # What Forgejo checks (`services/auth/method/httpsign.go`)
//!
//! The `Signature` header is read by `httpsig.NewVerifier`; its `keyId` is the key's `SHA256:`
//! fingerprint, looked up among the SSH keys of every account (no "verified" flag is needed). Only
//! `ssh-ed25519` (as ED25519) and `ssh-rsa` (as RSA-SHA256 or RSA-SHA512) keys verify; ECDSA never
//! does. The API's auth group (`routers/api/shared/middleware.go`) runs OAuth2, then HTTP
//! signatures, then tokens, so a request that carries `Signature` and no token reaches the check.
//!
//! A signature that does not verify is no error: the request goes on as nobody's. So a login is
//! checked with `GET /user`, which nobody has, and never with something public. Forgejo reads
//! signatures on `/api/v1` alone: its web routes and its package registries do not, so nothing
//! else is signed.
//!
//! # What is signed, and what Forgejo makes of it (`github.com/42wim/httpsig` v1.2, `verifying.go`)
//!
//! The verifier rebuilds the signing string from whichever headers the `headers` parameter
//! lists, so the client chooses what is covered. fjo signs the strongest set Forgejo can rebuild:
//! `(request-target) (created) (expires) host`, plus `digest` when the body is buffered.
//!
//! * `(request-target)` is `<method> <r.URL.Path>[?<r.URL.RawQuery>]` as the *server* sees the
//!   request: Go's `URL.Path` is percent-decoded, and the sub-path an instance is served under is
//!   gone, taken off by the reverse proxy that puts it there (Forgejo itself serves only `/`). So
//!   the path signed is the decoded path with the instance's sub-path removed. A proxy that
//!   rewrites the path some other way makes every signature fail.
//! * `host` is the `Host` header as it arrived (`r.Host`), and nothing compares that with the
//!   instance's own address (`ROOT_URL`): it does **not** bind the signature to one instance. A
//!   proxy in front of Forgejo must pass `Host` through unchanged (nginx's default
//!   `proxy_set_header Host $proxy_host` does not: set it to `$host`).
//! * `digest` is the SHA-512 of the body. Forgejo signs over the header's *value* but never
//!   compares it with the body, so it protects nothing: whoever has the request can send another
//!   body with it. It is for a proxy that does compare.
//!   A streamed body (an upload, a multipart form) is signed without one.
//! * `(created)` and `(expires)` (ten seconds later) limit replay: the verifier refuses a
//!   `created` more than ten seconds in the future and an `expires` more than ten seconds in the
//!   past, so a captured signature works for at most about twenty seconds, for the same method,
//!   path and query, with any body. One made too slowly is made again, and an answer whose `Date`
//!   shows a clock too far off is an error (`check_clock`): neither is an answer to a login.
//! * `sudo` and `x-forgejo-otp` are covered whenever they are sent, since they change who the
//!   request acts as. One that was not sent can be added on the way: the verifier rebuilds only
//!   what `headers` lists, and Forgejo's `Sudo` (`routers/api/v1/api.go`) is not among it.
//!
//! # What a server can do with a signature it is sent
//!
//! Pass it on, with the `Host` it came with, to any other Forgejo that has the same key on an
//! account, and act there as that account for that one method, path and query, with a body of its
//! own. Where the account is a site administrator's, it can add a `Sudo` and act as anyone.
//! (`live_httpsig.rs` does both to a real one.) So fjo lets no server choose a path or query that is signed: a redirect
//! is signed only when it asks for the same again ([`super::transport`]), and a page is asked for
//! by number, never by the address a `Link` header gives. What is left is the requests the user
//! makes themselves, which is why a login says to use a key that is on one instance only.
//!
//! The transport makes the signature as it sends the request (`signed_headers`), so a retry
//! and each redirect on the instance get one of their own, and nothing before the wire holds it.
//!
//! SSH certificates (`x-ssh-certificate`, which needs `SSH_TRUSTED_USER_CA_KEYS` on the server)
//! are not supported yet.

pub mod agent;
pub mod key;

use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use http::header::HOST;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use jiff::Timestamp;
use reqwest::Url;
use sha2::{Digest as _, Sha512};

use super::auth::{OTP_HEADER, SUDO_HEADER};
use super::instance::InstanceRoot;
use super::transport::{HttpRequest, OutBody};
use crate::error::{Error, ErrorKind, Result, SignFailure, local_failure, usage};
use crate::http::base64;

pub use agent::AgentSigner;
pub use key::FileSigner;

/// How long a signature is good for.
const EXPIRES_IN_SECS: i64 = 10;

/// How old a signature may be when it is made: one an agent's user took longer to confirm is made
/// again, since Forgejo might take it no more and go on without a login.
const FRESH_SECS: i64 = 5;

/// How often a signature that came too late is asked for.
const ATTEMPTS: usize = 3;

/// How far apart the two clocks may be: see [`check_clock`].
const SKEW_SECS: i64 = 10;

/// Something that signs bytes as an SSH key would, for HTTP signatures.
pub trait SshSigner: Send + Sync {
    /// The key's `SHA256:` fingerprint, which Forgejo looks the key up by.
    fn key_id(&self) -> &KeyId;
    /// The raw signature over `data` (not the SSH wire wrapping).
    fn sign(&self, data: &[u8]) -> Result<Vec<u8>>;
}

/// An SSH key's `SHA256:<base64>` fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(String);

impl KeyId {
    /// A fingerprint as typed: it must start `SHA256:`.
    pub fn parse(text: &str) -> Result<Self> {
        let t = text.trim();
        match t.strip_prefix("SHA256:") {
            Some(rest) if !rest.is_empty() => Ok(Self(t.to_owned())),
            _ => Err(usage(format!(
                "{t:?} is not a key fingerprint; expected SHA256:… as `ssh-add -l` prints it"
            ))),
        }
    }

    pub(crate) fn of(public: &ssh_key::PublicKey) -> Self {
        Self(public.fingerprint(ssh_key::HashAlg::Sha256).to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl serde::Serialize for KeyId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for KeyId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// The signer of a login whose key cannot be used: every request to the API fails with the
/// reason, so nothing goes out as nobody's and comes back with less than the login would see. A
/// command that asks the API nothing still runs.
pub struct UnusableKey {
    pub key_id: KeyId,
    pub host: String,
    /// The key as the error names it.
    pub key: String,
    pub failure: SignFailure,
}

impl SshSigner for UnusableKey {
    fn key_id(&self) -> &KeyId {
        &self.key_id
    }

    fn sign(&self, _: &[u8]) -> Result<Vec<u8>> {
        Err(Error::new(ErrorKind::SshSigning {
            host: self.host.clone(),
            key: self.key.clone(),
            failure: self.failure.clone(),
        }))
    }
}

/// What a request looks like to the signer.
#[derive(Debug, Clone)]
struct SignTarget {
    method: Method,
    /// `(request-target)`'s path and query as the server sees them: see [`request_target`].
    path_and_query: String,
    /// The `Host` header the request carries: `host[:port]`, the port only when not the
    /// scheme's default.
    host: String,
    body: BodyForDigest,
}

/// The body, when it can be digested.
#[derive(Debug, Clone)]
enum BodyForDigest {
    None,
    Buffered(Bytes),
    /// Streamed from a file or stdin: signed without a digest.
    Streamed,
}

/// The API every signature is for, below an instance's root.
const API: &str = "/api/v1/";

/// `req`'s headers with the signature for its own method, URL and body added, and the `Digest`
/// of a buffered body, and when it was signed. Unchanged when `req` is not for its instance's API, which is all Forgejo
/// reads a signature on.
///
/// Signing can take a while (ssh-agent may ask its user first), so it is done off the runtime's
/// threads.
pub(crate) async fn signed_headers(
    signer: &Arc<dyn SshSigner>,
    req: &HttpRequest,
) -> Result<(HeaderMap, Option<Timestamp>)> {
    let mut headers = req.headers.clone();
    let root = req.instance.clone().unwrap_or_else(|| InstanceRoot::of_origin(&req.url));
    let Some((host, path_and_query)) = request_target(&req.url, &root) else {
        return Ok((headers, None));
    };
    // Forgejo verifies the `Host` that arrives, and takes a signature over another one as none.
    if headers.get(HOST).is_some_and(|sent| sent.as_bytes() != host.as_bytes()) {
        return Err(usage(format!(
            "this login signs its requests with an SSH key, for the host they are sent to, \
             {host}: leave out the Host header"
        ))
        .unsent());
    }
    let (signer, method) = (Arc::clone(signer), req.method.clone());
    let body = match &req.body {
        OutBody::Bytes { data, .. } => BodyForDigest::Buffered(data.clone()),
        OutBody::Stream { .. } | OutBody::Multipart { .. } => BodyForDigest::Streamed,
        OutBody::Empty => BodyForDigest::None,
    };
    let sign = move || {
        let target = SignTarget { method, path_and_query, host, body };
        let created = sign_fresh(signer.as_ref(), &target, Timestamp::now, &mut headers)?;
        Ok((headers, Some(created)))
    };
    tokio::task::spawn_blocking(sign)
        .await
        .map_err(|e| local_failure("the request could not be signed", e))?
        .map_err(Error::unsent)
}

/// [`sign_request`] at a time `clock` says, again when making it took longer than [`FRESH_SECS`].
/// Returns the time that was signed.
fn sign_fresh(
    signer: &dyn SshSigner,
    target: &SignTarget,
    clock: impl Fn() -> Timestamp,
    headers: &mut HeaderMap,
) -> Result<Timestamp> {
    for _ in 0..ATTEMPTS {
        let now = clock();
        sign_request(signer, target, now, headers)?;
        if clock().as_second() - now.as_second() <= FRESH_SECS {
            return Ok(now);
        }
    }
    Err(Error::new(ErrorKind::SshSigning {
        host: target.host.clone(),
        key: signer.key_id().to_string(),
        failure: SignFailure::AgentTooSlow,
    }))
}

/// An error when `date`, an answer's `Date`, shows that the signature made at `created` did not
/// count, or that the next one may not: the server's clock is more than [`SKEW_SECS`] from this
/// machine's, at `now`. Forgejo says nothing of a signature it does not take, and an empty list
/// for nobody reads like an empty list.
///
/// The server wrote the date between the two times, however long it took to answer, so a date
/// inside them (or no date) proves nothing.
pub(crate) fn check_clock(
    host: &str,
    date: Option<&HeaderValue>,
    created: Timestamp,
    now: Timestamp,
) -> Result<()> {
    let Some(at) = date.and_then(|d| d.to_str().ok()).and_then(super::retry::http_date) else {
        return Ok(());
    };
    let (behind, ahead) = (at.as_second() - created.as_second(), at.as_second() - now.as_second());
    let ahead_secs = if behind < -SKEW_SECS {
        behind
    } else if ahead > SKEW_SECS {
        ahead
    } else {
        return Ok(());
    };
    Err(Error::new(ErrorKind::SignatureClock { host: host.to_owned(), ahead_secs }))
}

/// What the server will rebuild for `host` and `(request-target)`, for `url` on the instance at
/// `root`: the `Host` header, and the percent-decoded path below the root, then `?` and the raw
/// query. See the module docs. `None` when it is not a URL of that instance's API.
fn request_target(url: &Url, root: &InstanceRoot) -> Option<(String, String)> {
    if !root.contains(url) {
        return None;
    }
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str()?),
        None => url.host_str()?.to_owned(),
    };
    let below = root.path_below(url);
    let (path, query) = below.split_once('?').map_or((&*below, None), |(p, q)| (p, Some(q)));
    let mut target = percent_decode(path);
    if !target.starts_with(API) {
        return None;
    }
    if let Some(query) = query {
        target.push('?');
        target.push_str(query);
    }
    Some((host, target))
}

/// `%XX` decoded, as Go's `url.PathUnescape` reads a path (`+` stays `+`). A malformed escape is
/// kept as written; bytes that are not UTF-8 become U+FFFD, which no Forgejo route name holds.
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Add `Signature` (and `Digest` for a buffered body) to `headers`; created = `now`, expires
/// ten seconds later.
fn sign_request(
    signer: &dyn SshSigner,
    target: &SignTarget,
    now: Timestamp,
    headers: &mut HeaderMap,
) -> Result<()> {
    let created = now.as_second();
    let expires = created + EXPIRES_IN_SECS;
    // Besides the request line and the host: the headers that change what a request does or
    // who it acts as, whenever they are present (`Sudo`, `X-Forgejo-OTP`), and the digest.
    let mut covered: Vec<(&'static str, String)> = Vec::new();
    for name in [SUDO_HEADER, OTP_HEADER] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            covered.push((name, v.trim().to_owned()));
        }
    }
    if let BodyForDigest::Buffered(bytes) = &target.body {
        covered.push((DIGEST, format!("SHA-512={}", base64::encode(Sha512::digest(bytes)))));
    }
    let text = signing_string(target, created, expires, &covered);
    let signature = base64::encode(signer.sign(text.as_bytes())?);
    let mut names = String::from("(request-target) (created) (expires) host");
    for (name, _) in &covered {
        names.push(' ');
        names.push_str(name);
    }
    let value = format!(
        "keyId=\"{}\",algorithm=\"hs2019\",created={created},expires={expires},headers=\"{names}\",signature=\"{signature}\"",
        signer.key_id()
    );
    if let Some((_, d)) = covered.iter().find(|(n, _)| *n == DIGEST) {
        headers.insert(HeaderName::from_static(DIGEST), header_value(d)?);
    }
    let mut v = header_value(&value)?;
    v.set_sensitive(true);
    headers.insert(HeaderName::from_static("signature"), v);
    Ok(())
}

const DIGEST: &str = "digest";

fn header_value(text: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(text)
        .map_err(|_| usage("a request path cannot be signed: it is not ASCII"))
}

/// The signing string, separate so it is testable byte for byte: the request line, the
/// timestamps, the host, then each `covered` header as `name: value`.
fn signing_string(
    target: &SignTarget,
    created: i64,
    expires: i64,
    covered: &[(&str, String)],
) -> String {
    let mut lines = vec![
        format!(
            "(request-target): {} {}",
            target.method.as_str().to_ascii_lowercase(),
            target.path_and_query
        ),
        format!("(created): {created}"),
        format!("(expires): {expires}"),
        format!("host: {}", target.host),
    ];
    lines.extend(covered.iter().map(|(name, value)| format!("{name}: {value}")));
    lines.join("\n")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fixed ed25519 key, for signing tests that need no file.
    pub(crate) fn test_signer() -> FileSigner {
        FileSigner::from_keypair(ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]))
    }

    /// Check a request signed by [`test_signer`] as Forgejo would: rebuild the string from the
    /// headers the signature lists, for `request_target` as the server routes it, and verify it.
    pub(crate) fn verify<'a>(request_target: &str, header: impl Fn(&str) -> Option<&'a str>) {
        use signature::Verifier as _;
        let value = header("signature").expect("signed");
        let param = |name: &str| {
            let rest = value.split_once(&format!("{name}=")).expect(name).1;
            let rest = rest.strip_prefix('"').unwrap_or(rest);
            rest.split(['"', ',']).next().unwrap_or_default().to_owned()
        };
        let lines: Vec<String> = param("headers")
            .split(' ')
            .map(|name| match name {
                "(request-target)" => format!("{name}: {request_target}"),
                "(created)" => format!("{name}: {}", param("created")),
                "(expires)" => format!("{name}: {}", param("expires")),
                _ => format!("{name}: {}", header(name).expect(name)),
            })
            .collect();
        let raw = base64::decode(&param(",signature")).expect("base64");
        let sig = ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, raw).unwrap();
        let signer = test_signer();
        let ok = signer.public().key_data().verify(lines.join("\n").as_bytes(), &sig);
        assert!(ok.is_ok(), "does not verify over {lines:?}");
    }

    fn target(method: Method, body: BodyForDigest) -> SignTarget {
        SignTarget {
            method,
            path_and_query: "/api/v1/user/repos?limit=1".to_owned(),
            host: "h:3000".to_owned(),
            body,
        }
    }

    #[test]
    fn the_signing_string_is_the_one_forgejo_rebuilds() {
        let s = signing_string(
            &target(Method::POST, BodyForDigest::None),
            100,
            110,
            &[("digest", "SHA-512=abc".to_owned())],
        );
        assert_eq!(
            s,
            "(request-target): post /api/v1/user/repos?limit=1\n(created): 100\n(expires): 110\nhost: h:3000\ndigest: SHA-512=abc"
        );
    }

    /// Bug this prevents: a signature whose use the agent's user took a while to confirm sent all
    /// the same. Forgejo takes it no more and answers as to nobody, which looks like success.
    #[test]
    fn a_signature_that_took_too_long_is_made_again() {
        let signed = |takes: &'static [i64]| {
            let (asked, time) = (std::cell::Cell::new(0), std::cell::Cell::new(1_000));
            let clock = || {
                // Called before and after each signature.
                let n = asked.replace(asked.get() + 1);
                if n % 2 == 1 {
                    time.set(time.get() + takes[n / 2]);
                }
                Timestamp::from_second(time.get()).unwrap()
            };
            let mut h = HeaderMap::new();
            let created = sign_fresh(
                &test_signer(),
                &target(Method::GET, BodyForDigest::None),
                clock,
                &mut h,
            );
            created.map(|at| {
                let sig = h.get("signature").unwrap().to_str().unwrap();
                assert!(sig.contains(&format!("created={},", at.as_second())), "{sig}");
                at.as_second()
            })
        };
        assert_eq!(signed(&[5]).unwrap(), 1_000);
        assert_eq!(signed(&[6, 1]).unwrap(), 1_006);
        let e = signed(&[6, 60, 7]).unwrap_err();
        let ErrorKind::SshSigning { failure, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(*failure, SignFailure::AgentTooSlow);
    }

    /// Bug this prevents: an answer to a request whose signature did not count used as the
    /// account's, and a slow answer taken for a clock that is off.
    #[test]
    fn a_clock_too_far_off_is_told_from_a_slow_answer() {
        let at = |s: i64| Timestamp::from_second(1_445_412_480 + s).unwrap();
        // The answer to a request signed at 0 came at 60.
        for (date, off) in [
            ("Wed, 21 Oct 2015 07:28:00 GMT", None),
            ("Wed, 21 Oct 2015 07:27:50 GMT", None),
            ("Wed, 21 Oct 2015 07:29:10 GMT", None),
            ("Wed, 21 Oct 2015 07:27:49 GMT", Some(-11)),
            ("Wed, 21 Oct 2015 07:29:11 GMT", Some(11)),
            ("Wed, 21 Oct 2015 08:29:00 GMT", Some(3_600)),
            ("yesterday", None),
        ] {
            let header = HeaderValue::from_str(date).unwrap();
            let found = check_clock("h", Some(&header), at(0), at(60)).err().map(|e| {
                assert_eq!(e.exit_code(), 4);
                match e.kind() {
                    ErrorKind::SignatureClock { ahead_secs, .. } => *ahead_secs,
                    other => panic!("{other:?}"),
                }
            });
            assert_eq!(found, off, "{date}");
        }
        assert!(check_clock("h", None, at(0), at(60)).is_ok());
    }

    #[test]
    fn digest_only_for_buffered_bodies() {
        let now = jiff::Timestamp::from_second(1_000).unwrap();
        for (body, digested) in [
            (BodyForDigest::Buffered(Bytes::from_static(b"{}")), true),
            (BodyForDigest::Streamed, false),
            (BodyForDigest::None, false),
        ] {
            let (mut h, sent) = (HeaderMap::new(), format!("{body:?}"));
            sign_request(&test_signer(), &target(Method::GET, body), now, &mut h).unwrap();
            assert_eq!(h.contains_key("digest"), digested, "{sent}");
            let sig = h.get("signature").unwrap().to_str().unwrap();
            assert!(sig.contains("created=1000,expires=1010"), "{sig}");
            assert_eq!(sig.contains(" digest\""), digested, "{sig}");
            assert!(sig.contains("(expires) host"), "the host is covered: {sig}");
            assert!(sig.starts_with("keyId=\"SHA256:"), "{sig}");
        }
        let mut h = HeaderMap::new();
        sign_request(
            &test_signer(),
            &target(Method::GET, BodyForDigest::Buffered(Bytes::from_static(b"{}"))),
            now,
            &mut h,
        )
        .unwrap();
        // SHA-512 of "{}".
        assert_eq!(
            h.get("digest").unwrap(),
            "SHA-512=J8dGcK23UHX60FjVzq97IMTneGyDuuijL2Jvl4KvNMmjPCBG72D9Knh403jin+yFGAa72aZ4ePOp8c2kgwdj/Q=="
        );
    }

    #[test]
    fn ed25519_signature_verifies_with_the_public_key() {
        use signature::Verifier as _;
        let signer = test_signer();
        let t = target(Method::GET, BodyForDigest::None);
        let raw = signer.sign(signing_string(&t, 5, 15, &[]).as_bytes()).unwrap();
        let sig = ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, raw).unwrap();
        signer.public().key_data().verify(signing_string(&t, 5, 15, &[]).as_bytes(), &sig).unwrap();
        assert!(signer.public().key_data().verify(b"something else", &sig).is_err());
    }

    /// Bug this prevents: signing the path as sent when Forgejo verifies the path it routes: Go's
    /// decoded `URL.Path`, below the sub-path the instance is served under. Either difference is
    /// a signature the server does not accept for any file name with a space, or on any instance
    /// under a sub-path.
    #[test]
    fn the_request_target_is_what_the_server_routes() {
        let t = |url: &str, root: &str| {
            request_target(&Url::parse(url).unwrap(), &InstanceRoot::parse(root).unwrap())
        };
        let ok = |url: &str, root: &str| t(url, root).expect("an API address");
        assert_eq!(
            ok("https://h:3000/forgejo/api/v1/x?a=b%20c#f", "https://h:3000/forgejo"),
            ("h:3000".to_owned(), "/api/v1/x?a=b%20c".to_owned())
        );
        assert_eq!(
            ok("https://h/api/v1/repos/o/r/contents/a%20b.md", "https://h"),
            ("h".to_owned(), "/api/v1/repos/o/r/contents/a b.md".to_owned())
        );
        assert_eq!(ok("https://h:443/api/v1/user", "https://h").0, "h", "a default port");
        assert_eq!(ok("http://[::1]:8080/api/v1/user", "http://[::1]:8080").0, "[::1]:8080");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
        // What takes no signature is not given one: the web routes, the package registries,
        // another instance on the address.
        for url in [
            "https://h/forgejo/attachments/1",
            "https://h/forgejo/api/packages/o/generic/p/1/f",
            "https://h/forgejo2/api/v1/user",
            "https://h/api/v1/user",
            "https://other/forgejo/api/v1/user",
        ] {
            assert_eq!(t(url, "https://h/forgejo"), None, "{url}");
        }
    }

    #[test]
    fn a_fingerprint_must_be_sha256() {
        assert!(KeyId::parse("SHA256:abc").is_ok());
        assert_eq!(KeyId::parse("MD5:ab:cd").unwrap_err().exit_code(), 2);
    }

    /// Bug this prevents: `Sudo` (who the request acts as) and `X-Forgejo-OTP` sent but not
    /// signed, so a captured signature could be replayed as another user.
    #[test]
    fn sudo_and_the_otp_are_covered_when_present() {
        let now = jiff::Timestamp::from_second(1_000).unwrap();
        let mut h = HeaderMap::new();
        h.insert("sudo", HeaderValue::from_static("someone"));
        h.insert("x-forgejo-otp", HeaderValue::from_static("123456"));
        sign_request(&test_signer(), &target(Method::GET, BodyForDigest::None), now, &mut h)
            .unwrap();
        let sig = h.get("signature").unwrap().to_str().unwrap();
        assert!(
            sig.contains(
                "headers=\"(request-target) (created) (expires) host sudo x-forgejo-otp\""
            ),
            "{sig}"
        );
        let text = signing_string(
            &target(Method::GET, BodyForDigest::None),
            1_000,
            1_010,
            &[("sudo", "someone".to_owned()), ("x-forgejo-otp", "123456".to_owned())],
        );
        assert!(text.ends_with("host: h:3000\nsudo: someone\nx-forgejo-otp: 123456"), "{text}");
    }
}
