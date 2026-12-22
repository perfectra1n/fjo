//! The issues that an inline comment mentions.
//!
//! Forgejo files a comment on the timeline of each issue that its text refers to, with the text, the
//! moment the comment is stored (`AddCrossReferences` in `models/issues/issue_xref.go`), and shows
//! it there to everybody who can read that issue. It does so for a comment of a pending review too,
//! which is not shown on the pull request itself yet.
//!
//! [`first`] knows the forms of `modules/references`: `#12`, `!12`, `owner/repo#12`, and the URL of
//! an issue or pull request, with or without a closing word before them. It finds more than
//! Forgejo does, never less: that one takes the Markdown apart first, so a reference in a code
//! block counts here and not there, and so does an issue that does not exist.

use forgejo_core::types::ids::IssueIndex;

/// The first reference in `text` to another issue than `this`, on the instance at `host`.
pub fn first(text: &str, this: IssueIndex, host: Option<&str>) -> Option<String> {
    let marks = text.char_indices().filter(|(_, c)| matches!(c, '#' | '!'));
    let short = marks.filter_map(|(at, _)| by_number(text, at, this)).next();
    let paths = ["/issues/", "/pulls/"];
    short.or_else(|| {
        paths
            .into_iter()
            .flat_map(|path| text.match_indices(path))
            .find_map(|(at, path)| by_url(text, at, path.len(), host))
    })
}

/// The reference whose `#` or `!` is at `at`.
fn by_number(text: &str, at: usize, this: IssueIndex) -> Option<String> {
    let (before, after) = (&text[..at], &text[at + 1..]);
    // A line break that Markdown makes nothing of leaves the two halves joined.
    let after = after.trim_start_matches('\\').trim_start_matches([' ', '\r', '\n', '\t']);
    let broken = text.len() - at - 1 - after.len();
    if broken > 0 && !text[at + 1..][..broken].contains('\n') {
        return None;
    }
    let digits = leading_digits(after);
    if digits.is_empty() || after[digits.len()..].starts_with(char::is_alphanumeric) {
        return None;
    }
    let name = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
    let repo = before.trim_end_matches(name).len();
    let repo = &before[repo..];
    let glued = before.ends_with(char::is_alphanumeric);
    if glued && !repo.contains('/') {
        return None;
    }
    let itself = !repo.contains('/') && digits.parse() == Ok(this.get());
    let mark = &text[at..=at];
    (!itself).then(|| format!("{}{mark}{digits}", if glued { repo } else { "" }))
}

/// The reference by a URL whose `/issues/` or `/pulls/`, of `len` bytes, is at `at`: one on this
/// instance, or one that does not say where.
fn by_url(text: &str, at: usize, len: usize, host: Option<&str>) -> Option<String> {
    let digits = leading_digits(&text[at + len..]);
    if digits.is_empty() {
        return None;
    }
    let start = text[..at].rfind(|c: char| c.is_whitespace() || "()[]<>|\"'".contains(c));
    let start = start.map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    let url = &text[start..at];
    // Two addresses can be glued together by what is no space, so it is one of another instance only
    // when no part of it names this one.
    let theirs = |rest: &str| {
        let theirs = rest.split('/').next().unwrap_or_default();
        host.is_some_and(|ours| !theirs.contains('@') && !theirs.eq_ignore_ascii_case(ours))
    };
    let elsewhere = url.contains("//") && url.split("//").skip(1).all(theirs);
    (!elsewhere).then(|| text[start..at + len + digits.len()].to_owned())
}

fn leading_digits(text: &str) -> &str {
    &text[..text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> Option<String> {
        first(text, "42".parse().unwrap(), Some("forge.test:3000"))
    }

    /// Bug this prevents: a comment meant to stay private shown to everybody who can read an issue
    /// it mentions. The forms are those of Forgejo's own `references_test.go`.
    #[test]
    fn every_form_that_forgejo_takes_for_a_reference_is_one() {
        for (text, mention) in [
            ("#12", "#12"),
            ("see #12.", "#12"),
            ("(!12)", "!12"),
            ("[#12]", "#12"),
            ("'#12'", "#12"),
            ("fixes #12, closes: #13", "#12"),
            ("**#12**", "#12"),
            ("a\n#12\nb", "#12"),
            ("#\\\n12", "#12"),
            ("#  \n12", "#12"),
            ("as in user3/repo4.x#200", "user3/repo4.x#200"),
            ("closes org/repo!7", "org/repo!7"),
            ("org/repo#42", "org/repo#42"),
            ("https://forge.test:3000/o/r/issues/3", "https://forge.test:3000/o/r/issues/3"),
            ("[x](http://FORGE.test:3000/o/r/pulls/7/files)", "http://FORGE.test:3000/o/r/pulls/7"),
            ("[x](/o/r/issues/3)", "/o/r/issues/3"),
            (
                "<https://forge.test:3000/sub/o/r/issues/3>",
                "https://forge.test:3000/sub/o/r/issues/3",
            ),
            // In a table, and glued to the address before it.
            (
                "|https://github.com/x/y|http://forge.test:3000/a/b/issues/3|",
                "http://forge.test:3000/a/b/issues/3",
            ),
            ("|https://github.com/x/y|/a/b/issues/3|", "/a/b/issues/3"),
            (
                "https://github.com/x/y,http://forge.test:3000/a//b/issues/3",
                "https://github.com/x/y,http://forge.test:3000/a//b/issues/3",
            ),
            // Not taken apart as Forgejo does, and so not trusted to be none.
            ("`#12`", "#12"),
            ("#42 and #12", "#12"),
        ] {
            assert_eq!(of(text).as_deref(), Some(mention), "{text:?}");
        }
    }

    #[test]
    fn what_cannot_be_a_reference_is_not_asked_about() {
        for text in [
            "",
            "why?",
            "wow! 3 things",
            "# 12 monkeys",
            "in C#7",
            "#12ab",
            "color: #fff",
            "x != y, !ok",
            // The pull request the comment is on.
            "as #42 says",
            "https://github.com/o/r/issues/3",
            "[x](https://codeberg.org/o/r/pulls/3)",
            "|https://forge.test:3000/o/r|https://github.com/o//r/issues/3|",
            "o/r/issues/new",
        ] {
            assert_eq!(of(text), None, "{text:?}");
        }
    }
}
