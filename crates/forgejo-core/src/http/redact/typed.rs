//! Masking what was typed, by looking for it.
//!
//! The parent module reads credentials off a text, and a password with a space or a `://` in it, or
//! a scheme with a slash missing, can always be read another way. What is printed is made from
//! what was typed, though, and that is at hand: each credential in it is looked for in every
//! spelling a message, a request's path or a command to paste gives it.

use std::borrow::Cow;
use std::ops::Range;

use super::{MASK, SSH_SCHEMES, typed_login, userinfo_span};
use crate::http::encode;

/// The credentials in the arguments of a command line.
#[derive(Debug, Default)]
pub struct Typed(Vec<Needle>);

/// A spelling of one, up to and with its `@`, and what is printed for it.
#[derive(Debug, PartialEq, Eq)]
struct Needle {
    text: String,
    masked: String,
}

impl Typed {
    pub fn of<S: AsRef<str>>(arguments: impl IntoIterator<Item = S>) -> Self {
        let mut needles = Vec::new();
        for argument in arguments {
            let argument = argument.as_ref();
            // Nearly every argument there is.
            if !argument.contains('@') {
                continue;
            }
            // `-Rvalue`, `--repo=value` and `key=value` are quoted without what is before.
            let attached = argument.get(2..).filter(|_| argument.starts_with('-'));
            let after = argument.split_once('=').map(|(_, value)| value);
            for value in [Some(argument), attached, after].into_iter().flatten() {
                add(&mut needles, value);
            }
        }
        // One may be a part of another.
        needles.sort_by(|a, b| b.text.len().cmp(&a.text.len()).then_with(|| a.text.cmp(&b.text)));
        needles.dedup();
        Self(needles)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `text` with each masked.
    pub fn masked<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for Needle { text, masked } in &self.0 {
            if out.contains(text.as_str()) {
                out = Cow::Owned(out.replace(text.as_str(), masked));
            }
        }
        out
    }
}

/// The spellings of the credentials in `value`, as it is and as the parent module leaves it, which
/// may have masked a part.
fn add(needles: &mut Vec<Needle>, value: &str) {
    let read = [
        Cow::Borrowed(value),
        super::typed(value).into(),
        super::argument(value),
        super::urls_in_text(value),
    ];
    for value in &read {
        let Some(span) = credentials(value) else { continue };
        let (before, secret) = (&value[..span.start], &value[span]);
        if secret == MASK {
            continue;
        }
        spell(needles, "", secret, "@");
        // `owner:branch` is split at its colon.
        if let Some((_, password)) = secret.split_once(':')
            && !password.is_empty()
            && password != MASK
        {
            spell(needles, "", password, "@");
        }
        // A list is split at its commas, and each item is said on its own.
        let Some((first, last)) = secret.split_once(',').zip(secret.rsplit_once(',')) else {
            continue;
        };
        let (first, last) = (first.0, last.1);
        match first.split_once(':') {
            Some((_, password)) if !password.is_empty() => spell(needles, "", first, ""),
            None if before.ends_with('/') && !first.is_empty() => spell(needles, "/", first, ""),
            _ => {}
        }
        if !last.is_empty() {
            spell(needles, "", last, "@");
        }
    }
}

/// Every spelling of `secret` between `before` and `after`, which stay.
fn spell(needles: &mut Vec<Needle>, before: &str, secret: &str, after: &str) {
    for spelled in SPELLINGS {
        let whole = spelled(&format!("{before}{secret}{after}"));
        let kept = |part: &str| match whole.contains(part) {
            true => part.to_owned(),
            false => encode::every_byte(part),
        };
        let lead = if before.is_empty() { String::new() } else { kept(before) };
        // Where the path is as it was typed, the query after it is not.
        let trail = match after {
            "" => String::new(),
            after if whole.ends_with(after) => after.to_owned(),
            after => encode::every_byte(after),
        };
        let masked = format!("{lead}{MASK}{trail}");
        // What the parent module makes of an address inside of it.
        if let Some((start, _)) = secret.rsplit_once("://") {
            let start = spelled(&format!("{before}{start}://"));
            needles.push(Needle { text: format!("{start}{MASK}{trail}"), masked: masked.clone() });
        }
        needles.push(Needle { text: whole, masked });
    }
}

/// How a value is spelled where it is printed.
const SPELLINGS: [fn(&str) -> String; 11] = [
    str::to_owned,
    quoted,
    // In a JSON report of a message that quotes it.
    |s| quoted(&quoted(s)),
    |s| s.replace('\'', r"'\''"),
    encode::every_byte,
    |s| encode::every_byte(s).replace("%20", "+"),
    |s| encode::every_byte(s).replace("%2F", "/"),
    as_a_url_has_it,
    |s| as_a_url_has_it(&s.replace('\\', "/")),
    |s| match s.split_once('?') {
        Some((path, query)) => format!("{}?{}", as_a_url_has_it(path), encode::every_byte(query)),
        None => as_a_url_has_it(s),
    },
    // The title of a wiki's page.
    |s| encode::every_byte(&s.replace(' ', "-")),
];

fn quoted(s: &str) -> String {
    let s = format!("{s:?}");
    s[1..s.len() - 1].to_owned()
}

