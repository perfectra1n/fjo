//! Scrubbing credentials out of anything we might print.
//!
//! Every debug/trace path in this crate goes through here, because the failure mode is
//! catastrophic and silent: a user pastes `fjo --debug` output into a bug report and has now
//! published a token with write access to their repositories. There is no way to un-publish
//! it.
//!
//! Three things carry credentials, and all three are handled: the `Authorization`, `Sudo`, and
//! `X-FORGEJO-OTP` headers; the `?token=` / `?access_token=` query parameters that Forgejo
//! still accepts for compatibility; and `https://user:pass@host` (or `https://TOKEN@host`)
//! credentials embedded in a URL. `Sudo` is included even though it is a username rather than a secret — it names a
//! third party the operator impersonated, which does not belong in a pasted log either.
//!
//! # Two rules for a value
//!
//! Both are read off the string, never through a URL type, because they must also hold for a
//! value that does not parse. Where a value can be read two ways, the one that masks more wins,
//! unless that would hide an ordinary address of a repository:
//!
//! 1. **The query.** Everything from the first `?` or `#` is read as `name=value` pairs, and the
//!    value of every sensitive name ([`is_sensitive_query`]) is masked up to the next `&`,
//!    whatever the name's case or percent-encoding, with or without a scheme
//!    (`fjo api /repos/o/r?token=…` is one). A fragment is read the same way, for an implicit
//!    grant's `#access_token=`.
//! 2. **The userinfo.** From the start of the authority (after `scheme://`, after a leading `//`,
//!    or the value's start) to an `@`. A password may hold any of `:`, `@`, `/`, `?` and `#`, so
//!    the `@` that ends it is the **last** one, unless what stands in front of the first `/`, `?`
//!    or `#` can only be a host: one with a dot, a port or brackets, or one that a query follows.
//!    `https://h.example/src/a@b` is an address and kept; `https://u:a/b@h`, `https://Ab3/Cd4@h`
//!    and, without a scheme, `feature/a@b` are masked up to the `@`. Every URL written inside the
//!    value is read again on its own. A space ends the URL in free text ([`urls_in_text`]); where
//!    the whole value is one ([`url()`], [`argument`]) a password may hold that too, so the `@` is
//!    then the last one before the first `/`: `https://u:pa ss@h/o/r`.
//!
//! What a command line holds is looked for besides, however it can be read: see [`Typed`].

use std::borrow::Cow;
use std::ops::Range;

mod typed;

pub use typed::Typed;

/// What replaces a redacted value. Deliberately not `***` — a distinctive marker is easy to
/// grep for in a test that asserts nothing leaked.
pub const MASK: &str = "<redacted>";

/// Header names whose values must never be printed. Compared ASCII-case-insensitively, since
/// HTTP header names are case-insensitive and `http::HeaderName` lowercases while a
/// hand-assembled `Vec<(String, String)>` may not.
pub const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "sudo",
    "x-forgejo-otp",
    "x-gitea-otp",
    "cookie",
    "set-cookie",
    // An HTTP signature authenticates its request until it expires; its digest goes with it.
    "signature",
    "digest",
];

/// Query parameter names whose values must never be printed, beside every name a request body
/// would have masked ([`is_sensitive_body_key`]): `?password=` is as leaky as a form field, and
/// `-f` puts a field in the query when `--input` carries the body. See [`is_sensitive_query`].
///
/// Four are the OAuth2 flow's. `code` is the non-obvious one and the reason this list
/// is not just "things called token": an authorization code is single-use, but until it is spent
/// it is a bearer credential that anyone can exchange for a real token, and `--debug` prints the
/// URL of the very request that spends it. `client_secret` is here defensively — fjo is a public
/// client and never sends one — because a user pointing `--client-id` at a confidential
/// application would otherwise put it in a pasted log.
pub const SENSITIVE_QUERY: &[&str] = &[
    "token",
    "access_token",
    "private_token",
    "code",
    "refresh_token",
    // A presigned storage URL, which a download is redirected to: whoever has one may fetch it.
    "sig",
    "signature",
    "x-amz-security-token",
    "x-amz-signature",
    "x-goog-signature",
    "client_secret",
    "code_verifier",
];

/// Words that mark a JSON or form key as holding a secret, matched case-insensitively as
/// substrings: `password`, `new_password`, `authorization_header`, `client_secret`, …
///
/// A bare `key` is deliberately absent: an SSH or GPG *public* key is not a secret, and masking
/// it would make the preview of `fjo user ssh-key add` useless.
///
/// The list follows Forgejo's own form and API field names: the account form's `old_password`,
/// `password` and `retype`; the two-factor forms' `passcode` and scratch `token`; OAuth's
/// `client_secret`, `code_verifier` and `refresh_token`; an authentication source's
/// `bind_password` and `oauth2_secret`; a webhook's `authorization_header`.
pub const SENSITIVE_BODY_WORDS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "passcode",
    "retype",
    "secret",
    "token",
    "credential",
    "private_key",
    "privatekey",
    "api_key",
    "apikey",
    "authorization",
    "code_verifier",
    "recovery_code",
    "scratch",
];

/// Words too short to match as substrings (`otp` is in `footprint`), so matched only as a whole
/// segment of a key split on `_`, `-` and `.`: `otp`, `totp_code`, `X-Forgejo-OTP`.
pub const SENSITIVE_BODY_SEGMENTS: &[&str] = &["otp", "totp"];

/// Keys that are a secret only as they stand: an OAuth authorization `code`, where a
/// `status_code` is nothing of the kind, and `sha1`, Forgejo's name for a token's value.
pub const SENSITIVE_BODY_KEYS: &[&str] = &["code", "sha1"];

/// Last segments that make a key say something *about* a secret: `token_scope`, `token_type`.
const ABOUT_A_SECRET: &[&str] = &["scope", "scopes", "type"];

/// First segments of a setting that names a secret: `max_tokens`, `enable_password_signin_form`.
/// Such a key is a setting only while its value is one; see [`is_sensitive_body_key`].
const SETTING: &[&str] = &["max", "min", "enable", "disable", "allow", "require", "must", "has"];

/// Whether a request-body key holds a secret, given its value as text, or `None` for a value that
/// is not a single one (an array, an object). See [`SENSITIVE_BODY_WORDS`],
/// [`SENSITIVE_BODY_SEGMENTS`] and [`SENSITIVE_BODY_KEYS`].
///
/// Two kinds of key contain such a word and hold no secret. One says what kind of secret, or for
/// what (`token_scope`). The other is a switch or a limit (`enable_password_signin_form=on`,
/// `max_tokens=4096`), and is believed only when the value is a switch's or a number:
/// `enable_password=hunter2` is a password.
pub fn is_sensitive_body_key(key: &str, value: Option<&str>) -> bool {
    let key = key.to_ascii_lowercase();
    let segments = || key.split(['_', '-', '.']);
    let named = SENSITIVE_BODY_WORDS.iter().any(|w| key.contains(w))
        || segments().any(|segment| SENSITIVE_BODY_SEGMENTS.contains(&segment))
        || SENSITIVE_BODY_KEYS.contains(&&*key);
    if !named {
        return false;
    }
    let about = segments().next_back().is_some_and(|last| ABOUT_A_SECRET.contains(&last));
    let setting = segments().next().is_some_and(|first| SETTING.contains(&first))
        && value.is_some_and(|v| {
            matches!(v, "on" | "off" | "true" | "false" | "yes" | "no") || v.parse::<u32>().is_ok()
        });
    !(about || setting)
}

/// `text` with the value of every JSON field named for a secret masked, for an answer that is
/// quoted in an error: [`is_sensitive_body_key`], but for `code`, which an answer has for a number.
///
/// Read off the text, since the answers that are quoted are the ones that do not parse. A value
/// runs to its closing quote, or to the end of the text where that is missing; one that is no
/// string to the next `,`, `}` or `]`; a list to its `]`. The fields of an object are read on
/// their own.
pub fn secrets_in_json(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut kept = 0;
    let mut at = 0;
    while let Some(open) = text[at..].find('"').map(|i| at + i) {
        let key_end = string_end(text, open);
        at = key_end;
        let key = text[open + 1..key_end].trim_end_matches('"');
        let rest = text[key_end..].trim_start();
        let Some(value) = rest.strip_prefix(':').map(str::trim_start) else { continue };
        let start = text.len() - value.len();
        let end = match value.as_bytes().first() {
            Some(b'"') => string_end(text, start),
            Some(b'[') => list_end(text, start),
            Some(b'{') | None => continue,
            Some(_) => text[start..].find([',', '}', ']']).map_or(text.len(), |i| start + i),
        };
        let bare = text[start..end].trim().trim_matches('"');
        let secret = !key.eq_ignore_ascii_case("code") && is_sensitive_body_key(key, Some(bare));
        if !secret || bare.is_empty() || bare == "null" {
            continue;
        }
        out.push_str(&text[kept..start]);
        out.push_str(MASK);
        kept = end;
        at = end;
    }
    if kept == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[kept..]);
    Cow::Owned(out)
}

/// The end of the JSON list that opens at `open`: past its closing bracket, or the end of the text.
fn list_end(text: &str, open: usize) -> usize {
    let (mut at, mut depth) = (open, 0usize);
    while let Some(i) = text[at..].find(['[', ']', '"']).map(|i| at + i) {
        at = i + 1;
        match text.as_bytes()[i] {
            b'"' => at = string_end(text, i),
            b'[' => depth += 1,
            _ if depth <= 1 => return at,
            _ => depth -= 1,
        }
    }
    text.len()
}

/// The end of the JSON string whose opening quote is at `open`: past its closing quote, or the
/// end of the text.
fn string_end(text: &str, open: usize) -> usize {
    let mut escaped = false;
    for (i, c) in text[open + 1..].char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return open + 1 + i + 1,
            _ => {}
        }
    }
    text.len()
}

/// A `serde_json` complaint without the value it found: `invalid type: string "…", expected i64`
/// is `expected i64`.
pub(crate) fn without_found(complaint: &str) -> String {
    match complaint.rsplit_once(", expected ") {
        Some((_, expected)) => format!("expected {expected}"),
        None => complaint.to_owned(),
    }
}

/// Where a request body is going: what [`body_value`] needs beyond a key and a value.
#[derive(Debug, Clone, Copy, Default)]
pub struct BodyContext<'a> {
    /// The host (and port) the request is sent to. A URL in the body pointing there is the
    /// instance's own and is shown whole; see [`body_value`].
    instance: Option<&'a str>,
    /// An Actions secret, whose payload sits under the innocuous key `data`.
    data_is_secret: bool,
}

impl<'a> BodyContext<'a> {
    /// For a body sent to `request_url`. An Actions secret is recognised from the URL, so no
    /// caller has to remember to say so (see [`is_actions_secret_route`]).
    pub fn for_request(request_url: &'a str) -> Self {
        Self {
            instance: authority(request_url),
            data_is_secret: is_actions_secret_route(request_url),
        }
    }
}

impl BodyContext<'_> {
    /// `key` as the masking rule should read it: an Actions secret's payload sits under the
    /// innocuous key `data`, in the API's JSON and in the web form alike.
    fn key<'k>(&self, key: &'k str) -> &'k str {
        if self.data_is_secret && key == "data" { "secret" } else { key }
    }
}

/// Whether a URL or path addresses Actions secrets: path segments `actions` and `secrets`
/// adjacent, anywhere in the path. By segment rather than by substring, so the API's
/// `…/actions/secrets/NAME` and the web form's `…/settings/actions/secrets` (no trailing slash,
/// perhaps a query) are both caught, and `…/actions/secrets-backup` is not.
pub fn is_actions_secret_route(url: &str) -> bool {
    let after_authority = match url.find("://") {
        Some(i) => {
            let rest = &url[i + 3..];
            rest.find('/').map_or("", |j| &rest[j..])
        }
        None => url,
    };
    let path = after_authority.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segments.windows(2).any(|w| w[0] == "actions" && w[1] == "secrets")
}

