//! A host or a URL as someone typed it, read by the WHATWG URL standard.
//!
//! The one reading of a typed `[scheme://][userinfo@]host[:port][/path]` that every parser
//! shares: [`HostKey::parse`](crate::config::HostKey::parse),
//! [`InstanceUrl::parse`](super::InstanceUrl::parse), [`RepoRef`](super::RepoRef), `fjo`'s
//! `-R` host, the remote-URL parser and the client's host. The [`url`] crate does the reading,
//! as reqwest does when the request is sent: the authority ends at the first `/`, `?` or `#`,
//! and its userinfo at the last `@` inside it.
//!
//! Masking does not read through here: [`redact`](crate::http::redact) masks by a rule that
//! reads nothing, so no reading of a value here can make it mask less.
//!
//! # What is refused
//!
//! A value whose reading disagrees with what it evidently meant is refused rather than read.
//! The standard reads `https://u:pa/ss@h` as host `u` with port `pa` and `https://TOKEN/x@h` as
//! host `token` with a path; neither is what was typed, and either would put part of a password
//! where a host is printed. So [`TypedUrl::parse`] refuses:
//!
//! * a value with an `@` that does not parse at all (`u:S3cr?tZq@h` reads a port `S3cr`);
//! * an `@` after the authority of a URL that has a userinfo (`https://u:P@ss/x@h`);
//! * an `@` in the first path segment, or the query or fragment straight after the host
//!   (`https://TOKEN/x@h`);
//! * whitespace, a control character, or a `\` (which the standard reads as `/`) anywhere.
//!
//! [`TypedUrl::parse_site`] refuses any `@` after the authority, for a value that names a host
//! and a repository and nothing else. Every refusal for an `@` asks for the password's
//! characters percent-encoded, [`AMBIGUOUS_USERINFO`], as does a value that does not parse
//! with an `@` that can end a userinfo cut short: one before any further `/`, or, in a URL
//! (`scheme://` or `//`), one in the path (before any `?` or `#`) after an authority
//! `name:rest` whose `rest` is less than half digits, which cannot be a port and so is a
//! password cut short (`https://u:ab/cd/ef@h`). A host or port that fails after a userinfo read
//! whole, or before an `@` that is in a path after what is a port mistyped (at least half
//! digits: `h:30O0/o/r/src/a@x`, `h:99999/o/r/src/branch/a@b`) or in a query or a fragment, is
//! refused for what is wrong with it.

use url::{ParseError, Url};

use crate::config::hosts::{assumed_scheme, split_port};

/// Why a value whose `@` cannot be read as meant is refused, for the end of a message.
pub const AMBIGUOUS_USERINFO: &str =
    "write a `/`, `?`, `#` or `@` in a password as %2F, %3F, %23 or %40";

/// A host or a URL as typed, read. Holds no credentials: the userinfo is checked and dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedUrl<'a> {
    host: String,
    port: Option<u16>,
    scheme: bool,
    credentials: bool,
    /// `host[:port]` as typed, after any userinfo: unread, so a host saved under exactly this
    /// spelling is found as it is.
    typed_authority: &'a str,
    path: &'a str,
    /// Everything after the authority as typed: the path, the query, the fragment.
    rest: &'a str,
}

