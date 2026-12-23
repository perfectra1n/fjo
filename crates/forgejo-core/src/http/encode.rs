//! Percent-encoding for path parameters and query values.
//!
//! Encoding is **per-parameter**, not per-path, and that distinction is the whole reason this
//! module exists. Most Forgejo path parameters are single segments (`{owner}`, `{repo}`,
//! `{index}`) where a `/` in the value must become `%2F` or it silently changes which route
//! matches. But a handful of parameters (`filepath`, `treePath`, `ref`, `path`, `filename`)
//! carry a *whole path*, and encoding their `/` turns `GET .../contents/src/main.rs` into a
//! request for a file literally named `src/main.rs` in the root — which 404s for every
//! nested file in every repository.
//!
//! Both directions of the mistake are real, so both are unit-tested below: `src/main.rs` must
//! survive [`path_like`] intact, and an owner literally named `a/b` must come out of [`seg`]
//! as `a%2Fb`.
//!
//! Neither encoder accepts a dot segment. `.` is unreserved and `%2E` decodes straight back to
//! it, so no encoding stops `..` from climbing out of its route once a URL parser or proxy has
//! read it; [`refuse_dots`] refuses the
//! value instead, and both encoders return a `Result`.
//!
//! We hand-roll the encoder rather than take a `percent-encoding` dependency: the rule is
//! twelve lines, and the set of characters we preserve is a decision worth having in front of
//! us rather than behind a crate feature flag.

use std::borrow::Cow;

/// RFC 3986 *unreserved*: `ALPHA / DIGIT / "-" / "." / "_" / "~"`.
///
/// We deliberately preserve **only** this set and encode every other byte, including the
/// sub-delimiters (`!$&'()*+,;=`) and `:@` that a path segment is technically allowed to
/// contain. Encoding them is always safe — the server percent-decodes before matching route
/// parameters — whereas *not* encoding them depends on how each reverse proxy in front of the
/// instance normalises a URL. Correct-and-ugly beats pretty-and-conditional.
const fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Shared engine. `extra` names bytes to pass through in addition to the unreserved set.
fn encode<'a>(s: &'a str, extra: &[u8]) -> Cow<'a, str> {
    let keep = |b: u8| is_unreserved(b) || extra.contains(&b);
    if s.bytes().all(keep) {
        // The overwhelmingly common case: nothing to do, and no allocation.
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if keep(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    Cow::Owned(out)
}

/// `s` as [`seg`] writes it, for looking for it: a dot segment is no error.
pub(super) fn every_byte(s: &str) -> String {
    encode(s, b"").into_owned()
}

/// Encode a value that occupies exactly one path segment: `{owner}`, `{repo}`, `{index}`, …
///
/// `/` is encoded. If a value containing `/` reached the URL unencoded it would add a path
/// segment and match a *different* route — at best a 404, at worst a request against the
/// wrong object.
///
/// # Errors
///
/// A usage error naming the value when it is, or holds, a dot segment; see [`refuse_dots`].
pub fn seg(s: &str) -> crate::Result<Cow<'_, str>> {
    refuse_dots(s)?;
    Ok(encode(s, b""))
}

/// Encode a value that is itself a path: `filepath`, `treePath`, `ref`, `path`, `filename`.
///
/// `/` is preserved because it is structural to the value. Everything else is encoded, so a
/// filename with a space or a `#` still survives.
///
/// # Errors
///
/// A usage error naming the value when any of its segments is a dot segment; see
/// [`refuse_dots`].
pub fn path_like(s: &str) -> crate::Result<Cow<'_, str>> {
    refuse_dots(s)?;
    Ok(encode(s, b"/"))
}

