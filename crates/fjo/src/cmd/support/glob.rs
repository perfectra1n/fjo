//! Path globs, as git and a shell read them: `*`, `?` and `[a-z]` stop at a `/`, `**` as a whole
//! part of the path crosses it (`src/**/mod.rs` matches `src/mod.rs` too), `[!a]` and `[^a]`
//! negate, `{a,b}` is either, and `\` escapes.
//!
//! Hand-written instead of the `globset` crate, which brings the whole `regex` engine into the
//! binary for patterns this short. The globs of a protection rule are Forgejo's own and are read by
//! [`crate::cmd::protection::glob`].
//!
//! Matching is memoised over (pattern position, text position), so it is linear in the product
//! of the two lengths, never exponential, whatever the pattern (`*a*a*a*b`).

/// The characters that make a pattern a glob rather than a name.
const META: &[char] = &['*', '?', '[', '{'];

/// Whether `pattern` has a wildcard, a class or braces in it: a glob, where a pattern without
/// any is a name.
pub fn is_glob(pattern: &str) -> bool {
    pattern.contains(META)
}

/// One piece of a compiled pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(char),
    /// `?`.
    One,
    /// `*`.
    Star,
    /// `**`, alone or between separators.
    Globstar,
    /// `**/`: nothing, or any run of whole directories.
    Dirs,
    /// `[...]`: inclusive ranges, negated with `!` or `^`.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

/// The most alternatives `{a,b}` may expand to, so a pattern cannot ask for millions.
const MAX_ALTERNATIVES: usize = 256;

/// A compiled glob: one token sequence per brace alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    alternatives: Vec<Vec<Token>>,
}

impl Glob {
    /// Compile `pattern`, or say what is wrong with it: an unclosed `[` or `{`, a trailing `\`,
    /// or too many brace alternatives.
    pub fn new(pattern: &str) -> Result<Self, String> {
        let alternatives =
            expand(pattern)?.iter().map(|one| tokens(one)).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { alternatives })
    }

    /// Whether the whole of `text` matches.
    pub fn matches(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        self.alternatives.iter().any(|tokens| Matcher::new(tokens, &text, Some('/')).run())
    }

    /// [`Glob::matches`] for the name of one thing rather than a path: a `/` in it is a character
    /// like any other, which `*` matches too.
    pub fn matches_name(&self, name: &str) -> bool {
        let name: Vec<char> = name.chars().collect();
        self.alternatives.iter().any(|tokens| Matcher::new(tokens, &name, None).run())
    }
}

/// `{a,b}` expanded into every combination, nested braces included; `\{` stays literal. For a
/// caller that treats each alternative by its own shape (whether it has a `/`, say).
pub fn expand(pattern: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let Some((open, close)) = outer_braces(&chars)? else { return Ok(vec![pattern.to_owned()]) };
    let prefix: String = chars[..open].iter().collect();
    let suffix: String = chars[close + 1..].iter().collect();
    let mut out = Vec::new();
    for choice in split_top_level(&chars[open + 1..close]) {
        for rest in expand(&format!("{prefix}{choice}{suffix}"))? {
            out.push(rest);
            if out.len() > MAX_ALTERNATIVES {
                return Err(format!(
                    "{pattern:?} expands to more than {MAX_ALTERNATIVES} patterns"
                ));
            }
        }
    }
    Ok(out)
}

/// The first top-level `{`, and its matching `}`, skipping escapes and classes.
fn outer_braces(chars: &[char]) -> Result<Option<(usize, usize)>, String> {
    let mut i = 0;
    let mut open = None;
    let mut depth = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '[' => i = class_end(chars, i).unwrap_or(i),
            '{' => {
                if depth == 0 {
                    open = Some(i);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return Ok(open.map(|o| (o, i)));
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth > 0 {
        let raw: String = chars.iter().collect();
        return Err(format!("{raw:?} has a '{{' with no '}}'"));
    }
    Ok(None)
}

/// The text between braces, split at its top-level commas: not one escaped, inside nested
/// braces, or inside a `[...]` class, which is copied whole.
fn split_top_level(inner: &[char]) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0usize;
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        let mut end = i;
        match c {
            '\\' => end = (i + 1).min(inner.len() - 1),
            '[' => end = class_end(inner, i).unwrap_or(i),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(String::new());
                i += 1;
                continue;
            }
            _ => {}
        }
        if let Some(part) = parts.last_mut() {
            part.extend(&inner[i..=end]);
        }
        i = end + 1;
    }
    parts
}