/// The one rule for a value in a request body, whatever the encoding:
///
/// 1. masked whole when its key looks like a secret (see [`is_sensitive_body_key`]);
/// 2. counted rather than shown when it is a picture as base64 (see `is_image_data`);
/// 3. when its key names a URL (`url`, `target_url`, a webhook's `config.url`, `notify_urls`,
///    anything with `webhook` in it; see `names_a_url`) and a URL in it points anywhere but the
///    instance the request goes to, that URL's path and query are masked and only `scheme://host`
///    is kept. Each URL of a comma-, semicolon- or space-separated list is judged on its own. A webhook receiver's URL *is* its credential — Slack's
///    `hooks.slack.com/services/T…/B…/<secret>`, Discord's `/api/webhooks/<id>/<token>`, Teams',
///    Matrix's `?access_token=` — and no list of receivers stays complete, so the rule is about
///    where the URL points rather than whose service it is. The instance's own URLs are exempt
///    because their paths are repositories and users, which the reader needs to check;
/// 4. otherwise any credential shaped like a URL is redacted (`clone_addr=https://bob:tok@…`).
///
/// Free text is *not* searched for anything else: a password written out in an issue body or a
/// commit message is shown as typed, because nothing distinguishes it from prose.
///
/// Where the key only says "the value of what is named beside this" (`{"name": "DB_PASSWORD",
/// "value": …}`), the name is the key; see `names_the_value`.
///
/// [`json_body`] applies it at every depth of a JSON document; [`body_pairs`] to form fields,
/// whether `application/x-www-form-urlencoded` or multipart.
pub fn body_value(cx: BodyContext<'_>, key: &str, value: &str) -> String {
    let key = cx.key(key);
    if is_sensitive_body_key(key, Some(value)) && !value.is_empty() {
        return MASK.to_owned();
    }
    if is_image_data(key, value) {
        return format!("<{} characters of base64>", value.len());
    }
    if names_a_url(key) {
        return foreign_urls_masked(cx.instance, value);
    }
    if names_an_address(key) {
        return argument(value).into_owned();
    }
    // One URL whose password has a space in it, and not a text that starts with a URL.
    let ends_in_url = value.rsplit_once('@').is_some_and(|(_, h)| !h.contains(char::is_whitespace));
    if scheme_len(value) > 0 && ends_in_url {
        return argument(value).into_owned();
    }
    url_or_urls_in(value).into_owned()
}

/// Whether the field is a picture as base64 (an avatar's `image`): no secret, but up to megabytes
/// of text that nobody reads. A short value is shown, since that is how one that is no picture
/// (a path typed for it) is found out.
fn is_image_data(key: &str, value: &str) -> bool {
    const SHOWN: usize = 64;
    let base64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
    key.eq_ignore_ascii_case("image") && value.len() > SHOWN && value.bytes().all(base64)
}

/// Whether a body key says its value is the address of a repository and nothing else: a
/// migration's `clone_addr`, a push mirror's `remote_address`.
fn names_an_address(key: &str) -> bool {
    matches!(&*key.to_ascii_lowercase(), "clone_addr" | "remote_address")
}

/// Whether a body key says its value is a URL, or a list of them.
fn names_a_url(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.ends_with("url") || key.ends_with("urls") || key.contains("webhook")
}

/// Whether `s` is one URL and nothing else: `scheme://…` with no whitespace. A body value that
/// is one (`clone_addr`) is redacted as a URL; anything else (an issue comment) only has the
/// URLs inside it redacted, each on its own ([`urls_in_text`]) — handing prose to [`url()`] would
/// read `https://example.com or email bob@example.com` as having `example.com or email bob`
/// for its userinfo.
pub fn is_single_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else { return false };
    !scheme.is_empty()
        && scheme.chars().all(is_scheme_char)
        && !rest.is_empty()
        && !s.chars().any(char::is_whitespace)
}

/// Redact `s` as one URL when it is one, else every URL inside it, so a delimiter inside a
/// password does not end the URL early.
pub fn url_or_urls_in(s: &str) -> Cow<'_, str> {
    if is_single_url(s) { url(s) } else { urls_in_text(s) }
}

/// Redact one argument of a command line, or another value that is a URL if it holds one at all:
/// [`url_or_urls_in`], but a space inside a password does not end the URL either.
pub fn argument(s: &str) -> Cow<'_, str> {
    let spaced = spaced_userinfo(s).into_iter().collect();
    then(masked(s, spaced), url_or_urls_in)
}

/// Redact every `scheme://` URL embedded in free text, leaving the rest byte-for-byte alone.
///
/// scp-like remotes (`git@host:owner/repo.git`) are deliberately not touched: that syntax has
/// no place to put a password, so there is nothing to hide and rewriting it would only corrupt
/// a message.
///
/// Credentials written without a scheme are masked as well, where they can be told from prose; see
/// `bare_userinfo_masked`.
pub fn urls_in_text(s: &str) -> Cow<'_, str> {
    then(schemed_urls_masked(s), bare_userinfo_masked)
}

fn schemed_urls_masked(s: &str) -> Cow<'_, str> {
    if !s.contains("://") {
        return Cow::Borrowed(s);
    }

    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    let mut rewrote = false;

    while let Some(rel) = s[cursor..].find("://") {
        let sep = cursor + rel;
        // Bounded by `cursor`: two URLs can abut with no delimiter between them, and the second
        // token's start must not rewind into text already emitted.
        let start = token_start(s, cursor, sep);
        let end = token_end(s, sep);
        out.push_str(&s[cursor..start]);
        let token = &s[start..end];
        match url(token) {
            Cow::Borrowed(t) => out.push_str(t),
            Cow::Owned(t) => {
                out.push_str(&t);
                rewrote = true;
            }
        }
        cursor = end;
    }
    out.push_str(&s[cursor..]);

    if rewrote { Cow::Owned(out) } else { Cow::Borrowed(s) }
}

/// Where the token containing a `://` at `at` starts: the character after the nearest left
/// delimiter before `at`, or `floor` (where the text not yet emitted begins).
///
/// Scans backward from `at` and stops at the first delimiter, never past `floor`. Each call
/// covers only text after the previous token, so [`urls_in_text`] visits every character a
/// bounded number of times: linear in the body, however many links it holds. (Scanning forward
/// from the start, as this once did, was quadratic in a comment full of links.)
fn token_start(s: &str, floor: usize, at: usize) -> usize {
    s[floor..at]
        .char_indices()
        .rev()
        .find(|(_, c)| is_left_delim(*c))
        .map_or(floor, |(i, c)| floor + i + c.len_utf8())
}

/// Where that token ends: at a closing quote or bracket, or a space.
///
/// Unless the quote or bracket is part of a password. `https://bob:a)b@h` would otherwise end in
/// the middle of it and print the rest, so when what stands before the delimiter is no host and an
/// `@` follows before the next space or URL, the token goes on past that `@`.
fn token_end(s: &str, at: usize) -> usize {
    let delim = |from: usize| {
        s[from..]
            .find(is_right_delim)
            .map_or((s.len(), None), |i| (from + i, s[from + i..].chars().next()))
    };
    let after = at + 3;
    let (end, found) = delim(after);
    let Some(found) = found.filter(|c| !c.is_whitespace()) else { return end };
    let head = &s[after..end];
    let authority = &head[..head.find(['/', '?', '#']).unwrap_or(head.len())];
    let Some((_, port)) = authority.rsplit_once(':') else { return end };
    let numeric = port.bytes().all(|b| b.is_ascii_digit());
    // `h:3000` is a host, but so might `bob:12` be the start of `bob:12)3@h`. A bracket is taken
    // for the password's; a quote for the end of a string, or JSON would run together.
    let in_password = if authority.len() == head.len() {
        authority.contains('@') || !numeric || !matches!(found, '\'' | '"')
    } else {
        !numeric && !authority.contains('@')
    };
    if !in_password {
        return end;
    }
    // The next URL first: looking for a space first would read to the end of a long list of URLs
    // once for each of them.
    let next = next_scheme(s, end).unwrap_or(s.len());
    let bound = s[end..next].find(char::is_whitespace).map_or(next, |i| end + i);
    match s[end..bound].rfind('@') {
        Some(at) => delim(end + at).0.min(bound),
        None => end,
    }
}

fn is_left_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '(' | '[' | '=')
}

fn is_right_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '"' | '>' | ')' | ']')
}

/// Every URL of a list masked by [`foreign_url_path_masked`], or as any other URL where that
/// does not apply. The separators, and anything that is not a URL, are kept.
fn foreign_urls_masked(instance: Option<&str>, value: &str) -> String {
    let separator = |c: char| c.is_whitespace() || matches!(c, ',' | ';' | '|');
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0;
    while cursor < value.len() {
        let rest = &value[cursor..];
        let next = next_scheme(rest, scheme_len(rest)).unwrap_or(rest.len());
        // A separator ends a URL only where another one follows it: `?ids=1,2` is one URL.
        let item = if next < rest.len() { rest[..next].trim_end_matches(separator) } else { rest };
        match foreign_url_path_masked(instance, item) {
            Some(masked) => out.push_str(&masked),
            None => out.push_str(&url_or_urls_in(item)),
        }
        out.push_str(&rest[item.len()..next]);
        cursor += next;
    }
    out
}

/// The length of the `scheme://` `s` starts with, or 0.
fn scheme_len(s: &str) -> usize {
    match s.find("://") {
        Some(sep) if s[..sep].chars().all(is_scheme_char) => sep + 3,
        _ => 0,
    }
}

/// Where the next `scheme://` at or after `from` starts, if there is one.
fn next_scheme(s: &str, from: usize) -> Option<usize> {
    let sep = from + s[from..].find("://")?;
    let scheme = s[from..sep].chars().rev().take_while(|c| is_scheme_char(*c)).count();
    // Scheme characters are ASCII, so a count of them is a count of bytes.
    Some(sep - scheme)
}

fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// `scheme://host/<redacted>` for an http(s) URL with a path or query that points somewhere other
/// than `instance`; `None` for anything else (not a URL, the instance's own, nothing to hide).
///
/// Read off the value as [`url()`] leaves it, so the host it keeps is one the masking has already
/// been through: whatever stood in front of the last `@` is gone before the host is looked for.
///
/// The one rule for "a URL elsewhere may carry its credential in its path" (a Slack or Discord
/// webhook, an n8n trigger): request bodies are masked by it, and so is a webhook's delivery URL
/// in human output. `instance` is the instance's `host[:port]`, as [`authority`] reads it.
pub fn foreign_url_path_masked(instance: Option<&str>, value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if !is_single_url(value) || !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    let masked = url(value);
    let (lead, authority, rest) = split_authority(&masked)?;
    let host = host_part(authority);
    if host.is_empty() || rest.is_empty() || rest == "/" {
        return None;
    }
    if instance.is_some_and(|i| i.eq_ignore_ascii_case(host)) {
        return None;
    }
    Some(format!("{lead}{host}/{MASK}"))
}

/// A `scheme://` or `//` value split in front of the first `/`, `?` or `#` after its lead:
/// `(lead, authority, rest)`. For telling a host apart and finding a path in a value the
/// masking has been through (or one the client built), never for deciding what to mask.
fn split_authority(value: &str) -> Option<(&str, &str, &str)> {
    let start = authority_start(value);
    if start == 0 {
        return None;
    }
    let (lead, after) = value.split_at(start);
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    Some((lead, &after[..end], &after[end..]))
}

/// `host[:port]`: an authority after its last `@`.
fn host_part(authority: &str) -> &str {
    authority.rsplit('@').next().unwrap_or(authority)
}