impl<'a> TypedUrl<'a> {
    /// Read `value`, written as `scheme://…`, as a scheme-relative `//…`, or without either
    /// (`[userinfo@]host[:port][/path]`, read as `https://`). Whitespace around it is ignored.
    /// The `Err` is why it is refused (see the [module docs](self)), for the end of a message.
    pub fn parse(value: &'a str) -> Result<Self, &'static str> {
        let t = value.trim();
        if t.contains(|c: char| c.is_whitespace() || c.is_control()) {
            return Err("contains a space");
        }
        if t.contains('\\') {
            return Err("contains a `\\`");
        }
        let (scheme, after) = match t.split_once("://") {
            Some((scheme, after)) if is_scheme(scheme) => (Some(scheme), after),
            Some(_) => return Err("not a URL"),
            None => (None, t.strip_prefix("//").unwrap_or(t)),
        };
        let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let (authority, rest) = after.split_at(authority_end);
        if authority.is_empty() {
            return Err("no host part");
        }
        let credentials = authority.contains('@');
        // An `@` after the `/`, `?` or `#` that ended the authority, with no further `/` before
        // it, can end a userinfo cut short at that character, part of which the standard then
        // reads as the host and port: a failure there is the password's, and the advice is to
        // encode it. An `@` past a further `/` is in a path (`/o/r/src/branch/a@b`), and a
        // userinfo read whole leaves the host and port after it to fail on their own; either
        // failure is said as it is.
        let cut_short = rest
            .get(1..)
            .and_then(|after_cut| after_cut.split_once('@'))
            .is_some_and(|(before, _)| !before.contains('/'));
        // In a URL, an authority `name:rest` with no `@` whose `rest` is mostly not digits
        // cannot be a host and a port; with an `@` after it in the path, before any `?` or `#`,
        // it is a userinfo cut short at a `/` in its password, however many path segments the
        // password's rest looks like. A `rest` at least half digits is a port mistyped
        // (`h:30O0`), an `@` in a query or a fragment is the query's or the fragment's, and
        // without a scheme `name:` is a host: each is refused for what the parser finds wrong.
        let password_like = (scheme.is_some() || t.starts_with("//"))
            && !credentials
            && !authority.starts_with('[')
            && authority.split_once(':').is_some_and(|(_, port)| {
                let digits = port.bytes().filter(u8::is_ascii_digit).count();
                !port.is_empty() && digits * 2 < port.len()
            })
            && rest[..rest.find(['?', '#']).unwrap_or(rest.len())].contains('@');
        let doubtful = |why| if cut_short || password_like { AMBIGUOUS_USERINFO } else { why };

        let typed_authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        // http or https as written, so a written port that is the other's default is kept, and
        // without a scheme the one fjo would use; anything else (`ssh`, `git`) is read with
        // https's rules for a host, which are the standard's for a domain: case-folded,
        // IDNA-mapped, an IP literal normalised.
        let read_as = match scheme {
            Some(s) if s.eq_ignore_ascii_case("http") => "http",
            Some(_) => "https",
            None => split_port(&typed_authority.to_ascii_lowercase())
                .map_or("https", |(host, port)| assumed_scheme(host, port)),
        };
        let url = Url::parse(&format!("{read_as}://{after}")).map_err(|e| doubtful(reason(e)))?;
        let host = url.host_str().filter(|h| !h.is_empty()).ok_or("no host part")?;

        let first_segment = rest.strip_prefix('/').unwrap_or(rest);
        let first_segment =
            &first_segment[..first_segment.find('/').unwrap_or(first_segment.len())];
        if (credentials && rest.contains('@')) || first_segment.contains('@') {
            return Err(AMBIGUOUS_USERINFO);
        }
        let path = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
        Ok(Self {
            host: host.to_owned(),
            port: url.port(),
            scheme: scheme.is_some(),
            credentials,
            typed_authority,
            path,
            rest,
        })
    }

    /// [`parse`](Self::parse), also refusing any `@` after the authority: for a value whose
    /// path names a subpath install and a repository, where an `@` has no place and is a
    /// password's.
    pub fn parse_site(value: &'a str) -> Result<Self, &'static str> {
        let parsed = Self::parse(value)?;
        if parsed.rest.contains('@') {
            return Err(AMBIGUOUS_USERINFO);
        }
        Ok(parsed)
    }

    /// The host, lowercased, IDNA-mapped, bracketed when it is an IPv6 literal (`[::1]`).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The port, unless none was written or it is the scheme's default (443; 80 for `http`).
    /// Without a scheme, the one fjo would use decides (`http` on port 80 and on loopback).
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The port as written, a default one too.
    pub fn written_port(&self) -> Option<u16> {
        split_port(self.typed_authority).ok()?.1
    }

    /// The port of a host fjo wrote down without its scheme, where any port there is was kept
    /// because it is not the default one.
    pub(crate) fn port_as_kept(&self) -> Option<u16> {
        if self.scheme { self.port } else { self.written_port() }
    }

    /// `host[:port]`.
    pub fn authority(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host),
            None => self.host.clone(),
        }
    }