/// Where the class opened at `start` closes. A `]` right after `[` or `[!` is a member.
fn class_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if matches!(chars.get(i), Some('!' | '^')) {
        i += 1;
    }
    if chars.get(i) == Some(&']') {
        i += 1;
    }
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            ']' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// One brace-free pattern as tokens.
fn tokens(pattern: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                let next = chars.get(i + 1).ok_or_else(|| format!("{pattern:?} ends in '\\'"))?;
                out.push(Token::Literal(*next));
                i += 2;
            }
            '?' => {
                out.push(Token::One);
                i += 1;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                let at_start = i == 0 || chars[i - 1] == '/';
                i += 2;
                while chars.get(i) == Some(&'*') {
                    i += 1;
                }
                // `**` only as a whole path component: before a `/` it is any run of
                // directories, at the end anything below; inside a component (`a**`, `**x`) it is
                // a plain `*`, as `.gitignore` reads it.
                if at_start && chars.get(i) == Some(&'/') {
                    out.push(Token::Dirs);
                    i += 1;
                } else if at_start && i == chars.len() {
                    out.push(Token::Globstar);
                } else {
                    out.push(Token::Star);
                }
            }
            '*' => {
                out.push(Token::Star);
                i += 1;
            }
            '[' => {
                let end = class_end(&chars, i)
                    .ok_or_else(|| format!("{pattern:?} has a '[' with no ']'"))?;
                out.push(class(&chars[i + 1..end]));
                i = end + 1;
            }
            c => {
                out.push(Token::Literal(c));
                i += 1;
            }
        }
    }
    Ok(out)
}

/// The members between `[` and `]`.
fn class(body: &[char]) -> Token {
    let (negated, body) = match body.split_first() {
        Some(('!' | '^', rest)) => (true, rest),
        _ => (false, body),
    };
    // Each member with whether it was escaped: only an unescaped `-` makes a range, so `[a\-z]`
    // is the three characters `a`, `-` and `z`.
    let mut members = Vec::new();
    let mut chars = body.iter().copied();
    while let Some(c) = chars.next() {
        members.push(if c == '\\' { (chars.next().unwrap_or('\\'), true) } else { (c, false) });
    }
    let mut ranges = Vec::new();
    let mut i = 0;
    while let Some(&(lo, _)) = members.get(i) {
        match (members.get(i + 1), members.get(i + 2)) {
            (Some(('-', false)), Some(&(hi, _))) => {
                ranges.push((lo, hi));
                i += 3;
            }
            _ => {
                ranges.push((lo, lo));
                i += 1;
            }
        }
    }
    Token::Class { negated, ranges }
}

/// The memoised walk of one token sequence over one text.
struct Matcher<'a> {
    tokens: &'a [Token],
    text: &'a [char],
    /// What `*`, `?` and a class stop at.
    separator: Option<char>,
    /// `failed[t * (text.len() + 1) + i]`: token `t` at text position `i` is known not to match.
    failed: Vec<bool>,
}

impl<'a> Matcher<'a> {
    fn new(tokens: &'a [Token], text: &'a [char], separator: Option<char>) -> Self {
        let failed = vec![false; (tokens.len() + 1) * (text.len() + 1)];
        Self { tokens, text, separator, failed }
    }

    fn run(&mut self) -> bool {
        self.at(0, 0)
    }

    fn at(&mut self, t: usize, i: usize) -> bool {
        let slot = t * (self.text.len() + 1) + i;
        if self.failed.get(slot).copied().unwrap_or(false) {
            return false;
        }
        let ok = self.step(t, i);
        if !ok && let Some(failed) = self.failed.get_mut(slot) {
            *failed = true;
        }
        ok
    }