/// `s` in an address that was given whole, where only what no address can hold is encoded.
fn as_a_url_has_it(s: &str) -> String {
    let keep = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '`' | '{' | '}');
    let mut out = String::new();
    for c in s.chars() {
        match keep(c) {
            true => out.push(c),
            false => out.push_str(&encode::every_byte(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

/// Where the credentials in `value` are.
///
/// Past a `//` that is everything up to the last `@`, whatever is in it, unless what follows the
/// `//` can only be a host: a text may have a link in it, and an address of somebody further on.
fn credentials(value: &str) -> Option<Range<usize>> {
    let last = value.rfind('@')?;
    let mut addressed = false;
    for start in openings(value) {
        addressed = true;
        let start = login_before(value, start).unwrap_or(start);
        if start >= last {
            break;
        }
        let rest = &value[start..];
        // `// a comment`
        if rest.starts_with(char::is_whitespace) || opens_with_a_host(rest) {
            continue;
        }
        let login = !value[start..last].contains(|c: char| c == ':' || c.is_whitespace());
        if login && is_ssh(&value[..start]) {
            return None;
        }
        return Some(start..last);
    }
    if addressed {
        return None;
    }
    let bare = typed_login(value).or_else(|| userinfo_span(value))?;
    // `pkg@1.2` is a name.
    value[bare.clone()].contains(':').then_some(bare)
}

/// Where an address may start in `value`: after each `//`, and after an `https:/` that lacks one.
fn openings(value: &str) -> impl Iterator<Item = usize> {
    let schemed = |before: &str| {
        let word = before.rsplit(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
        ["http", "https", "ssh"].iter().any(|scheme| word.eq_ignore_ascii_case(scheme))
    };
    value.match_indices('/').filter_map(move |(at, _)| {
        let (before, rest) = (&value[..at], &value[at + 1..]);
        let lacks_one = before.strip_suffix(':').is_some_and(schemed) && !rest.starts_with('/');
        (before.ends_with('/') || lacks_one).then_some(at + 1)
    })
}

/// Where a login starts whose password has the `://` in it that `start` is after: `u:pw://x@h`.
fn login_before(value: &str, start: usize) -> Option<usize> {
    let lead = value[..start].strip_suffix("://")?;
    let from =
        lead.rfind(|c: char| c == '/' || c == '=' || c.is_whitespace()).map_or(0, |at| at + 1);
    let (login, password) = lead[from..].split_once(':')?;
    let scheme = ["http", "https", "ssh", "git"].iter().any(|s| password.eq_ignore_ascii_case(s));
    (!login.is_empty() && !password.is_empty() && !scheme).then_some(from)
}

/// Whether `lead` ends with a scheme under which a login alone is no credential.
fn is_ssh(lead: &str) -> bool {
    let lead = lead.to_ascii_lowercase();
    SSH_SCHEMES.iter().any(|scheme| lead.ends_with(scheme))
}

/// Whether `rest` starts with what can only be a host: it has a dot or brackets, or is this
/// machine, and no `@` or password after it.
fn opens_with_a_host(rest: &str) -> bool {
    let end = rest.find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace());
    let authority = &rest[..end.unwrap_or(rest.len())];
    let name = match authority.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => authority,
    };
    let bracketed = name.starts_with('[') && name.ends_with(']');
    let plain = !name.contains(['@', ':']) && (name.contains('.') || name == "localhost");
    bracketed || plain
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a password printed because of what is in it, or of what is wrong with
    /// the address it was typed in.
    #[test]
    fn a_typed_password_is_masked_however_it_is_spelled() {
        let shapes = [
            "https://u:PW@h.test/o/r",
            "//u:PW@h.test/o/r",
            "u:PW@h.test/o/r",
            "x=//u:PW@h.test/o/r",
            "--repo=https://u:PW@h.test/o/r",
            "see https://u:PW@h.test/o/r ok",
            "https://h.test/a?b=https://u:PW@h.test/o/r",
            "https:/u:PW@h.test/o/r",
            "https:///u:PW@h.test/o/r",
            "ssh://u:PW@h.test/o/r",
            "https://PW@h.test/o/r",
        ];
        for between in ["", " ", "/", "?", "#", "@", ":", "\\", "\"", "'", ",", ")", ">", "://"] {
            for shape in shapes {
                let value = shape.replace("PW", &format!("s3cr3t{between}z9tail"));
                let typed = Typed::of([&value]);
                let bare = value.trim_start_matches("--repo=").trim_start_matches("x=");
                for text in [
                    format!("no {value} here"),
                    format!("{value:?} is no name"),
                    format!("{:?}", format!("{bare:?} is no name")),
                    format!("GET /repos/{}", encode::every_byte(bare)),
                    format!("GET /wiki/{}", encode::every_byte(&bare.replace(' ', "-"))),
                    format!("no branch {}", bare.rsplit_once("u:").map_or("", |(_, rest)| rest)),
                    format!("unknown: {}", bare.replace(',', ", unknown: ")),
                    super::super::typed(bare),
                    super::super::urls_in_text(bare).into_owned(),
                ] {
                    let said = typed.masked(&text);
                    assert!(
                        !said.contains("s3cr3t") && !said.contains("z9tail"),
                        "{value}: {said}"
                    );
                    assert!(said.contains("h.test") || !text.contains("h.test"), "{value}: {said}");
                }
            }
        }
    }

    /// Bug this prevents: a command to paste, with a comment in it, that no longer says what was
    /// typed.
    #[test]
    fn what_is_no_password_is_left_as_it_is() {
        for text in [
            "see https://h.example/a for more, or mail me@h.example",
            "https://h.example:3000/o/r/src/branch/a@b",
            "http://localhost:3000/@me and http://[::1]:3000/@me",
            "// ask @bob",
            "ssh://git@h.example/o/r",
            "git@h.example:o/r",
            "pkg@1.2",
            "@bob: hi",
            "origin:https://h.example/@me",
            "a b",
        ] {
            assert!(Typed::of([text]).is_empty(), "{text}: {:?}", Typed::of([text]));
        }
    }
}