/// The `host[:port]` of a `scheme://` URL, without any userinfo; `None` when it names no host.
pub fn authority(u: &str) -> Option<&str> {
    split_authority(u).map(|(_, authority, _)| host_part(authority)).filter(|h| !h.is_empty())
}

/// [`body_value`] over a body's `(key, value)` fields.
pub fn body_pairs<'a>(
    cx: BodyContext<'_>,
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    let pairs: Vec<(&str, &str)> = pairs.into_iter().collect();
    let name = pairs.iter().find(|(k, v)| names_the_value(k, v)).map(|(_, v)| *v);
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_owned(), body_value(cx, key_or_name(k, name), v)))
        .collect()
}

/// Whether the field `key`, holding `name`, says what the `value` beside it is, and that is
/// something to be masked by.
fn names_the_value(key: &str, name: &str) -> bool {
    (key.eq_ignore_ascii_case("name") || key.eq_ignore_ascii_case("key"))
        && (is_sensitive_body_key(name, None) || names_a_url(name))
}

/// The key a field is judged by: its own, or for a `value` the `name` found beside it.
fn key_or_name<'a>(key: &'a str, name: Option<&'a str>) -> &'a str {
    name.filter(|_| key.eq_ignore_ascii_case("value")).unwrap_or(key)
}

/// [`body_value`] at every depth of a JSON request body, in place.
///
/// A boolean, a null and an empty string are left alone: `must_change_password: true` is a
/// setting, not a secret, and masking it would hide the one thing the reader wanted to check.
pub fn json_body(cx: BodyContext<'_>, value: &mut serde_json::Value) {
    json_under(cx, "", value);
}

/// [`json_body`] for a value found under `key`. An array's items are judged by the key the array
/// is under: `{"notify_urls": ["https://hooks…"]}` hides the same URL `{"notify_url": …}` does.
fn json_under(cx: BodyContext<'_>, key: &str, value: &mut serde_json::Value) {
    use serde_json::Value;
    let key = cx.key(key);
    match value {
        Value::String(s) => *s = body_value(cx, key, s),
        // A non-string under a secret key (a number PIN, a nested credential object) is a
        // secret too; a boolean or null is a setting, not a secret.
        Value::Number(n) if is_sensitive_body_key(key, Some(&n.to_string())) => {
            *value = Value::String(MASK.to_owned());
        }
        Value::Array(_) | Value::Object(_) if is_sensitive_body_key(key, None) => {
            *value = Value::String(MASK.to_owned());
        }
        Value::Object(map) => {
            let name = map.iter().find_map(|(k, v)| {
                v.as_str().filter(|name| names_the_value(k, name)).map(str::to_owned)
            });
            for (key, item) in map.iter_mut() {
                json_under(cx, key_or_name(key, name.as_deref()), item);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| json_under(cx, key, item)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub fn is_sensitive_header(name: &str) -> bool {
    SENSITIVE_HEADERS.iter().any(|h| h.eq_ignore_ascii_case(name))
}

/// Whether a query parameter holds a secret: one of [`SENSITIVE_QUERY`], or a name a body field
/// would be masked under. Both are as written in the URL, percent-encoding and all, because
/// `?pass%77ord=` reaches the server as `password`.
pub fn is_sensitive_query(name: &str, value: &str) -> bool {
    let decoded = super::encode::decode_query(name).unwrap_or(Cow::Borrowed(name));
    SENSITIVE_QUERY.iter().any(|q| q.eq_ignore_ascii_case(&decoded))
        || is_sensitive_body_key(&decoded, Some(value))
}

/// Redact a header value if the header is sensitive, otherwise pass it through.
///
/// The auth *scheme* is preserved (`token <redacted>`, `Basic <redacted>`) because it is
/// diagnostically load-bearing and not itself a secret: the single most common auth bug
/// against this API is sending a bare token with no `token ` prefix, and a log line that says
/// `Authorization: <redacted>` cannot tell you whether that happened. Only the two headers that
/// have one keep it: what precedes the first space of a cookie is the cookie.
pub fn header_value<'a>(name: &str, value: &'a str) -> Cow<'a, str> {
    if !is_sensitive_header(name) {
        return Cow::Borrowed(value);
    }
    let has_scheme = name.to_ascii_lowercase().ends_with("authorization");
    match value.split_once(' ') {
        Some((scheme, _)) if has_scheme && !scheme.is_empty() => {
            Cow::Owned(format!("{scheme} {MASK}"))
        }
        _ => Cow::Borrowed(MASK),
    }
}

/// Redact an iterator of headers, preserving order.
pub fn headers<'a, I>(hs: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    hs.into_iter().map(|(n, v)| (n.to_owned(), header_value(n, v).into_owned())).collect()
}

/// Redact a `http::HeaderMap`, preserving order and repeated headers.
///
/// Values that are not valid UTF-8 render as `<non-utf8>` rather than being lossily decoded:
/// a lossy decode of a binary value could in principle expose bytes we meant to hide. A value
/// marked sensitive where it was made (`HeaderValue::set_sensitive`, as every configured header
/// is) is masked whatever its name.
pub fn header_map(map: &http::HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .map(|(n, v)| {
            let name = n.as_str();
            let value = if v.is_sensitive() && !is_sensitive_header(name) {
                Cow::Borrowed(MASK)
            } else {
                v.to_str().map_or(Cow::Borrowed("<non-utf8>"), |s| header_value(name, s))
            };
            (name.to_owned(), value.into_owned())
        })
        .collect()
}

/// Redact a URL, or any value that may be one: every userinfo in it and every sensitive query
/// parameter, by the two rules of the [module docs](self). Other URLs written inside the value
/// (`https://a:x@h1,https://b:y@h2`, `?next=https://b:y@h2`) are read each on its own.
///
/// Done on the string rather than through a URL type, because this must also work on malformed
/// input: an error message printing the URL that failed to parse is exactly the case where a
/// leak would happen. A value without a scheme is masked too (`/repos/o/r?token=…`,
/// `user:pass@host/owner/name`); free text belongs to [`urls_in_text`].
pub fn url(u: &str) -> Cow<'_, str> {
    let mut spans = secret_query_spans(u);
    spans.extend(spaced_userinfo(u));
    spans.extend(userinfo_spans(u));
    spans.extend(encoded_userinfo_spans(u));
    masked(u, spans)
}

/// A name somebody typed, for a message that quotes it: as it is, but for the credentials of any
/// URL in it. A label or a milestone may be called anything, a URL included, and `pkg@1.2` is a
/// name and not a login on a host.
pub fn name(typed: &str) -> Cow<'_, str> {
    if typed.contains("://") { argument(typed) } else { Cow::Borrowed(typed) }
}

/// The userinfo of every URL written percent-encoded in `value`, as it is when a name that is a
/// URL is one segment of a request's path, or the value of a query parameter.
///
/// Each is read decoded, by rule 2 like any other, up to the next `/`, `?` or `#` that is not
/// encoded, and in a query the next `&`: a path segment may hold that one as it is.
fn encoded_userinfo_spans(value: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    if !value.contains('%') {
        return spans;
    }
    let mut start = 0;
    let query = value.find('?').unwrap_or(value.len());
    let mut at = 0;
    let ends = |c: char| {
        let here = at;
        at += c.len_utf8();
        matches!(c, '/' | '?' | '#') || (c == '&' && here > query)
    };
    for part in value.split_inclusive(ends) {
        let end = start + part.len();
        // A path's own `/` is not encoded, so a URL that keeps its own is split at them: the
        // userinfo then starts this part, two after the one that ends in the scheme.
        let opened = value[..start].strip_suffix("//").is_some_and(|before| {
            before.as_bytes().last_chunk::<3>().is_some_and(|b| b.eq_ignore_ascii_case(b"%3A"))
        });
        let part = part.trim_end_matches(['/', '?', '&', '#']);
        let (text, at) = decoded(part);
        let lead = if opened { Some(0) } else { text.find("://").map(|i| i + "://".len()) };
        if let Some(from) = lead
            && let Some(len) = userinfo_len("https://", &text[from..])
            && let (Some(first), Some(last)) = (at.get(from), at.get(from + len))
        {
            spans.push(start + first..start + last);
        }
        start = end;
    }
    spans
}

/// `s` percent-decoded, and where in `s` each byte of that came from.
fn decoded(s: &str) -> (String, Vec<usize>) {
    let bytes = s.as_bytes();
    let (mut out, mut from) = (Vec::with_capacity(s.len()), Vec::with_capacity(s.len()));
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
        let (byte, len) = match (bytes[i], hex(i + 1), hex(i + 2)) {
            // Only what the masking goes by. Anything else stays one byte, so that the text stays
            // UTF-8 whatever is encoded in it.
            (b'%', Some(hi), Some(lo)) => {
                let byte = u8::try_from(hi * 16 + lo).unwrap_or(b'x');
                (if byte.is_ascii() { byte } else { b'x' }, 3)
            }
            (byte, ..) => (byte, 1),
        };
        out.push(byte);
        from.push(i);
        i += len;
    }
    (String::from_utf8_lossy(&out).into_owned(), from)
}

/// `next` applied to what `masked` came to, borrowing still when neither changed anything.
fn then<'a>(masked: Cow<'a, str>, next: impl Fn(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    match masked {
        Cow::Borrowed(s) => next(s),
        Cow::Owned(s) => Cow::Owned(next(&s).into_owned()),
    }
}

/// `s` with credentials masked where no scheme introduces them.
///
/// `//user:pw@host` is masked wherever it stands. `user:pw@host` looks like other things too
/// (`cc:bob@example.com`, `npm:react@18.2.0`), so within prose it has to go on like a URL, with a
/// path; alone in a value it only needs a host after the `@`.
fn bare_userinfo_masked(s: &str) -> Cow<'_, str> {
    if !s.contains('@') {
        return Cow::Borrowed(s);
    }
    let alone = !s.contains(char::is_whitespace);
    let mut out = String::new();
    let mut emitted = 0;
    let mut cursor = 0;
    for word in s.split(char::is_whitespace) {
        let start = cursor;
        cursor += word.len() + s[cursor + word.len()..].chars().next().map_or(0, char::len_utf8);
        if !word.contains('@') {
            continue;
        }
        for (at, len) in bare_userinfo(word, alone) {
            out.push_str(&s[emitted..start + at]);
            out.push_str(MASK);
            emitted = start + at + len;
        }
    }
    if emitted == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[emitted..]);
    Cow::Owned(out)
}

/// Whether a `//` at `at` in `word` may start a URL, judged by what stands before it.
fn opens_url(word: &str, at: usize) -> bool {
    let before = word[..at].chars().next_back();
    before.is_none_or(|c| is_left_delim(c) || matches!(c, ',' | ';' | '|' | '&'))
}

/// Where in `word` userinfo without a scheme stands, and how long it is.
fn bare_userinfo(word: &str, alone: bool) -> Vec<(usize, usize)> {
    let doubled: Vec<usize> =
        word.match_indices("//").map(|(at, _)| at).filter(|at| opens_url(word, *at)).collect();
    if !doubled.is_empty() {
        let ends = doubled.iter().skip(1).copied().chain([word.len()]);
        return doubled
            .iter()
            .zip(ends)
            .filter_map(|(at, end)| {
                let rest = &word[at + 2..end];
                let len = userinfo_len("//", rest)?;
                let credentials = rest[..len].contains(':') || (alone && *at == 0);
                (credentials && host_len(&rest[len + 1..]).is_some()).then_some((at + 2, len))
            })
            .collect();
    }
    if word.contains("://") {
        return Vec::new();
    }
    // After an opening quote or bracket, or a `name=`.
    let colon = word.find(':').unwrap_or(0);
    let start = word[..colon].rfind(is_left_delim).map_or(0, |i| i + 1);
    let rest = &word[start..];
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let Some(len) = authority.rfind('@') else { return Vec::new() };
    let Some((user, _)) = authority[..len].split_once(':') else { return Vec::new() };
    // `git@host:path@v1` is ssh's short form, which has no password; the others address people.
    let other = user.is_empty()
        || user.contains('@')
        || matches!(&*user.to_ascii_lowercase(), "mailto" | "acct" | "xmpp" | "sip" | "sips");
    let host = &rest[len + 1..];
    match host_len(host) {
        Some(end) if !other && (alone || host[end..].starts_with('/')) => vec![(start, len)],
        _ => Vec::new(),
    }
}