    /// `host[:port]` as typed, without the userinfo: neither case-folded nor IDNA-mapped, a
    /// default port kept. For looking a host up as typed, where exactly a saved name selects it.
    pub fn typed_authority(&self) -> &'a str {
        self.typed_authority
    }

    /// [`typed_authority`](Self::typed_authority) without a port that is its URL's default one:
    /// once the scheme is gone nothing says whether it was. As typed where no scheme was.
    pub fn authority_as_typed(&self) -> &'a str {
        match (self.scheme, self.port, self.written_port()) {
            (true, None, Some(_)) => {
                self.typed_authority.rsplit_once(':').map_or(self.typed_authority, |(h, _)| h)
            }
            _ => self.typed_authority,
        }
    }

    /// Whether the value carried a userinfo (`user:pass@`, `TOKEN@`), now dropped.
    pub fn has_credentials(&self) -> bool {
        self.credentials
    }

    /// The path as typed, from the `/` after the authority up to any `?` or `#`; empty when
    /// there is none. As typed rather than as the standard rewrites it, so a subpath keeps its
    /// case and its percent-encoding, and a caller can slice the value it was handed.
    pub fn path(&self) -> &'a str {
        self.path
    }
}

/// `host[:port]` of `value` for a message, or empty when [`TypedUrl::parse`] refuses it.
pub fn authority_of(value: &str) -> String {
    TypedUrl::parse(value).map(|u| u.authority()).unwrap_or_default()
}