/// Refuse a path value that is, or holds, a `.` or `..` segment.
///
/// URL parsers remove dot segments (RFC 3986 §5.2.4) and reverse proxies normalise them, so a
/// value `..` climbs out of its route: `DELETE repos/o/r/push_mirrors/..` arrives as
/// `DELETE repos/o/r`, which deletes the repository. Encoding cannot help, because `.` is
/// unreserved. No legitimate owner, repository, branch, tag or file path has a segment that is
/// exactly `.` or `..`, so nothing real is lost; dots inside a segment (`my.repo`, `.gitignore`,
/// `v1..2`) are untouched.
///
/// Each segment is judged by `is_dot_segment`: as the most permissive reader on the way to
/// the instance would read it, percent-decoded until nothing changes. [`seg`] sends a value
/// `%2e%2e` as `%252e%252e`, which Forgejo decodes once to the name `%2e%2e`, but a proxy that
/// decodes twice reads `..`; one segment's `;` parameters are dropped by a servlet-style front
/// end, so `..;` is `..` to it. Safety wins over the rare name: a name that decodes to `.` or
/// `..` in any of those ways, including one literally spelled with %-escapes, cannot be
/// addressed through fjo.
///
/// Called by [`seg`] and [`path_like`], so every path the API client builds is checked before
/// a request exists.
///
/// # Errors
///
/// A usage error (exit 2) quoting the value.
pub fn refuse_dots(s: &str) -> crate::Result<()> {
    if !s.split('/').any(is_dot_segment) {
        return Ok(());
    }
    Err(crate::error::usage(format!(
        "{:?} cannot be a part of a request path: read as a URL, `.` and `..` mean \"this \
         directory\" and \"the one above\", so the request would act on a different resource \
         than the one named. A name that decodes to `.` or `..` (including one spelled with \
         %-escapes, or followed by `;`) cannot be addressed safely",
        crate::http::redact::typed(s)
    )))
}

/// Whether one raw path segment reads as `.` or `..` to some server or proxy on the way:
/// percent-decoded until a pass changes nothing (a proxy may decode twice), split on any `/` or `\`
/// that decoding produced (a proxy may decode `%2F`), and with each part's `;` path parameters
/// dropped (a servlet-style front end reads `..;x` as `..`).
///
pub(crate) fn is_dot_segment(raw: &str) -> bool {
    raw.contains(['.', '%'])
        && fully_decoded(raw).split(is_separator).any(|part| {
            part.split(|&b| b == b';').next().is_some_and(|head| head == b"." || head == b"..")
        })
}

/// Whether one segment of a URL fjo did not build may leave the path it is under: any `..`, read
/// as [`is_dot_segment`] reads one, or a segment that is nothing but `.`. A `.` beside an encoded
/// `/` (`.%2Fnotes`, a file path in one segment) goes nowhere.
pub(crate) fn climbs(raw: &str) -> bool {
    is_dot_segment(raw) && {
        let read = fully_decoded(raw);
        !read.iter().any(is_separator)
            || read.split(is_separator).any(|p| p.split(|&b| b == b';').next() == Some(b".."))
    }
}

fn is_separator(b: &u8) -> bool {
    matches!(b, b'/' | b'\\')
}