/// How long the `host[:port]` is that `s` starts with, if it starts with one: a name with a
/// letter in it or an IP address, and after it nothing that a host could not be followed by.
fn host_len(s: &str) -> Option<usize> {
    let name = if s.starts_with('[') {
        s.find(']')? + 1
    } else {
        s.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))).unwrap_or(s.len())
    };
    let host = &s[..name];
    let is_host = host.starts_with('[')
        || host.contains(|c: char| c.is_ascii_alphabetic())
        || host.parse::<std::net::Ipv4Addr>().is_ok();
    if !is_host {
        return None;
    }
    let Some(port) = s[name..].strip_prefix(':') else { return Some(name) };
    let digits = port.bytes().take_while(u8::is_ascii_digit).count();
    let ends = !port[digits..].starts_with(|c: char| c.is_ascii_alphanumeric());
    (digits > 0 && ends).then_some(name + 1 + digits)
}

/// `u` with each of `spans` replaced by [`MASK`], spans that overlap or abut written as one.
fn masked(u: &str, mut spans: Vec<Range<usize>>) -> Cow<'_, str> {
    if spans.is_empty() {
        return Cow::Borrowed(u);
    }
    spans.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(u.len());
    // The end of the mask written last; a span that overlaps or abuts it extends it.
    let mut masked_to: Option<usize> = None;
    for span in spans {
        match masked_to {
            Some(end) if span.start <= end => masked_to = Some(end.max(span.end)),
            _ => {
                out.push_str(&u[masked_to.unwrap_or(0)..span.start]);
                out.push_str(MASK);
                masked_to = Some(span.end);
            }
        }
    }
    out.push_str(&u[masked_to.unwrap_or(0)..]);
    Cow::Owned(out)
}

/// A value someone typed that may be a URL, for keeping in a message, an error or a refusal:
/// [`url()`] over the value inside any whitespace around it, which is kept as typed.
///
/// Called where a typed value is stored, so the credentials never sit in the type at all and
/// every message that quotes it, now or later, quotes it masked.
pub fn typed(value: &str) -> String {
    let core = value.trim();
    let start = value.len() - value.trim_start().len();
    let (lead, trail) = (&value[..start], &value[start + core.len()..]);
    let spaced = spaced_userinfo(core).or_else(|| typed_login(core)).into_iter().collect();
    format!("{lead}{}{trail}", then(masked(core, spaced), url))
}

/// The userinfo of a typed value with whitespace in it, scheme or not: all up to the last `@`,
/// when there is a `:` in it with a password after it. `h:3000/a b@c` has a port there, and
/// `a/b: c@d` starts with a path.
fn typed_login(value: &str) -> Option<Range<usize>> {
    let start = authority_start(value);
    let len = value[start..].rfind('@')?;
    let userinfo = &value[start..start + len];
    let (login, password) = userinfo.split_once(':')?;
    let port = password.split_once('/').is_some_and(|(p, _)| p.bytes().all(|b| b.is_ascii_digit()));
    let spaced = userinfo.contains(char::is_whitespace);
    (spaced && !port && !login.contains(['/', '?', '#'])).then_some(start..start + len)
}

/// A URL with its credentials left out rather than masked, for a command meant to be pasted:
/// no userinfo, and no sensitive query parameter. A hint that printed [`MASK`] into a command
/// would hand the reader one that cannot run.
///
/// The userinfo is left out only when [`TypedUrl`](crate::types::TypedUrl) reads the value as
/// having one, so a command never names another host than the value did: the `@` of
/// `https://h/o/r/src/branch/a@b` is in a path, and the value keeps its host `h`. Each query pair
/// with a value [`url()`] masks is left out. A value `TypedUrl` refuses is [`url()`]'s, masks
/// and all: no reading of it can say which host it names.
pub fn without_credentials(u: &str) -> String {
    let u = u.trim();
    let Ok(typed) = crate::types::TypedUrl::parse(u) else {
        return url(u).into_owned();
    };
    let (lead, mut after) = u.split_at(authority_start(u));
    if typed.has_credentials() {
        let authority = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
        if let Some(at) = authority.rfind('@') {
            after = &after[at + 1..];
        }
    }
    // Only the query rule: what is left of the value has been read, and an `@` in it is no
    // userinfo.
    let after = masked(after, secret_query_spans(after));
    let mut out = lead.to_owned();
    let Some((before, query)) = after.split_once('?') else {
        out.push_str(&after);
        return out;
    };
    out.push_str(before);
    let (query, fragment) = match query.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query, None),
    };
    let kept: Vec<&str> = query.split('&').filter(|p| !p.contains(MASK)).collect();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// `url` less any `user:password@` in front of its host, for an address that is going to be used
/// or stored rather than shown. Untouched without a scheme, and when nothing in front of the
/// first `/` says that it is not a host: `https://h/a@b` is that path on `h`.
pub fn without_userinfo(url: &str) -> Cow<'_, str> {
    let Some(span) = url.contains("://").then(|| userinfo_span(url)).flatten() else {
        return Cow::Borrowed(url);
    };
    let rest = &url[span.start..];
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if !authority.contains(['@', ':']) {
        return Cow::Borrowed(url);
    }
    Cow::Owned(format!("{}{}", &url[..span.start], &url[span.end + 1..]))
}

/// What the masking reads as `value`'s userinfo, `@` excluded: from the start of its authority to
/// its last `@` ([module docs](self), rule 2). `None` when the value holds no `@` after that
/// start. For deciding whether a value carries a password; it is all [`url()`] masks.
pub fn userinfo(value: &str) -> Option<&str> {
    userinfo_span(value).map(|r| &value[r])
}

/// Where a value's authority starts: after a `scheme://`, after a leading `//`, or at the start.
fn authority_start(value: &str) -> usize {
    match scheme_len(value) {
        0 if value.starts_with("//") => 2,
        len => len,
    }
}

/// Rule 2 for the URL `value` starts with, if it has a userinfo to mask.
fn userinfo_span(value: &str) -> Option<Range<usize>> {
    if let Some(spaced) = spaced_userinfo(value) {
        return Some(spaced);
    }
    let start = authority_start(value);
    let end = next_scheme(value, start).unwrap_or(value.len());
    let len = userinfo_len(&value[..start], &value[start..end])?;
    Some(start..start + len)
}

/// The userinfo of a `value` that is one URL, when there is whitespace in it: all up to the last
/// `@` before the first `/`. `https://example.com or bob@example.com` is no such value: a host's
/// name is what stands first, and nothing says that a password follows.
fn spaced_userinfo(value: &str) -> Option<Range<usize>> {
    let start = authority_start(value);
    let rest = &value[start..];
    let len = rest[..rest.find('/').unwrap_or(rest.len())].rfind('@')?;
    let userinfo = &rest[..len];
    let first = userinfo.split(char::is_whitespace).next().filter(|first| *first != userinfo)?;
    let no_password = !userinfo.contains([':', '@']);
    let other = no_password && (is_ssh(&value[..start]) || first.contains('.'));
    (start > 0 && !other).then_some(start..start + len)
}

/// Rule 2 for every URL in `value`: the one it starts with, and each `scheme://` after it, whose
/// start ends the authority before it whatever separates the two.
fn userinfo_spans(value: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut at = 0;
    loop {
        let start = at
            + match authority_start(&value[at..]) {
                0 => flag_len(&value[at..]),
                len => len,
            };
        let next = next_url(value, start);
        let end = next.unwrap_or(value.len());
        if let Some(len) = userinfo_len(&value[at..start], &value[start..end]) {
            spans.push(start..start + len);
        }
        match next {
            Some(n) => at = n,
            None => return spans,
        }
    }
}

/// The length of the `--name=` that `value` starts with, or 0: `--to=bob:pw@h/x` is one argument.
fn flag_len(value: &str) -> usize {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '-';
    match value.split_once('=') {
        Some((flag, _)) if flag.starts_with("--") && flag.chars().all(name) => flag.len() + 1,
        _ => 0,
    }
}

/// Where the next URL in `value` starts, at or after `from`: a `scheme://`, or a `//user:pw@host`
/// where one can open (`?next=//b:pw@h`).
fn next_url(value: &str, from: usize) -> Option<usize> {
    let scheme = next_scheme(value, from);
    let before = &value[from..scheme.unwrap_or(value.len())];
    let word = &before[..before.find(char::is_whitespace).unwrap_or(before.len())];
    let bare = word.match_indices("//").map(|(at, _)| at).find(|at| {
        *at > 0 && opens_url(word, *at) && {
            let rest = &word[at + 2..];
            userinfo_len("//", rest).is_some_and(|len| rest[..len].contains(':'))
        }
    });
    bare.map(|at| from + at).or(scheme)
}

/// How long the userinfo is in `rest`, what follows `lead` (a `scheme://`, a `//` or nothing), if
/// there is one to mask.
///
/// It ends at the last `@` up to whitespace, past which nothing is the URL's. When there is no
/// `@` in front of the first `/`, `?` or `#`, the value may have no userinfo at all, and is kept
/// if what stands there can only be a host ([`is_host`]).
///
/// Under an ssh scheme a plain user part is a login name (`git`) and never a credential, and
/// hiding it would make a remote unrecognisable.
fn userinfo_len(lead: &str, rest: &str) -> Option<usize> {
    let word = &rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())];
    let last = word.rfind('@').filter(|at| *at > 0)?;
    let (authority, after) = word.split_at(word.find(['/', '?', '#']).unwrap_or(word.len()));
    match authority.rsplit_once('@') {
        Some((login, _)) if is_ssh(lead) && !login.contains([':', '@']) => None,
        None if !lead.is_empty() && is_host(authority, after) => None,
        _ => Some(last),
    }
}

/// Whether `authority`, holding no `@`, can only be a host: it has a numeric port, brackets or a
/// dot, or `after` it starts a query. Anything else may be the start of a password or a token with
/// a `/` in it: `u:a` of `https://u:a/b@h`, `Ab3` of `https://Ab3/Cd4@h`.
fn is_host(authority: &str, after: &str) -> bool {
    if authority.ends_with(']') {
        return true;
    }
    match authority.rsplit_once(':') {
        Some((_, port)) => port.bytes().all(|b| b.is_ascii_digit()),
        None => authority.contains('.') || !after.starts_with('/'),
    }
}

const SSH_SCHEMES: [&str; 3] = ["ssh://", "git+ssh://", "ssh+git://"];

fn is_ssh(scheme: &str) -> bool {
    SSH_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(scheme))
}

/// Rule 1: the value of each sensitive parameter, from the first `?` or `#` on.
///
/// A pair starts after any `?`, `&`, `#` or `;`, so `?a=1?token=x` still masks `x`, and a nested
/// URL's own parameters are looked at too. A sensitive value ends only at `&` or the end: a
/// password typed unescaped may hold any of the others.
fn secret_query_spans(value: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let Some(first) = value.find(['?', '#']) else { return spans };
    let mut cursor = first + 1;
    // Where the current value ends. Looked for again only once passed: in a long list of URLs with
    // no `&` that is the end of the text, and finding it for each of them would be quadratic.
    let mut end = 0;
    loop {
        let rest = &value[cursor..];
        let name = &rest[..rest.find(['=', '&', '?', '#', ';']).unwrap_or(rest.len())];
        cursor += name.len();
        if value[cursor..].starts_with('=') {
            let start = cursor + 1;
            if end < start {
                end = value[start..].find('&').map_or(value.len(), |i| start + i);
            }
            if is_sensitive_query(name, &value[start..end]) {
                if start < end {
                    spans.push(start..end);
                }
                cursor = end;
            }
        }
        match value[cursor..].find(['&', '?', '#', ';']) {
            Some(next) => cursor += next + 1,
            None => return spans,
        }
    }
}