/// RFC 3986's `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
pub fn is_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Why the standard refused a value, in the words a host's refusal uses.
fn reason(e: ParseError) -> &'static str {
    match e {
        ParseError::EmptyHost => "no host part",
        ParseError::InvalidPort => "port is not a number",
        ParseError::InvalidIpv4Address => "not an IPv4 address",
        ParseError::InvalidIpv6Address => "not an IPv6 address",
        ParseError::IdnaError | ParseError::InvalidDomainCharacter => "not a host name",
        // `ParseError` is `#[non_exhaustive]`; the rest are about relative URLs and sizes, which
        // a value read as `https://…` never meets.
        _ => "not a URL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: &str) -> (String, Option<u16>, bool, &str) {
        let u = TypedUrl::parse(value).unwrap_or_else(|e| panic!("{value}: {e}"));
        (u.host().to_owned(), u.port(), u.has_credentials(), u.path())
    }

    /// The userinfo ends at the authority's last `@`, so a `:` or an `@` in a password stays in
    /// it; the authority ends at the first `/`, `?` or `#`.
    #[test]
    fn the_standard_reads_the_authority() {
        for (value, host, port, credentials, path) in [
            ("https://u:P@ssW0rdQ@h:3000/o", "h", Some(3000), true, "/o"),
            ("https://u:Kx3v:Lm8Ty@h?x=1", "h", None, true, ""),
            ("https://TOKEN@[::1]:3000/o", "[::1]", Some(3000), true, "/o"),
            ("//u:P@ss@h/o", "h", None, true, "/o"),
            ("u:P@ssW0rdQ@H.Example:443/Sub/o", "h.example", None, true, "/Sub/o"),
            ("http://h:443/o/r?x#y", "h", Some(443), false, "/o/r"),
            ("ssh://git@h:2222/o/r.git", "h", Some(2222), true, "/o/r.git"),
            (
                "https://h/o/r/contents/mail@example.txt",
                "h",
                None,
                false,
                "/o/r/contents/mail@example.txt",
            ),
            ("https://h/o/r?next=a@b", "h", None, false, "/o/r"),
            ("  h  ", "h", None, false, ""),
        ] {
            assert_eq!(read(value), (host.to_owned(), port, credentials, path), "{value}");
        }
        assert_eq!(authority_of("https://u:p@H:3000/x"), "h:3000");
        assert_eq!(authority_of("https://u:a/b@h"), "");
    }

    /// Bug this prevents: a password with a `?`, a `#` or a `/` in it read the way the standard
    /// reads it — part of it as a host, a port or a path — and printed as one. Each is refused,
    /// asking for the character percent-encoded.
    #[test]
    fn a_reading_that_is_not_what_was_typed_is_refused() {
        for value in [
            "https://u:S3cr?tZq9@h/o/r",
            "https://u:Hj4m#Kp2Wz@h",
            "https://u:Ab7k/Cd9Xy@h/o/r",
            "https://u:P@ss/x@h/o",
            "https://TOKEN/x@h/o/r",
            "//TOKEN/x@h",
            "u:S3cr?tZq@",
            "TOKEN?x@h",
            "https://u:p@h/o/r?next=a@b",
        ] {
            assert_eq!(TypedUrl::parse(value), Err(AMBIGUOUS_USERINFO), "{value}");
        }
        for (value, why) in [
            ("https://", "no host part"),
            ("h:notaport", "port is not a number"),
            ("h name", "contains a space"),
            ("https://h\\o", "contains a `\\`"),
            ("a b://h", "contains a space"),
            ("x?y://h", "not a URL"),
        ] {
            assert_eq!(TypedUrl::parse(value), Err(why), "{value}");
        }
    }

    /// Bug this prevents: a host refused with advice about percent-encoding a password when the
    /// password was read whole and the host or port after it is what is wrong. The advice is for
    /// a userinfo cut short, read as a host and a port; any other failure is given as it is.
    #[test]
    fn only_a_cut_userinfo_is_refused_with_the_encoding_advice() {
        for value in [
            "https://u:Ab7k/Cd9Xy@h",
            "https://[u:p/x@h",
            "u:S3cr?tZq@:99999",
            "https://h:99999/x@y",
            "h:99999#a?b@c/o",
            // A URL's `name:` followed by what cannot be a port is a userinfo, cut short at a
            // `/` however far before its `@`.
            "https://u:ab/cd/ef@h/o/r",
            "//u:ab/cd/ef@h",
            "https://u:p:q/x/y@h/o",
            "http://u:1abc/c/d@h",
        ] {
            assert_eq!(TypedUrl::parse(value), Err(AMBIGUOUS_USERINFO), "{value}");
        }
        // An `@` past a further `/` is in a path, not at the end of a password cut short.
        for (value, why) in [
            ("https://h:99999/o/x@y", "port is not a number"),
            ("https://[::zz]/o/r@main", "not an IPv6 address"),
            ("h:99999/o/r/src/branch/a@b", "port is not a number"),
            ("https://u:p@[::zz]/o", "not an IPv6 address"),
            ("https://u:p@/o", "no host part"),
            ("u:p@w@h:notaport/o", "port is not a number"),
            ("https://TOKEN@h:99999", "port is not a number"),
            ("//u:p@h%zz", "not a host name"),
            // Digits are a port, however wrong; without a scheme, `name:` is a host and a port.
            ("https://h:99999/o/r/src/branch/a@b", "port is not a number"),
            ("u:ab/cd/ef@h/o/r", "port is not a number"),
            ("https://u:ab/cd/ef/o/r", "port is not a number"),
            // At least half digits is a port mistyped, followed by a path with an `@` in it.
            ("https://h:30O0/o/r/src/a@x", "port is not a number"),
            ("http://u:12ab/c/d@h", "port is not a number"),
            // An `@` in the query or the fragment past a further `/` is no password's end.
            ("https://u:ab/cd/e?x=a@b", "port is not a number"),
            ("https://u:ab/cd/e#a@b", "port is not a number"),
        ] {
            assert_eq!(TypedUrl::parse(value), Err(why), "{value}");
        }
    }

    /// A site's path is a subpath and a repository, where any `@` is a password's.
    #[test]
    fn a_site_refuses_any_at_after_its_authority() {
        for value in ["https://h/o/r/contents/a@b", "ab/cd/ef@h", "https://h/o/r?next=a@b"] {
            assert_eq!(TypedUrl::parse_site(value), Err(AMBIGUOUS_USERINFO), "{value}");
        }
        assert!(TypedUrl::parse_site("https://u:p@w@h/o/r").is_ok());
        assert!(TypedUrl::parse_site("//u:p@w@h/o/r").is_ok());
        // Read by `parse`, which cannot tell a later path segment's `@` from a file name's.
        assert!(TypedUrl::parse("ab/cd/ef@h").is_ok());
    }
}