/// `s` percent-decoded until a pass changes nothing, bounded so a hostile value cannot spin.
fn fully_decoded(s: &str) -> Vec<u8> {
    let mut cur = s.as_bytes().to_vec();
    // Each pass that changes anything shortens the value by at least two bytes.
    for _ in 0..=s.len() / 2 {
        let next = percent_decoded(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

/// A URL path the way whatever routes it may read it: decoded once, with `\\` for `/`.
pub fn path_as_routed(path: &str) -> String {
    String::from_utf8_lossy(&percent_decoded(path.as_bytes())).replace('\\', "/")
}

/// One pass of `%XX` decoding; a `%` not followed by two hex digits stays as it is.
fn percent_decoded(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(hi), Some(lo)) =
                (b.get(i + 1).copied().and_then(unhex), b.get(i + 2).copied().and_then(unhex))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Encode a query-string key or value.
///
/// Space becomes `%20`, never `+`. `+` only means space in `application/x-www-form-urlencoded`,
/// and a Go server reading `r.URL.Query()` does apply that rule — which means a literal `+`
/// in a search term (`c++`) would silently become a space if we did not encode it.
pub fn query(s: &str) -> Cow<'_, str> {
    encode(s, b"")
}

/// Decode a query-string key or value the way the server will read it.
///
/// The inverse of [`query`], and it exists for one job: a query string a *user* typed has to be
/// re-emitted through [`query_string`] without double-encoding. `?q=a%20b` must reach the
/// instance as `q=a%20b`; feeding the raw `a%20b` back through [`query`] yields `a%2520b`, a
/// literal search for the six characters `a%20b`.
///
/// `+` decodes to a space, because that is what a Go server's `r.URL.Query()` does. Preserving
/// it as a literal `+` would keep *our* bytes intact at the cost of changing the value the
/// instance actually sees. Re-encoding then spells that space `%20`, which Go reads back as a
/// space: the round trip preserves the meaning rather than the spelling.
///
/// A `%` that does not begin a valid escape stays a literal `%` — what browsers do, and what
/// whoever typed `?q=100%` meant; it re-encodes to `%25`, so the instance receives the percent
/// sign they asked for. [`None`] is returned only for escapes that decode to bytes which are not
/// UTF-8 and therefore cannot be carried in the `String` a query list holds.
pub fn decode_query(s: &str) -> Option<Cow<'_, str>> {
    if !s.contains(['%', '+']) {
        // The overwhelmingly common case: nothing to decode, and no allocation.
        return Some(Cow::Borrowed(s));
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => match (unhex(b[i + 1]), unhex(b[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push((hi << 4) | lo);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().map(Cow::Owned)
}

const fn unhex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Encode a `application/x-www-form-urlencoded` body value, where `+` for space is the
/// convention. Used only for [`super::Body::Form`].
pub fn form(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b if is_unreserved(b) => out.push(b as char),
            b => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Join an ordered query list into a query string, without the leading `?`.
///
/// The list is ordered, not a map, because repeated keys are legal in this API (`labels=bug&
/// labels=ci`). Collapsing them into a map would silently drop all but one.
pub fn query_string<'a, I, K, V>(pairs: I) -> String
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str> + 'a,
    V: AsRef<str> + 'a,
{
    let mut out = String::new();
    for (k, v) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&query(k.as_ref()));
        out.push('=');
        out.push_str(&query(v.as_ref()));
    }
    out
}

/// `query` (without its `?`) less every pair whose name, decoded, is one of `keys`. The pairs
/// kept are kept byte for byte and in order: a signed URL is signed over their exact spelling.
pub(crate) fn query_without(query: &str, keys: &[&str]) -> String {
    query
        .split('&')
        .filter(|pair| {
            !pair.is_empty()
                && !url::form_urlencoded::parse(pair.as_bytes())
                    .next()
                    .is_some_and(|(name, _)| keys.contains(&name.as_ref()))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Fills every `{name}` placeholder in a path template.
///
/// `fill` gets each placeholder's name, in order, and returns its replacement **already
/// encoded**: encoding is per parameter (see the module comment), so it is the caller's to
/// choose, usually [`seg`] or [`path_like`]. Text outside the braces is copied verbatim, which
/// is what keeps the `.` in `{index}.{diffType}` a literal rather than part of a value. A `{`
/// with no `}` after it is answered with `unclosed()`, at the point the walk reaches it.
///
/// # Errors
///
/// The first error `fill` returns, or `unclosed()` for an unterminated placeholder.
pub fn fill_placeholders<E>(
    template: &str,
    unclosed: impl FnOnce() -> E,
    mut fill: impl FnMut(&str) -> Result<String, E>,
) -> Result<String, E> {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some((name, after)) = rest[open + 1..].split_once('}') else {
            return Err(unclosed());
        };
        out.push_str(&fill(name)?);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_without_drops_only_the_named_pairs_and_keeps_the_rest_verbatim() {
        let q = "page=2&sudo=bob&X-Amz-Signature=a%2Fb&su%64o=eve&&flag&sudo";
        assert_eq!(query_without(q, &["sudo"]), "page=2&X-Amz-Signature=a%2Fb&flag");
        assert_eq!(
            query_without(q, &[]),
            "page=2&sudo=bob&X-Amz-Signature=a%2Fb&su%64o=eve&flag&sudo"
        );
        assert_eq!(query_without("", &["sudo"]), "");
    }

    fn fill_ok(template: &str) -> Result<String, String> {
        fill_placeholders(
            template,
            || "unclosed".to_owned(),
            |name| Ok(seg(&format!("<{name}/>")).map_err(|e| e.to_string())?.into_owned()),
        )
    }

    #[test]
    fn fill_placeholders_copies_literal_text_and_encodes_nothing_itself() {
        assert_eq!(fill_ok("/repos/x/y").as_deref(), Ok("/repos/x/y"));
        assert_eq!(fill_ok("").as_deref(), Ok(""));
        // The dotted route: the `.` between two placeholders stays literal.
        assert_eq!(
            fill_ok("/pulls/{index}.{diffType}").as_deref(),
            Ok("/pulls/%3Cindex%2F%3E.%3CdiffType%2F%3E")
        );
        assert_eq!(fill_ok("{a}{b}").as_deref(), Ok("%3Ca%2F%3E%3Cb%2F%3E"));
        assert_eq!(fill_ok("/x/{}").as_deref(), Ok("/x/%3C%2F%3E"));
    }

    #[test]
    fn fill_placeholders_reports_an_unclosed_brace_and_the_first_fill_error() {
        assert_eq!(fill_ok("/repos/{owner"), Err("unclosed".to_owned()));
        // A fill error earlier in the walk wins over a later unclosed brace.
        let r = fill_placeholders(
            "/{bad}/{tail",
            || "unclosed",
            |name| Err::<String, _>(if name == "bad" { "bad" } else { "other" }),
        );
        assert_eq!(r, Err("bad"));
        // Placeholders before the unclosed brace are filled; a name runs to the first `}`.
        let mut seen = Vec::new();
        let r = fill_placeholders(
            "/{a}/{b{c}/{d",
            || "unclosed",
            |name| {
                seen.push(name.to_owned());
                Ok::<_, &str>(String::new())
            },
        );
        assert_eq!(r, Err("unclosed"));
        assert_eq!(seen, ["a", "b{c"]);
    }

    /// The `get-contents` 404: encoding `/` in a path-like parameter asks for a file named
    /// `src/main.rs` in the repository root instead of `main.rs` inside `src/`.
    #[test]
    fn path_like_preserves_slashes_so_nested_files_resolve() {
        assert_eq!(path_like("src/main.rs").unwrap(), "src/main.rs");
        assert_eq!(path_like("a/b/c/d.txt").unwrap(), "a/b/c/d.txt");
        // Still encodes everything else, so a space in a filename survives.
        assert_eq!(path_like("docs/my notes.md").unwrap(), "docs/my%20notes.md");
    }

    /// The mirror-image bug: a single-segment parameter whose value contains `/` would add a
    /// path segment and match a different route entirely.
    #[test]
    fn seg_encodes_slashes_so_a_weird_owner_cannot_change_the_route() {
        assert_eq!(seg("a/b").unwrap(), "a%2Fb");
        assert_eq!(seg("perf3ct").unwrap(), "perf3ct");
        assert_eq!(seg("my.repo-1_x~").unwrap(), "my.repo-1_x~");
    }

    #[test]
    fn seg_encodes_reserved_and_non_ascii() {
        assert_eq!(seg("a b").unwrap(), "a%20b");
        assert_eq!(seg("a#b?c").unwrap(), "a%23b%3Fc");
        assert_eq!(seg("a:b@c").unwrap(), "a%3Ab%40c");
        assert_eq!(seg("é").unwrap(), "%C3%A9");
        assert_eq!(seg("100%").unwrap(), "100%25");
    }

    /// A `+` in a query value must arrive as a literal `+`, or searching for `c++` silently
    /// searches for `c  `.
    #[test]
    fn query_encodes_plus_rather_than_treating_it_as_space() {
        assert_eq!(query("c++"), "c%2B%2B");
        assert_eq!(query("a b"), "a%20b");
    }

    #[test]
    fn form_uses_plus_for_space() {
        assert_eq!(form("hello world"), "hello+world");
        assert_eq!(form("c++"), "c%2B%2B");
    }

    /// Repeated keys must both survive: `labels` is legal more than once.
    #[test]
    fn query_string_keeps_repeated_keys_in_order() {
        let q = query_string([("labels", "bug"), ("labels", "ci"), ("state", "open")]);
        assert_eq!(q, "labels=bug&labels=ci&state=open");
    }

    /// The double-encoding bug: a query a user typed is decoded before it re-enters the
    /// structured list, so `?q=a%20b` leaves through [`query_string`] as `q=a%20b` and not as
    /// `q=a%2520b` — a literal search for the six characters `a%20b`.
    #[test]
    fn a_user_typed_escape_survives_a_decode_and_re_encode_round_trip() {
        for typed in ["a%20b", "c%2B%2B", "plain", "%C3%A9", "a%2Fb", "100%25"] {
            let decoded = decode_query(typed).expect("valid UTF-8");
            assert_eq!(query(&decoded), typed, "round trip of {typed}");
        }
    }

    /// `+` means space to a Go server, so decoding it as a literal `+` would preserve our bytes
    /// while changing the value the instance searches for. The spelling moves to `%20`; the
    /// meaning does not move at all.
    #[test]
    fn plus_decodes_to_space_because_that_is_what_the_server_reads() {
        assert_eq!(decode_query("a+b").unwrap(), "a b");
        assert_eq!(query(&decode_query("a+b").unwrap()), "a%20b");
        // And a `+` the user escaped is a real `+`, which must survive as one.
        assert_eq!(decode_query("c%2B%2B").unwrap(), "c++");
    }

    /// A stray `%` is what someone typing `?q=100%` meant, not an error. It re-encodes to
    /// `%25`, so the instance receives the percent sign rather than a truncated term.
    #[test]
    fn a_stray_percent_is_a_literal_percent() {
        assert_eq!(decode_query("100%").unwrap(), "100%");
        assert_eq!(decode_query("%zz").unwrap(), "%zz");
        assert_eq!(query(&decode_query("100%").unwrap()), "100%25");
    }

    /// An escape that decodes to non-UTF-8 has no `String` representation, so it is reported
    /// rather than silently replaced — a lossy `U+FFFD` would re-encode to three bytes the user
    /// never typed.
    #[test]
    fn a_non_utf8_escape_is_reported_rather_than_mangled() {
        assert!(decode_query("%FF").is_none());
        assert!(decode_query("ok%C3%28").is_none());
    }

    /// `fjo mirror delete .. --yes` was `DELETE repos/o/r/push_mirrors/..`, which every URL
    /// parser on the way normalises to `DELETE repos/o/r`: the repository itself. A dot segment
    /// in any spelling a server or proxy may decode is refused before a request exists.
    #[test]
    fn a_dot_segment_in_any_spelling_is_refused() {
        let dots = [
            ".",
            "..",
            "%2e",
            "%2E",
            "%2e%2e",
            "%2E%2E",
            "%2e%2E",
            ".%2e",
            ".%2E",
            "%2e.",
            "%2E.",
            "%252e",
            "%252e%252e",
            "a/..",
            "../x",
            "a%2F..",
            "./",
            // A servlet-style front end drops a segment's `;` parameters before resolving it.
            "..;",
            ".;x",
            "%2e%2e;x",
            "..%3B",
            "a/..;/admin",
        ];
        for value in dots {
            let e = seg(value).expect_err(value);
            assert_eq!(e.exit_code(), 2, "{value}");
            assert!(e.to_string().contains(&format!("{value:?}")), "{value}: {e}");
            assert!(e.to_string().contains("%-escapes"), "{value}: {e}");
            assert!(path_like(value).is_err(), "path_like {value}");
        }
        for value in ["src/../../x", "a/./b", "a/%2e%2e", "a/..;/b"] {
            assert!(path_like(value).is_err(), "path_like {value}");
        }
    }

    /// Dots that are not a whole segment are ordinary names: a repository `my.repo`, a file
    /// `.gitignore`, a tag `v1.0..2`, a branch `..x`.
    #[test]
    fn dots_inside_a_segment_are_ordinary_text() {
        for value in [
            "my.repo",
            ".gitignore",
            "...",
            "v1.0..2",
            "..x",
            "x..",
            "%2e%2e%2e",
            ".git",
            "a;..",
            ";",
            "...;x",
        ] {
            assert_eq!(seg(value).expect(value), encode(value, b""), "{value}");
        }
        assert_eq!(path_like("a/.github/x.yml").expect("dotfile dir"), "a/.github/x.yml");
    }

    /// What a server-written URL path reads as to a proxy that decodes `%2F`, or decodes twice.
    #[test]
    fn a_decoded_dot_segment_is_found_in_any_spelling() {
        for s in ["..", "a%2F..%2Fb", "%252e%252e", "%2e", ".", "..;", "%2e%2e;x", "%252e%252e;x"] {
            assert!(is_dot_segment(s), "{s}");
        }
        for s in ["a", "v1..2", ".gitignore", "%2e%2e%2e", "", "a;..", "...;"] {
            assert!(!is_dot_segment(s), "{s}");
        }
    }

    #[test]
    fn empty_input_is_borrowed_and_empty() {
        assert!(matches!(seg(""), Ok(Cow::Borrowed(""))));
        assert!(matches!(path_like("plain"), Ok(Cow::Borrowed("plain"))));
    }
}