/// Last-resort scrub of free text that may embed a known secret.
///
/// Used for messages that came from somewhere we do not control (a transport error string can
/// quote the URL it was given). Pass the secrets we hold; each is replaced wherever it
/// appears. Empty and very short secrets are ignored, because replacing every occurrence of a
/// 3-character string would mangle the message without protecting anything.
pub fn text<'a>(s: &'a str, secrets: &[&str]) -> Cow<'a, str> {
    let mut out: Cow<'a, str> = Cow::Borrowed(s);
    for secret in secrets.iter().filter(|s| s.len() >= 8) {
        if out.contains(secret) {
            out = Cow::Owned(out.replace(secret, MASK));
        }
    }
    // A URL inside the message may still carry `?token=` or a password, each found on its own.
    match urls_in_text(&out) {
        Cow::Borrowed(_) => out,
        Cow::Owned(scrubbed) => Cow::Owned(scrubbed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a token in an answer that broke off, or that is not JSON throughout,
    /// quoted because nothing could parse it.
    #[test]
    fn the_secrets_of_an_answer_are_masked_however_it_is_broken() {
        for (text, masked) in [
            (
                r#"{"id":1,"sha1":"s3cret","name":"ci"}"#,
                r#"{"id":1,"sha1":<redacted>,"name":"ci"}"#,
            ),
            (r#"{"sha1" : "s3c\"ret"}"#, r#"{"sha1" : <redacted>}"#),
            (r#"{"token":"s3cr"#, r#"{"token":<redacted>"#),
            (r#"{"token":"s3cret\"#, r#"{"token":<redacted>"#),
            (r#"[{"client_secret":"s3cret""#, r#"[{"client_secret":<redacted>"#),
            (r#"{"token":s3cret,"a":1}"#, r#"{"token":<redacted>,"a":1}"#),
            (r#"{"tokens":["s3cret","s3cret"],"a":1}"#, r#"{"tokens":<redacted>,"a":1}"#),
            (r#"{"tokens":[["s3]cret"],"s3cret"],"a":1}"#, r#"{"tokens":<redacted>,"a":1}"#),
            (r#"{"tokens":["s3]cret","s3c"#, r#"{"tokens":<redacted>"#),
            (r#"{"token":{"sha1":"s3cret","a":1}}"#, r#"{"token":{"sha1":<redacted>,"a":1}}"#),
        ] {
            assert_eq!(secrets_in_json(text), masked);
        }
        for kept in [
            r#"{"code":"E1","token":null,"sha1":"","sha":"abc","a":"sha1"}"#,
            r#"{"has_token":true,"a":"b"#,
            r#""token" is missing"#,
            "\"",
            "",
        ] {
            assert!(matches!(secrets_in_json(kept), Cow::Borrowed(same) if same == kept), "{kept}");
        }
    }

    /// Bug this prevents: a megabyte of base64 on the terminal for `--debug` or `--dry-run`.
    #[test]
    fn a_picture_is_counted_not_printed() {
        let cx = BodyContext::default();
        let long = "iVBORw0KGgo+/".repeat(20);
        assert_eq!(body_value(cx, "image", &long), "<260 characters of base64>");
        assert_eq!(body_value(cx, "image", "me.png"), "me.png");
        let prose = "not base64 ".repeat(20);
        assert_eq!(body_value(cx, "image", &prose), prose);
        assert_eq!(body_value(cx, "body", &long), long);
    }

    /// Bug this prevents: the token of a runner just created printed in the error about its answer,
    /// which is what gets pasted into an issue.
    #[test]
    fn a_quoted_answer_loses_the_secrets_in_it() {
        for (body, want) in [
            (r#"{"id":"x","token":"abc"}"#, r#"{"id":"x","token":<redacted>}"#),
            (r#"{"token" : "a\"b", "name":"n"}"#, r#"{"token" : <redacted>, "name":"n"}"#),
            (r#"[{"sha1":"abc","sha":"def"}]"#, r#"[{"sha1":<redacted>,"sha":"def"}]"#),
            (r#"{"tokens":["a","b"],"n":"c"}"#, r#"{"tokens":<redacted>,"n":"c"}"#),
            // Cut short in the middle of it.
            (r#"{"token":"abc"#, r#"{"token":<redacted>"#),
            (r#"{"token":null,"name":"n","code":404}"#, r#"{"token":null,"name":"n","code":404}"#),
            (r#"{"message":"token is \"expired\""}"#, r#"{"message":"token is \"expired\""}"#),
            ("say \"token\" or \"x\"", "say \"token\" or \"x\""),
        ] {
            assert_eq!(secrets_in_json(body), want);
        }
    }

    /// Bug this prevents: a crash on a path with a character of several bytes before a `//`, as
    /// in `fjo api 'repos/o/r/contents/日本a//b%20c'`. Everything here cuts strings at places it
    /// found, so every mix of what it looks for with what is several bytes wide is tried.
    #[test]
    fn no_masking_function_panics_on_any_text() {
        const PARTS: [&str; 16] = [
            "日", "é", "🦀", "a", "%", "%3A", "%2F", "%e6", "//", "/", "@", ":", "https://", "?",
            "token=", " ",
        ];
        let try_all = |s: &str| {
            let _ = (url(s), name(s), typed(s), userinfo(s), urls_in_text(s), argument(s));
            let _ = (
                secrets_in_json(s),
                secrets_in_json(&format!("{{\"token\":\"{s}")).len(),
                secrets_in_json(&format!("{{\"token\":[\"{s}")).len(),
            );
            let _ = (without_credentials(s), without_userinfo(s), text(s, &["é"]));
            let _ = (header_value("location", s), is_actions_secret_route(s), is_single_url(s));
            let _ = (is_sensitive_query(s, s), is_sensitive_body_key(s, Some(s)));
        };
        try_all("repos/o/r/contents/日本a//b%20c");
        // Every string of four parts, and as many longer ones from a fixed sequence.
        let n = PARTS.len();
        for i in 0..n.pow(4) {
            let part = |power: u32| PARTS[i / n.pow(power) % n];
            try_all(&[part(0), part(1), part(2), part(3)].concat());
        }
        let mut state = 1u32;
        for _ in 0..20_000 {
            let mut next = || {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                PARTS[(state >> 24) as usize % n]
            };
            try_all(&(0..12).map(|_| next()).collect::<String>());
        }
    }

    /// Checks that four times the input takes about four times as long; quadratic code takes
    /// sixteen. How long either takes says more about the machine than about the code. The best of
    /// a few runs is what the code needs, without what else the machine was doing meanwhile, and
    /// `n` has to be large enough for that to be milliseconds.
    fn assert_linear(what: &str, n: usize, input: impl Fn(usize) -> String, work: impl Fn(&str)) {
        let inputs = [input(n), input(4 * n)];
        let mut best = [std::time::Duration::MAX; 2];
        for _ in 0..3 {
            for (input, best) in inputs.iter().zip(&mut best) {
                let started = std::time::Instant::now();
                work(input);
                *best = started.elapsed().min(*best);
            }
        }
        let [small, large] = best;
        assert!(large < small * 9, "{what}: {small:?} for {n}, {large:?} for four times as many");
    }

    /// Every shape a password has been printed in part from: one with a `?`, an `@`, a `/`, a `#`
    /// or a `:` in it, a token with a `/` in it, a `/`-split secret, and a schemeless one in front
    /// of `owner/name`. Each with the fragments of it that must never be printed.
    const LEAKY: &[(&str, &[&str])] = &[
        ("https://u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("https://u:Pq8x@ssW0rdQ@h/o/r", &["Pq8x", "ssW0rdQ"]),
        ("https://u:Ab7k/Cd9Xy@h/o/r", &["Ab7k", "Cd9Xy"]),
        ("https://u:Hj4m#Kp2Wz@h/o/r", &["Hj4m", "Kp2Wz"]),
        ("https://u:Kx3v:Lm8Ty@h/o/r", &["Kx3v", "Lm8Ty"]),
        ("https://u:Pw3d@Qs5x/Ry7z@h/o", &["Pw3d", "Qs5x", "Ry7z"]),
        ("https://Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("https://Ab3q/Cd4w/Ef5z@h", &["Ab3q", "Cd4w", "Ef5z"]),
        ("//u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("//Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("u:Hj4m#Kp2Wz@h/o/r", &["Hj4m", "Kp2Wz"]),
        ("u:Pw3d@Qs5x/Ry7z@h", &["Pw3d", "Qs5x", "Ry7z"]),
        ("Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("Ab3q/Cd4w/Ef5z@h", &["Ab3q", "Cd4w", "Ef5z"]),
        ("u:Pw7Rk3@o/r", &["Pw7Rk3"]),
        ("https://h/x?token=a@Qz8Vt4", &["Qz8Vt4"]),
        ("https://h/x?token=Ab12?Cd34", &["Ab12", "Cd34"]),
        ("o/r?token=Ab12?Cd34", &["Ab12", "Cd34"]),
    ];

    /// Bug this prevents: a label or a user written as a URL shown with its password in the
    /// `request:` line of an error, because it is percent-encoded there.
    #[test]
    fn a_url_in_a_path_segment_is_masked_encoded_as_it_is() {
        for (given, kept) in [
            (
                "/api/v1/users/https%3A%2F%2Fbob%3Ahunter2%40h.test%2Fbob",
                "/api/v1/users/https%3A%2F%2F",
            ),
            ("/r/o/r/contents/https%3a//bob%3ahunter2%40h.test/x?ref=main", "%40h.test/x?ref=main"),
            ("/api/v1/x?q=https%3A%2F%2Fbob%3Ahunter2%2F1%40h.test&page=2", "%40h.test&page=2"),
            ("/api/v1/users/https%3A%2F%2Fbob%3Aa=b&hunter2%40h.test", "/users/https%3A%2F%2F"),
            ("https://h.test/s?next=https%3A%2F%2Fb%C3%A9%3Ahunter2%40h.test", "%40h.test"),
        ] {
            let shown = url(given);
            assert!(!shown.contains("hunter2") && shown.contains(kept), "{given}: {shown}");
            assert!(shown.contains(MASK), "{shown}");
        }
        for plain in [
            "/api/v1/repos/o/r/labels/kind%2Fbug%40home",
            "/api/v1/repos/o/r/labels/https%3A%2F%2Fh.test%2Fa%40b",
            "/api/v1/repos/o/r/contents/%E2%9C%93%",
        ] {
            assert_eq!(url(plain), plain);
        }
        assert_eq!(name("pkg@1.2/x"), "pkg@1.2/x");
        assert!(!name("see https://bob:hunter2@h.test/x").contains("hunter2"));
    }

    /// Bug this prevents: a password printed in part because the masking first worked out where
    /// the userinfo ends, and a parser read it as ending somewhere else. The userinfo rule reads
    /// nothing: from the authority's start to the last `@`, so it covers every one of these
    /// passwords, however a parser would split it.
    #[test]
    fn the_userinfo_rule_covers_every_password() {
        for (value, fragments) in LEAKY {
            let span = userinfo_span(value);
            let covered = span.clone().map_or("", |r| &value[r]);
            let query: Vec<&str> =
                secret_query_spans(value).into_iter().map(|r| &value[r]).collect();
            for fragment in *fragments {
                assert!(
                    covered.contains(fragment) || query.iter().any(|q| q.contains(fragment)),
                    "{value}: {fragment} outside {span:?} and {query:?}"
                );
            }
        }
    }

    /// Bug this prevents: a token in a query printed by `fjo api … --dry-run`, because the query
    /// was masked only behind a `scheme://`. Every sensitive parameter's value is masked, whatever
    /// the case of its name, wherever in the query it sits, with or without a scheme, and in a
    /// fragment too (an implicit grant's `#access_token=`); the rest is kept, up to a `#` right
    /// after a secret, which may be the secret's own.
    #[test]
    fn the_query_rule_masks_every_sensitive_value_and_keeps_the_rest() {
        for (value, kept) in [
            ("https://h/x?token=Qz8Vt4", "https://h/x?token=<redacted>"),
            (
                "https://h/x?page=1&access_token=Qz8Vt4",
                "https://h/x?page=1&access_token=<redacted>",
            ),
            ("/repos/o/r/x?private_token=Qz8Vt4", "/repos/o/r/x?private_token=<redacted>"),
            ("repos/o/r?ToKeN=Qz8Vt4#frag", "repos/o/r?ToKeN=<redacted>"),
            (
                "https://h/x?Access_Token=Qz8Vt4&page=2#f",
                "https://h/x?Access_Token=<redacted>&page=2#f",
            ),
            (
                "https://h/x#access_token=Qz8Vt4&state=s",
                "https://h/x#access_token=<redacted>&state=s",
            ),
            ("https://h/x?%74oken=Qz8Vt4", "https://h/x?%74oken=<redacted>"),
            ("https://h/x?a=1?token=Qz8Vt4", "https://h/x?a=1?token=<redacted>"),
            ("?a=1?token=Qz8Vt4", "?a=1?token=<redacted>"),
            ("https://h/x?token=Qz8Vt4?Cd34", "https://h/x?token=<redacted>"),
            ("https://h/x?token=Qz8Vt4?Cd34&page=2", "https://h/x?token=<redacted>&page=2"),
            ("https://h/x?token=Ab12?Qz8Vt4#f", "https://h/x?token=<redacted>"),
            ("https://h/x?token=", "https://h/x?token="),
            ("https://h/x?page=2", "https://h/x?page=2"),
        ] {
            assert_eq!(url(value), kept, "{value}");
            assert_eq!(typed(value), kept, "{value}");
            assert!(!without_credentials(value).contains("Qz8Vt4"), "{value}");
        }
    }

    /// Bug this prevents: a command built for a URL with an `@` in its path aimed at another
    /// host: `https://h/o/r/src/branch/a@b` lost what the masking took for a userinfo and came
    /// out `https://b`. Only credentials the URL is read as having are left out; a URL with
    /// none is kept as it is, apart from a sensitive query parameter.
    #[test]
    fn leaving_out_credentials_never_changes_the_host() {
        for (value, kept) in [
            ("https://h/o/r/src/branch/a@b", "https://h/o/r/src/branch/a@b"),
            ("https://h/o/r/src/branch/a@b?token=Qz8Vt4&x=1", "https://h/o/r/src/branch/a@b?x=1"),
            ("https://h/o/r/pulls/1#a@b", "https://h/o/r/pulls/1#a@b"),
            ("https://u:P@ssW0rdQ@h/o/r/pulls/1", "https://h/o/r/pulls/1"),
            ("//TOKEN@h:3000/o/r", "//h:3000/o/r"),
            ("u:p@h/o/r?token=Qz8Vt4", "h/o/r"),
            ("https://h/o/r?a=1?token=Qz8Vt4#f", "https://h/o/r"),
            ("https://h/o/r?a=1#f", "https://h/o/r?a=1#f"),
            ("https://h/o/r?next=a@b&token=Qz8Vt4", "https://h/o/r?next=a@b"),
        ] {
            assert_eq!(without_credentials(value), kept, "{value}");
        }
        // Read as no URL at all, a value keeps its masks rather than lose a host.
        assert_eq!(without_credentials("https://u:S3cr?tZq9@h/o"), "https://<redacted>@h/o");
    }

    /// Every masker, every shape: no fragment of any password survives.
    #[test]
    fn no_masker_prints_a_fragment_of_any_shape() {
        for (value, fragments) in LEAKY {
            let mut said =
                vec![url(value).into_owned(), typed(value), typed(&format!(" {value}\n"))];
            // A command is built for a value read as a host and a path, and names that host: a
            // value `TypedUrl` reads with no userinfo comes back as it is (see
            // `leaving_out_credentials_never_changes_the_host`). Every other one loses them.
            //
            // The exemption is deliberate, and it is why `https://Ab3q/Cd4w/Ef5z@h` comes back
            // whole from `without_credentials` alone: the standard reads it as host `ab3q` with
            // path `/Cd4w/Ef5z@h`, so stripping a "userinfo" there would aim the command at a
            // different host than the one the command used. It cannot leak in practice: every
            // argument that takes a host refuses an `@` after the authority before any parse, so
            // such a value reaches a hint only after the command accepted `ab3q` as its host; and
            // every other masker (`url`, `typed`, `text`, `urls_in_text`, `body_value`,
            // `json_body`) still hides it, as this loop checks.
            let bare = crate::types::TypedUrl::parse(value).is_ok_and(|t| !t.has_credentials());
            if !bare {
                said.push(without_credentials(value));
            }
            if value.contains("://") {
                said.push(text(value, &[]).into_owned());
                said.push(urls_in_text(&format!("see {value} now")).into_owned());
                said.push(body_value(BodyContext::default(), "clone_addr", value));
                said.push(body_value(BodyContext::default(), "target_url", value));
                let mut json = serde_json::json!({ "url": value, "body": format!("({value})") });
                json_body(BodyContext::for_request("https://h/api/v1/x"), &mut json);
                said.push(json.to_string());
            }
            for out in said {
                for fragment in *fragments {
                    assert!(!out.contains(fragment), "{value:?} kept {fragment:?}: {out}");
                }
            }
        }
    }

    /// The price of masking what cannot be told apart: `https://h/o/r@x` may be a password `h/o/r`
    /// on host `x`, and so may any value without a scheme. What stands where only a host can be,
    /// one with a dot or a port or in front of a query, is not a password, and an address on it is
    /// shown whole, an `@` in it included.
    #[test]
    fn an_at_in_a_path_is_masked_only_where_it_may_end_a_userinfo() {
        for (value, shown) in [
            ("https://h/o/r/contents/mail@example.txt", "https://<redacted>@example.txt"),
            ("feature/a@b", "<redacted>@b"),
            ("https://bob:pw@h.example/o/r/src/a@b", "https://<redacted>@b"),
            ("https://h.example/o/r/src/a@b", "https://h.example/o/r/src/a@b"),
            ("https://h:3000/o/r/src/a@b", "https://h:3000/o/r/src/a@b"),
            ("https://h?q=a@b", "https://h?q=a@b"),
            ("https://h/o/r?q=a%40b", "https://h/o/r?q=a%40b"),
            ("ssh://git@h.example/o/a@b", "ssh://git@h.example/o/a@b"),
        ] {
            assert_eq!(url(value), shown, "{value}");
        }
    }

    /// Bug this prevents: a typed URL's credentials kept in an error, a refusal or a selector,
    /// in every shape a value is typed in, a scheme-relative or schemeless one included.
    #[test]
    fn a_typed_value_loses_its_credentials_in_every_shape() {
        for (value, kept) in [
            ("https://user:pass@h/o/r/pulls/1", "https://<redacted>@h/o/r/pulls/1"),
            ("//user:pass@h/o/r/pulls/1", "//<redacted>@h/o/r/pulls/1"),
            ("user:pass@h/o/r", "<redacted>@h/o/r"),
            ("TOKEN@h/o/r", "<redacted>@h/o/r"),
            ("https://h/o/r/pulls/1?token=pass", "https://h/o/r/pulls/1?token=<redacted>"),
            ("o/r", "o/r"),
            // An `@` in a value without a scheme is masked as a userinfo's end, a branch's included.
            ("feature/a@b", "<redacted>@b"),
            ("42", "42"),
        ] {
            assert_eq!(typed(value), kept, "{value}");
        }
    }

    /// Bug this prevents: a password with a `?`, an `@`, a `:`, a `#` or a `/` in it printed in
    /// part, because the masking read the userinfo as ending at its first `@`, or took the `?`
    /// for the start of the query, while the parsers read it as ending at the last `@`. Every
    /// shape of URL, every redactor: no fragment of the password survives.
    #[test]
    fn no_fragment_of_a_password_survives_any_redactor() {
        for (password, fragments) in [
            ("S3cr?tZq9", &["S3cr", "tZq9"][..]),
            ("Pq8x@ssW0rdQ", &["Pq8x", "ssW0rdQ"]),
            ("Ab7k/Cd9Xy", &["Ab7k", "Cd9Xy"]),
            ("Hj4m#Kp2Wz", &["Hj4m", "Kp2Wz"]),
            ("Kx3v:Lm8Ty", &["Kx3v", "Lm8Ty"]),
        ] {
            for shape in [
                "https://u:{}@h/o/r/pulls/1",
                "https://u:{}@h:3000",
                "https://u:{}@h?x=1",
                "https://u:{}@",
                "//u:{}@h/o/r",
                "u:{}@h/o/r",
                "u:{}@:99999",
                " https://u:{}@h/o/r ",
            ] {
                let value = shape.replace("{}", password);
                let mut said = vec![typed(&value)];
                // Free text is scrubbed of what reads as a URL in it: `scheme://…`.
                if value.trim().contains("://") {
                    said.push(text(&value, &[]).into_owned());
                    said.push(url(value.trim()).into_owned());
                    said.push(urls_in_text(&format!("see {value} now")).into_owned());
                    said.push(body_value(BodyContext::default(), "clone_addr", value.trim()));
                }
                for out in said {
                    for fragment in fragments {
                        assert!(!out.contains(fragment), "{value:?} kept {fragment:?}: {out}");
                    }
                }
            }
        }
    }

    /// Bug this prevents: a space or a newline in front of a scheme-relative or a bare
    /// `user:pass@host/…` value (a paste, a quoted shell word) hiding its credentials from the
    /// masking, because the authority was read from the first character on. The whitespace is
    /// kept as typed; only what it surrounds is read.
    #[test]
    fn whitespace_around_a_typed_value_does_not_defeat_the_masking() {
        for (value, kept) in [
            (" //user:pass@h/o/r/pulls/1", " //<redacted>@h/o/r/pulls/1"),
            ("\t user:pass@h/o/r\n", "\t <redacted>@h/o/r\n"),
            ("  https://user:pass@h/o/r  ", "  https://<redacted>@h/o/r  "),
            (" o/r ", " o/r "),
        ] {
            assert_eq!(typed(value), kept, "{value:?}");
        }
    }

    /// Bug this prevents: a login with a space in its password refused with the password quoted,
    /// because only a scheme in front said that what comes before the `@` is one.
    #[test]
    fn a_space_in_a_typed_password_does_not_defeat_the_masking() {
        for (value, kept) in [
            ("u:pass x@h", "<redacted>@h"),
            ("u:pass x@h/o/r", "<redacted>@h/o/r"),
            ("u:12 34@h", "<redacted>@h"),
            ("//u:pass x@h", "//<redacted>@h"),
            ("x u:pass@h", "<redacted>@h"),
            ("u:pass x/y@h", "<redacted>@h"),
            ("u:p/ss x@h", "<redacted>@h"),
            ("https://u:pass x/y@h", "https://<redacted>@h"),
            (" u:pass x@h ", " <redacted>@h "),
            // No password: a host with a port and a path, a path with an `@`, plain words.
            ("h:3000/a b@c", "h:3000/a b@c"),
            ("https://h:3000/a b@c", "https://h:3000/a b@c"),
            ("a/b: c@d", "a/b: c@d"),
            ("Bob Smith <bob@h>", "Bob Smith <bob@h>"),
        ] {
            assert_eq!(typed(value), kept, "{value:?}");
        }
    }

    /// Bug this prevents: a request body shown by a dry run with the password of a URL in it,
    /// because a space in the password ended the URL.
    #[test]
    fn a_body_value_that_is_a_url_with_a_space_in_its_password_is_masked() {
        let cx = BodyContext::default();
        for (value, kept) in [
            ("https://u:pass x@h/o/r", "https://<redacted>@h/o/r"),
            ("https://u:pass x@h", "https://<redacted>@h"),
            ("https://h.test: ask bob@h.test about it", "https://h.test: ask bob@h.test about it"),
        ] {
            assert_eq!(body_value(cx, "description", value), kept);
        }
    }

    /// Bug this prevents: an issue body pasted full of links taking quadratic time to scrub,
    /// because each URL's start was found by scanning from the beginning of the text.
    #[test]
    fn scrubbing_a_body_full_of_links_is_linear() {
        let body = |n| "see https://bob:tok@h/o/r.git and ".repeat(n);
        assert_linear("links in a text", 20_000, body, |s| drop(urls_in_text(s)));
        let body = body(20_000);
        let out = urls_in_text(&body);
        assert!(!out.contains("tok@"));
        assert_eq!(out.matches("https://<redacted>@h/o/r.git").count(), 20_000);
        // Separated by any delimiter, adjacent URLs are separate tokens.
        assert_eq!(
            urls_in_text("(https://a:x@h/1)(https://b:y@h/2)"),
            "(https://<redacted>@h/1)(https://<redacted>@h/2)"
        );
    }

    /// Bug this prevents: an issue comment's prose handed to the URL redactor whole, which took
    /// everything from `https://` to the next `@` for a URL's userinfo and masked a sentence.
    /// A value that is not one URL has only the URLs inside it redacted, each on its own.
    #[test]
    fn a_sentence_is_not_a_url_but_the_urls_in_it_are_redacted() {
        let comment = "Ping me at https://example.com or email bob@example.com please";
        let cx =
            BodyContext::for_request("https://git.example.org/api/v1/repos/o/r/issues/1/comments");
        assert_eq!(body_value(cx, "body", comment), comment, "untouched");
        let mut json = serde_json::json!({ "body": comment });
        json_body(cx, &mut json);
        assert_eq!(json["body"], comment);

        let leaky = "clone from https://bob:tok123secret@h/o/r.git then build";
        let out = body_value(cx, "body", leaky);
        assert_eq!(out, "clone from https://<redacted>@h/o/r.git then build");

        assert!(is_single_url("https://bob:tok@h/o/r.git"));
        assert!(!is_single_url("see https://h/o/r"));
        assert!(!is_single_url("://nothing"));
        // userinfo never reaches across whitespace, even when handed prose.
        assert_eq!(
            url("https://example.com or bob@example.com"),
            "https://example.com or bob@example.com"
        );
        // The free-text scrubber, which error messages use, follows the same rule.
        assert_eq!(text(comment, &[]), comment);
        assert_eq!(text(leaky, &[]), "clone from https://<redacted>@h/o/r.git then build");
    }

    /// Bug this prevents: the secret's value printed by a dry run of the web form, which posts
    /// to `…/settings/actions/secrets` with no trailing slash, because only the API's
    /// `…/actions/secrets/NAME` was recognised.
    #[test]
    fn an_actions_secret_is_recognised_on_every_route() {
        for url in [
            "https://h/api/v1/repos/o/r/actions/secrets/TOKEN",
            "https://h/api/v1/orgs/acme/actions/secrets/TOKEN?x=1",
            "https://h/o/r/settings/actions/secrets",
            "https://h/o/r/settings/actions/secrets/",
            "https://h/org/acme/settings/actions/secrets?tab=1",
            "/repos/o/r/actions/secrets/TOKEN",
        ] {
            assert!(is_actions_secret_route(url), "{url}");
        }
        for url in [
            "https://h/o/r/settings/actions/variables",
            "https://h/o/r/actions/secrets-backup",
            "https://actions/secrets",
        ] {
            assert!(!is_actions_secret_route(url), "{url}");
        }
        let web = BodyContext::for_request("https://h/o/r/settings/actions/secrets");
        let form = body_pairs(web, [("name", "TOKEN"), ("data", "the-secret")]);
        assert_eq!(form[1].1, MASK, "the web form's value");
        let mut api = serde_json::json!({"data": "the-secret"});
        json_body(
            BodyContext::for_request("https://h/api/v1/repos/o/r/actions/secrets/TOKEN"),
            &mut api,
        );
        assert_eq!(api["data"], MASK, "the API PUT's value");
    }

    /// Bug this prevents: `fjo web POST user/settings/account -f old_password=… -f password=… -f
    /// retype=… --dry-run` printing all three, because only `password` was a known word and
    /// `retype` names none. Every credential-ish field Forgejo's forms and API use is masked; the
    /// ordinary fields beside them, and a key merely containing `otp`, are not.
    #[test]
    fn forgejo_credential_fields_are_masked_and_ordinary_ones_are_not() {
        let cx = BodyContext::for_request("https://git.example.org/user/settings/account");
        let form = body_pairs(
            cx,
            [
                ("_csrf", "abc"),
                ("old_password", "hunter1"),
                ("password", "hunter2"),
                ("retype", "hunter2"),
                ("passcode", "123456"),
                ("otp", "654321"),
                ("client_secret", "s"),
                ("access_token", "t"),
                ("code_verifier", "v"),
                ("bind_password", "b"),
                ("email", "a@example.org"),
                ("full_name", "Alice"),
                ("footprint", "kept"),
            ],
        );
        for (key, value) in &form {
            let secret = !matches!(key.as_str(), "_csrf" | "email" | "full_name" | "footprint");
            assert_eq!(value == MASK, secret, "{key}={value}");
        }
    }

    /// Bug this prevents: an OAuth `code` printed from a body though it was masked in a query, and
    /// settings that only mention a secret (`max_tokens=4096`) masked as if they were one.
    #[test]
    fn a_setting_about_a_secret_is_not_one() {
        let cx = BodyContext::default();
        for (key, value) in [
            ("max_tokens", "4096"),
            ("token_scope", "read:user write:issue"),
            ("token_type", "bearer"),
            ("enable_password_signin_form", "on"),
            ("require-password-change", "true"),
            ("status_code", "404"),
        ] {
            assert_eq!(body_value(cx, key, value), value, "{key}");
            assert_eq!(url(&format!("x?{key}={value}")), format!("x?{key}={value}"));
            let mut json = serde_json::json!({ key: value });
            json_body(cx, &mut json);
            assert_eq!(json[key], value, "{key}");
        }
        let mut json = serde_json::json!({"max_tokens": 4096, "code": 123_456});
        json_body(cx, &mut json);
        assert_eq!(json, serde_json::json!({"max_tokens": 4096, "code": MASK}));
        for (key, value) in [
            ("code", "LEAK"),
            ("sha1", "LEAK"),
            ("Code", "LEAK"),
            // Not a setting's value, whatever the key starts with.
            ("enable_password", "LEAK"),
            ("max_token", "1LEAK"),
            ("password", "true"),
            ("token", "4096"),
        ] {
            assert_eq!(body_value(cx, key, value), MASK, "{key}");
            assert_eq!(url(&format!("x?{key}={value}")), format!("x?{key}={MASK}"));
        }
    }

    /// Bug this prevents: `{"name": "DEPLOY_TOKEN", "value": "…"}` printed whole, because the
    /// secret sits under `value` and only the text beside it says what it is.
    #[test]
    fn a_value_is_judged_by_the_name_beside_it() {
        let cx = BodyContext::for_request("https://git.example.org/api/v1/x");
        let mut v = serde_json::json!({
            "env": [
                {"name": "DEPLOY_TOKEN", "value": "LEAK"},
                {"key": "password", "value": 12345},
                {"Name": "DB_PASSWORD", "Value": ["LEAK"]},
                {"key": "hook_url", "value": "https://hooks.test/LEAK"},
                {"name": "MODE", "value": "fast"},
                {"name": "max_tokens", "value": "9"},
            ],
        });
        json_body(cx, &mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "env": [
                    {"name": "DEPLOY_TOKEN", "value": MASK},
                    {"key": "password", "value": MASK},
                    {"Name": "DB_PASSWORD", "Value": MASK},
                    {"key": "hook_url", "value": "https://hooks.test/<redacted>"},
                    {"name": "MODE", "value": "fast"},
                    {"name": "max_tokens", "value": "9"},
                ],
            })
        );
        let form = body_pairs(cx, [("value", "LEAK"), ("name", "DEPLOY_TOKEN")]);
        assert_eq!(form[0].1, MASK);
        assert_eq!(form[1].1, "DEPLOY_TOKEN");
    }

    /// Bug this prevents: a bracket or a quote in a password ending the URL found in a text, so
    /// that everything after it was printed.
    #[test]
    fn a_bracket_in_a_password_does_not_end_the_url() {
        for (leaky, masked) in [
            ("see https://bob:a)LEAK@h/x ok", "see https://<redacted>@h/x ok"),
            ("(https://bob:12)LEAK@h/x) ok", "(https://<redacted>@h/x) ok"),
            ("at https://bob:a]LEAK>LEAK@h/x.", "at https://<redacted>@h/x."),
            ("at https://bob:p@a)LEAK@h/x.", "at https://<redacted>@h/x."),
            ("at https://bob:a/b)LEAK@h/x.", "at https://<redacted>@h/x."),
            ("at https://bob:a\"LEAK@h/x.", "at https://<redacted>@h/x."),
        ] {
            assert_eq!(urls_in_text(leaky), masked);
        }
        for prose in [
            "[docs](https://example.com)@bob",
            "{\"u\":\"https://h:3000\",\"mail\":\"bob@example.com\"}",
            "(https://h/a:b)@bob",
        ] {
            assert_eq!(urls_in_text(prose), prose);
        }
    }

    /// Bug this prevents: the rest of a password with a space in it, as a remote's URL may have
    /// one, printed after the mask or with no mask at all. In a sentence a space ends the URL.
    #[test]
    fn a_password_with_a_space_is_masked_where_the_value_is_one_url() {
        for (leaky, masked) in [
            ("https://u:LE AK@h/o/r", "https://<redacted>@h/o/r"),
            ("https://LE AK@h.example/o/r.git", "https://<redacted>@h.example/o/r.git"),
            ("https://u:L@E\tA K@h/o/a b@c", "https://<redacted>@h/o/a b@c"),
            ("//u:LE AK@h/o/r", "//<redacted>@h/o/r"),
            ("ssh://u:LE AK@h/o/r", "ssh://<redacted>@h/o/r"),
        ] {
            assert_eq!(url(leaky), masked);
            assert_eq!(typed(&format!(" {leaky}\n")), format!(" {masked}\n"));
            assert_eq!(argument(leaky), masked);
            assert_eq!(name(leaky), if leaky.starts_with("//") { leaky } else { masked });
            assert_eq!(body_value(BodyContext::default(), "clone_addr", leaky), masked);
            assert_eq!(body_value(BodyContext::default(), "remote_address", leaky), masked);
            assert!(userinfo(leaky).is_some_and(|u| u.ends_with('K')), "{leaky}");
        }
        assert_eq!(without_userinfo("https://u:pa ss@h/o/r"), "https://h/o/r");
        for plain in ["https://h.example/a b@c", "https://h.example see bob", "a b@c"] {
            assert_eq!(url(plain), plain);
            assert_eq!(argument(plain), plain);
        }
        let prose = "https://example.com or email bob@example.com";
        assert_eq!(urls_in_text(prose), prose);
        assert_eq!(body_value(BodyContext::default(), "body", prose), prose);
    }

    /// Bug this prevents: `//bob:pw@host/x` and `bob:pw@host/x`, which people write and which git
    /// and Forgejo complain about by quoting them, printed as they are for want of a scheme.
    #[test]
    fn credentials_are_masked_without_a_scheme() {
        for (leaky, masked) in [
            ("//bob:LEAK@h/x.git", "//<redacted>@h/x.git"),
            ("//LEAK@h/x.git", "//<redacted>@h/x.git"),
            ("bob:LEAK@h", "<redacted>@h"),
            ("bob:LE@AK@h.example:3000/x.git", "<redacted>@h.example:3000/x.git"),
            ("https://h/x?next=//b:LEAK@h2/y", "https://h/x?next=//<redacted>@h2/y"),
            ("//a:LEAK@h1/x,//b:LEAK@h2/y", "//<redacted>@h1/x,//<redacted>@h2/y"),
            ("--to=bob:LEAK@h/x", "--to=<redacted>@h/x"),
        ] {
            assert_eq!(url(leaky), masked);
            assert_eq!(url_or_urls_in(leaky), masked);
            assert_eq!(body_value(BodyContext::default(), "clone_addr", leaky), masked);
        }
        for (leaky, masked) in [
            ("fatal: '//b:LEAK@h/x' not found", "fatal: '//<redacted>@h/x' not found"),
            ("fatal: 'bob:LEAK@h/x' not found", "fatal: '<redacted>@h/x' not found"),
            ("clone bob:LEAK@h/x and (c:LEAK@h/y)", "clone <redacted>@h/x and (<redacted>@h/y)"),
        ] {
            assert_eq!(text(leaky, &[]), masked);
        }
        for plain in [
            "git@host:owner/repo.git",
            "git@host:owner/repo@v1",
            "mailto:bob@example.com",
            "ask cc:bob@example.com about it",
            "main:refs/heads/a@b",
            "app:1.2@sha256:0123abcd",
            "npm:react@18.2.0",
            "// bob:x said hi@home",
            "repos/o/r/contents/a:b@c/d",
        ] {
            assert_eq!(url_or_urls_in(plain), plain);
        }
    }

    /// The bug: `fjo --debug` printing the full `Authorization` header, which is then pasted
    /// verbatim into a public issue.
    #[test]
    fn authorization_value_never_survives() {
        let v = header_value("Authorization", "token abcdef0123456789");
        assert_eq!(v, "token <redacted>");
        assert!(!v.contains("abcdef"));
    }

    /// Header names are case-insensitive on the wire, so a hand-built `AUTHORIZATION` must be
    /// caught too.
    #[test]
    fn header_matching_ignores_case() {
        assert_eq!(header_value("AUTHORIZATION", "Basic Zm9vOmJhcg=="), "Basic <redacted>");
        assert_eq!(header_value("X-Forgejo-OTP", "123456"), MASK);
        assert_eq!(header_value("SUDO", "root"), MASK);
    }

    /// Bug this prevents: `fjo api -i` and `--debug` printing a session, taken for the scheme of
    /// a credential because a space follows it.
    #[test]
    fn a_cookie_is_masked_whole() {
        assert_eq!(header_value("Set-Cookie", "session=s3cret; Path=/; HttpOnly"), MASK);
        assert_eq!(header_value("Cookie", "session=s3cret; persistent=s3cret"), MASK);
        assert_eq!(header_value("Proxy-Authorization", "Basic Zm9v"), "Basic <redacted>");
    }

    #[test]
    fn non_sensitive_headers_pass_through_unchanged() {
        assert_eq!(header_value("Accept", "application/json"), "application/json");
        assert_eq!(
            header_value("Link", "<https://x/?page=2>; rel=\"next\""),
            "<https://x/?page=2>; rel=\"next\""
        );
    }

    /// Forgejo still accepts `?token=`; a URL logged with one is just as leaky as a header.
    #[test]
    fn query_token_is_scrubbed_but_other_params_are_kept() {
        let out = url("https://git.example.org/api/v1/user?token=abcdef0123456789&page=2");
        assert_eq!(out, "https://git.example.org/api/v1/user?token=<redacted>&page=2");
        assert_eq!(url("https://x/y?access_token=s3cret"), "https://x/y?access_token=<redacted>");
    }

    #[test]
    fn embedded_userinfo_is_scrubbed_whole() {
        let out = url("https://alice:hunter2@git.example.org/api/v1/user");
        assert_eq!(out, "https://<redacted>@git.example.org/api/v1/user");
        // Bug this prevents: `https://TOKEN@host`, the common way to embed a token, printed in
        // clear because there was no `:` to find a password after.
        let out = url("https://ghp_aTokenWithNoColon@git.example.org/o/r.git");
        assert_eq!(out, "https://<redacted>@git.example.org/o/r.git");
        // An ssh login name is not a credential, and hiding it would hide the remote.
        assert_eq!(url("ssh://git@git.example.org/o/r.git"), "ssh://git@git.example.org/o/r.git");
        assert_eq!(url("ssh://git:pw@h/o/r.git"), "ssh://<redacted>@h/o/r.git");
    }

    /// `@` after the authority is part of the path, not credentials — redacting there would
    /// corrupt a legitimate URL.
    #[test]
    fn at_sign_in_path_is_not_mistaken_for_credentials() {
        let u = "https://git.example.org/api/v1/repos/o/r/contents/mail@example.txt";
        assert!(matches!(url(u), Cow::Borrowed(_)), "should not have rewritten {u}");
    }

    #[test]
    fn clean_urls_are_borrowed_not_reallocated() {
        assert!(matches!(url("https://git.example.org/api/v1/user?page=2"), Cow::Borrowed(_)));
    }

    #[test]
    fn text_replaces_a_known_secret_anywhere_it_appears() {
        let s = "connection refused while sending abcdef0123456789 to host";
        assert_eq!(
            text(s, &["abcdef0123456789"]),
            "connection refused while sending <redacted> to host"
        );
        // Too short to replace safely; would mangle unrelated text.
        assert_eq!(text("abc happened", &["abc"]), "abc happened");
    }

    /// Bug this prevents: `fjo api -X DELETE '…?secret=…&password=…&api_key=…' --dry-run` and
    /// `fjo web POST 'o/r?password=…'` printing the values, because the query had a list of its
    /// own that knew none of the names the body's did, and a percent-encoded name went unread.
    #[test]
    fn a_query_parameter_is_masked_under_every_name_a_body_field_is() {
        for name in [
            "secret",
            "password",
            "api_key",
            "auth_token",
            "pwd",
            "retype",
            "otp",
            "pass%77ord",
            "PASSWORD",
            "code",
            "sha1",
        ] {
            assert_eq!(
                url(&format!("o/r?a=1&{name}=LEAK&b=2")),
                format!("o/r?a=1&{name}={MASK}&b=2")
            );
        }
        assert_eq!(url("https://h/x?sort=token&page=2"), "https://h/x?sort=token&page=2");
        // OAuth's implicit flow puts it in the fragment.
        assert_eq!(
            url("https://h/cb#access_token=LEAK"),
            format!("https://h/cb#access_token={MASK}")
        );
        assert_eq!(url("https://h/x?token=a?b#c&d=1"), format!("https://h/x?token={MASK}&d=1"));
    }

    /// Bug this prevents: `https://bob:p@LEAK@h/x.git` printed as `https://<redacted>@LEAK@h/…`,
    /// because the userinfo was taken to end at the first `@`.
    #[test]
    fn userinfo_runs_to_the_last_at_sign_of_the_authority() {
        for leaky in [
            "https://bob:p@LEAK@h/x.git",
            "https://bob:LEAK@LEAK@LEAK@h/x.git",
            "https://bob:LEAK/LEAK@h/x.git",
            "https://bob:LEAK?LEAK@h/x.git",
            "ssh://bob:p@LEAK@h/x.git",
        ] {
            let out = url(leaky);
            assert!(!out.contains("LEAK"), "{leaky} -> {out}");
            assert!(out.ends_with(&format!("://{MASK}@h/x.git")), "{out}");
            assert_eq!(text(&format!("fatal: '{leaky}' x"), &[]), format!("fatal: '{out}' x"));
        }
        for clean in
            ["https://h:3000/a@b", "https://[::1]:3000/a@b", "https://[::1]/a@b", "https://h?x=a@b"]
        {
            assert!(matches!(url(clean), Cow::Borrowed(_)), "{clean}");
        }
    }

    /// Bug this prevents: only the first of several URLs in one value being redacted.
    #[test]
    fn every_url_in_a_list_is_redacted() {
        let cx = BodyContext::for_request("https://git.example.org/api/v1/x");
        for (list, expected) in [
            (
                "https://a:LEAK@h1/x,https://b:LEAK@h2/y",
                "https://<redacted>@h1/x,https://<redacted>@h2/y",
            ),
            ("https://a:LEAK@h1;https://b:LEAK@h2", "https://<redacted>@h1;https://<redacted>@h2"),
            ("https://h1/x?next=https://b:LEAK@h2/y", "https://h1/x?next=https://<redacted>@h2/y"),
            ("https://h1/https://b:LEAK@h2/y", "https://h1/https://<redacted>@h2/y"),
        ] {
            assert_eq!(body_value(cx, "clone_addr", list), expected);
        }
        // A receiver's URL is its credential, each one of them.
        let hooks = "https://hooks.slack.test/T/LEAK, https://git.example.org/o/r;https://b:LEAK@d.test/LEAK";
        let masked = "https://hooks.slack.test/<redacted>, https://git.example.org/o/r;https://d.test/<redacted>";
        assert_eq!(body_value(cx, "notify_urls", hooks), masked);
        assert_eq!(body_value(cx, "slack_webhook", hooks), masked);
        assert_eq!(body_value(cx, "url", "https://h/x?ids=1,2"), "https://h/<redacted>");
        assert_eq!(body_value(cx, "webhook_note", "none, thanks"), "none, thanks");
    }

    /// Bug this prevents: `{"notify_urls": ["https://hooks…"]}` printed whole, because an array's
    /// items lost the key they were under.
    #[test]
    fn an_arrays_items_are_judged_by_the_arrays_key() {
        let cx = BodyContext::for_request("https://git.example.org/api/v1/x");
        let mut v = serde_json::json!({
            "target_urls": ["https://hooks.test/LEAK", ["https://hooks.test/LEAK"]],
            "tokens": ["LEAK"], "pwd": "LEAK", "labels": ["bug", 3],
        });
        json_body(cx, &mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "target_urls": ["https://hooks.test/<redacted>", ["https://hooks.test/<redacted>"]],
                "tokens": MASK, "pwd": MASK, "labels": ["bug", 3],
            })
        );
    }

    /// As the free-text scrubber, for one long value with no spaces in it.
    #[test]
    fn redacting_a_long_list_of_urls_is_linear() {
        let list = |n| "https://b:tok@h/x?y=1,".repeat(n);
        let cx = BodyContext::for_request("https://h/");
        for key in ["clone_addr", "urls"] {
            assert_linear(key, 20_000, list, |s| {
                assert!(!body_value(cx, key, s).contains("tok"));
            });
        }
        for unit in ["https://b:t)", "//b:t@h/x,", "b:t@h/x,", "x@"] {
            let input = |n| format!("{} end", unit.repeat(n));
            assert_linear(unit, 50_000, input, |s| drop(text(s, &[])));
        }
    }

    /// Bug this prevents: a configured header's value (an access proxy's secret) printed by
    /// `--debug` because its name is not one fjo knows to be sensitive.
    #[test]
    fn a_value_marked_sensitive_is_masked_whatever_its_name() {
        let mut map = http::HeaderMap::new();
        let mut secret = http::HeaderValue::from_static("hunter2");
        secret.set_sensitive(true);
        map.insert("cf-access-client-secret", secret);
        map.insert("x-plain", http::HeaderValue::from_static("visible"));
        let shown = header_map(&map);
        let masked = ("cf-access-client-secret".to_owned(), MASK.to_owned());
        assert!(shown.contains(&masked), "{shown:?}");
        assert!(shown.contains(&("x-plain".to_owned(), "visible".to_owned())), "{shown:?}");
    }
}