    fn step(&mut self, t: usize, i: usize) -> bool {
        let Some(token) = self.tokens.get(t) else { return i == self.text.len() };
        let here = self.text.get(i).copied();
        match token {
            Token::Literal(c) => here == Some(*c) && self.at(t + 1, i + 1),
            Token::One => here.is_some() && here != self.separator && self.at(t + 1, i + 1),
            Token::Class { negated, ranges } => {
                let Some(c) = here else { return false };
                let inside = ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c));
                inside != *negated && here != self.separator && self.at(t + 1, i + 1)
            }
            Token::Star => {
                // Zero characters, or one more and stay on the star.
                self.at(t + 1, i) || (here.is_some() && here != self.separator && self.at(t, i + 1))
            }
            Token::Globstar => self.at(t + 1, i) || (here.is_some() && self.at(t, i + 1)),
            Token::Dirs => {
                // Nothing, or through the end of a later `/`.
                let text = self.text;
                self.at(t + 1, i)
                    || (i..text.len()).filter(|j| text[*j] == '/').any(|j| self.at(t + 1, j + 1))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `a**` crossing `/`, as `**` does only as a whole path
    /// component (`src/**`, `**/mod.rs`, `a/**/b`); elsewhere it is a plain `*`, as in
    /// `.gitignore`.
    #[test]
    fn a_double_star_inside_a_component_is_a_single_star() {
        let g = Glob::new("src/a**/x.rs").unwrap();
        assert!(g.matches("src/ab/x.rs"));
        assert!(!g.matches("src/a/b/x.rs"), "does not cross /");
        let g = Glob::new("**x.rs").unwrap();
        assert!(g.matches("ax.rs") && !g.matches("d/ax.rs"));
        assert!(Glob::new("src/**").unwrap().matches("src/a/b"));
        assert!(Glob::new("**/mod.rs").unwrap().matches("a/b/mod.rs"));
        assert!(Glob::new("a/**/b").unwrap().matches("a/x/y/b"));
    }

    /// Bug this prevents: a `,` inside a class split the alternatives, so `{a[,]b,c}` became
    /// `a[`, `]b` and `c`. A class is one piece, its commas included.
    #[test]
    fn a_comma_in_a_class_does_not_split_braces() {
        let glob = Glob::new("{a[,]b,c}").unwrap();
        assert!(glob.matches("a,b"));
        assert!(glob.matches("c"));
        assert!(!glob.matches("a[") && !glob.matches("]b"));
    }

    fn path(pattern: &str, text: &str) -> bool {
        Glob::new(pattern).expect(pattern).matches(text)
    }

    #[test]
    fn a_star_stops_at_a_slash() {
        assert!(path("*.rs", "main.rs"));
        assert!(!path("*.rs", "src/main.rs"));
        assert!(path("src/*.rs", "src/main.rs"));
        assert!(!path("ci/*", "ci/a/b"));
    }

    #[test]
    fn a_globstar_crosses_directories_including_none() {
        assert!(path("src/**/mod.rs", "src/mod.rs"));
        assert!(path("src/**/mod.rs", "src/a/b/mod.rs"));
        assert!(path("**/mod.rs", "mod.rs"));
        assert!(path("docs/**", "docs/a/b.md"));
        assert!(!path("src/**/mod.rs", "lib/mod.rs"));
    }

    /// An escaped `-` in a class is the character, not a range.
    #[test]
    fn an_escaped_hyphen_in_a_class_is_a_member() {
        for hit in ["v0.txt", "v-.txt", "v9.txt"] {
            assert!(path("v[0\\-9].txt", hit), "{hit}");
        }
        assert!(!path("v[0\\-9].txt", "v5.txt"));
        assert!(path("v[0-9].txt", "v5.txt"), "an unescaped `-` is still a range");
        assert!(path("v[a-].txt", "v-.txt"), "a trailing `-` is a member");
    }

    #[test]
    fn question_marks_classes_braces_and_escapes() {
        assert!(path("a?c", "abc"));
        assert!(!path("a?c", "a/c"));
        assert!(path("[a-c]x", "bx"));
        assert!(!path("[!a-c]x", "bx") && !path("[^a-c]x", "bx") && path("[^a-c]x", "zx"));
        assert!(path("[]]", "]"));
        assert!(path("*.{rs,toml}", "Cargo.toml"));
        assert!(path("{src,lib}/{a,b}.rs", "lib/b.rs"));
        assert!(!path("*.{rs,toml}", "x.md"));
        assert!(path(r"\*", "*"));
        assert!(!path(r"\*", "x"));
    }

    #[test]
    fn malformed_patterns_are_refused() {
        assert!(Glob::new("[abc").is_err());
        assert!(Glob::new("{a,b").is_err());
        assert!(Glob::new("a\\").is_err());
        assert!(Glob::new(&"{a,b}".repeat(9)).is_err(), "2^9 alternatives");
    }

    /// Memoised: a pattern that backtracks exponentially without it answers at once.
    #[test]
    fn pathological_patterns_stay_fast() {
        let text = "a".repeat(60);
        assert!(!path(&"*a".repeat(20).replace("**", "*"), &format!("{text}b")));
        assert!(!path("*a*a*a*a*a*a*a*a*a*b", &text));
    }
}
