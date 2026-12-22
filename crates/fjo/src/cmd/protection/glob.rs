//! Which names a rule's glob matches, as Forgejo's matcher reads it.
//!
//! Forgejo applies **one** rule to a branch: a rule whose name holds no glob character comes before
//! every glob, and of two globs the older one wins. Which rule that is decides whether a new one
//! makes a branch safer, weaker, or nothing at all, so it has to be known before the write, also
//! for a branch that does not exist yet and that the server therefore says nothing about.
//!
//! The one question here is [`Matcher::overlaps`]: is there a name both match. A name is a matcher
//! too, of itself alone, so it answers "does this rule match that branch" as well.

use std::iter::Peekable;
use std::str::Chars;

/// The characters that make a rule's name a glob.
pub const META: &[char] = &['*', '?', '[', ']', '{', '}', '\\'];

/// How many ways `{a,b}` may multiply a glob before it is taken to match anything: a warning too
/// many, rather than a rule nobody hears about.
const MOST_ALTERNATIVES: usize = 256;

/// A glob, or a name, as the sequences of tokens its `{a,b}` stand for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matcher(Vec<Vec<Token>>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// One character of a set.
    One(Set),
    /// `*`: any number of characters that are not the separator.
    Star,
    /// `**`: any number of characters.
    Super,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Set {
    /// A character of a name no glob is in, in any case: Forgejo compares those that way.
    AnyCase(char),
    Any,
    NotSlash,
    List {
        chars: Vec<char>,
        not: bool,
    },
    Range {
        from: char,
        to: char,
        not: bool,
    },
}

impl Set {
    fn is(c: char) -> Self {
        Self::List { chars: vec![c], not: false }
    }

    fn has(&self, c: char) -> bool {
        match self {
            Self::AnyCase(own) => own.to_lowercase().eq(c.to_lowercase()),
            Self::Any => true,
            Self::NotSlash => c != '/',
            Self::List { chars, not } => chars.contains(&c) != *not,
            Self::Range { from, to, not } => (*from..=*to).contains(&c) != *not,
        }
    }

    /// The characters of a set that has not nearly all of them.
    fn members(&self) -> Option<Box<dyn Iterator<Item = char> + '_>> {
        match self {
            Self::AnyCase(c) => {
                Some(Box::new(std::iter::once(*c).chain(c.to_lowercase()).chain(c.to_uppercase())))
            }
            Self::List { chars, not: false } => Some(Box::new(chars.iter().copied())),
            Self::Range { from, to, not: false } => Some(Box::new(*from..=*to)),
            Self::Any | Self::NotSlash | Self::List { .. } | Self::Range { .. } => None,
        }
    }

    /// Whether some character is in both. Two sets that leave out only a few always share one.
    fn meets(&self, other: &Self) -> bool {
        match (self.members(), other.members()) {
            (Some(mut own), _) => own.any(|c| other.has(c)),
            (None, Some(mut theirs)) => theirs.any(|c| self.has(c)),
            (None, None) => true,
        }
    }
}

impl Matcher {
    /// What the branch protection rule called `rule` protects: `*` stops at a `/`, a name with no
    /// glob character in it is compared ignoring case, and a glob Forgejo cannot read is the name
    /// of one branch.
    pub fn of_branch_rule(rule: &str) -> Self {
        if !is_glob(rule) {
            return Self(vec![rule.chars().map(|c| Token::One(Set::AnyCase(c))).collect()]);
        }
        if super::readable_glob(rule).is_err() {
            return Self::name(rule);
        }
        Self::glob(rule, true)
    }

    /// The status checks a rule's required `context` stands for: a glob whose `*` takes a `/`
    /// too, and which Forgejo leaves out, hence `None`, when it cannot read it.
    pub fn of_context(context: &str) -> Option<Self> {
        super::readable_glob(context).ok()?;
        Some(Self::glob(context, false))
    }

    /// Exactly `name`.
    pub fn name(name: &str) -> Self {
        Self(vec![name.chars().map(|c| Token::One(Set::is(c))).collect()])
    }

    /// The names of a readable `glob`, whose `*` and `?` stop at a `/` when `slash` says so.
    fn glob(glob: &str, slash: bool) -> Self {
        let alternatives = sequence(&mut glob.chars().peekable(), slash, false);
        if alternatives.len() > MOST_ALTERNATIVES {
            return Self(vec![vec![Token::Super]]);
        }
        Self(alternatives)
    }

    /// Whether there is a name both match.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.0.iter().any(|a| other.0.iter().any(|b| meet(a, b)))
    }
}

/// Whether Forgejo reads `rule` as a glob rather than as a name.
pub fn is_glob(rule: &str) -> bool {
    rule.contains(META)
}

/// The token sequences the glob in `rest` stands for, up to the `,` or `}` that ends it `inside`
/// braces.
fn sequence(rest: &mut Peekable<Chars<'_>>, slash: bool, inside: bool) -> Vec<Vec<Token>> {
    let mut all: Vec<Vec<Token>> = vec![Vec::new()];
    while let Some(c) = rest.next_if(|c| !(inside && matches!(c, ',' | '}'))) {
        let token = match c {
            '{' => {
                let mut choices = sequence(rest, slash, true);
                while rest.next() == Some(',') {
                    choices.extend(sequence(rest, slash, true));
                }
                // Past the limit nothing more is told apart: see `Matcher::glob`.
                if all.len() <= MOST_ALTERNATIVES {
                    all = all
                        .iter()
                        .flat_map(|head| choices.iter().map(|tail| [&head[..], tail].concat()))
                        .take(MOST_ALTERNATIVES + 1)
                        .collect();
                }
                continue;
            }
            '*' if rest.next_if_eq(&'*').is_some() || !slash => Token::Super,
            '*' => Token::Star,
            '?' => Token::One(if slash { Set::NotSlash } else { Set::Any }),
            '[' => Token::One(set(rest)),
            '\\' => match rest.next() {
                Some(c) => Token::One(Set::is(c)),
                None => continue,
            },
            c => Token::One(Set::is(c)),
        };
        for sequence in &mut all {
            sequence.push(token.clone());
        }
    }
    all
}

/// The set of a `[…]`, whose `[` is read.
fn set(rest: &mut Peekable<Chars<'_>>) -> Set {
    let not = rest.next_if_eq(&'!').is_some();
    let (mut chars, mut range) = (Vec::new(), false);
    while let Some(c) = rest.next().filter(|c| *c != ']') {
        match c {
            '\\' => chars.extend(rest.next()),
            '-' if chars.len() == 1 => {
                range = true;
                chars.push(c);
            }
            c => chars.push(c),
        }
    }
    match chars[..] {
        [from, '-', to] if range => Set::Range { from, to, not },
        _ => Set::List { chars, not },
    }
}

/// Whether some text is matched by both sequences.
fn meet(a: &[Token], b: &[Token]) -> bool {
    // `next[j]`: whether `a` from the token after the current one and `b` from `j` share a text.
    let mut next = vec![false; b.len() + 1];
    for i in (0..=a.len()).rev() {
        let mut row = vec![false; b.len() + 1];
        for j in (0..=b.len()).rev() {
            row[j] = match (a.get(i), b.get(j)) {
                (None, None) => true,
                (Some(Token::One(x)), Some(Token::One(y))) => x.meets(y) && next[j + 1],
                (Some(Token::One(x)), Some(star)) => row[j + 1] || (star.takes(x) && next[j]),
                (Some(star), Some(Token::One(y))) => next[j] || (star.takes(y) && row[j + 1]),
                (Some(_), Some(_)) => next[j] || row[j + 1],
                (Some(Token::One(_)), None) | (None, Some(Token::One(_))) => false,
                (Some(_), None) => next[j],
                (None, Some(_)) => row[j + 1],
            };
        }
        next = row;
    }
    next[0]
}

impl Token {
    /// Whether this, a `*` or a `**`, can stand for a character of `set`.
    fn takes(&self, set: &Set) -> bool {
        match self {
            Self::Star => set.meets(&Set::NotSlash),
            Self::Super => true,
            Self::One(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protects(rule: &str, branch: &str) -> bool {
        Matcher::of_branch_rule(rule).overlaps(&Matcher::name(branch))
    }

    #[test]
    fn a_rule_matches_the_branches_forgejo_says_it_does() {
        for (rule, yes, no) in [
            ("main", &["main", "Main"][..], &["main2", "mai", "x/main"][..]),
            ("Release", &["release"], &["releases"]),
            ("*", &["main", "Main"], &["feat/x"]),
            ("**", &["main", "feat/x", "a/b/c"], &[]),
            ("release/*", &["release/1", "release/"], &["release/1/2", "Release/1", "release"]),
            ("m?in", &["main"], &["min", "m/in", "maain"]),
            ("feat{a,b}", &["feata", "featb"], &["feat{a,b}", "feat"]),
            (r"feat\{a,b\}", &["feat{a,b}"], &["feata", "FEAT{a,b}"]),
            ("{a,b{1,2*}}/x", &["a/x", "b1/x", "b2zz/x"], &["b/x", "b3/x"]),
            ("v[0-9]", &["v3"], &["vx", "v"]),
            ("v[!0-9]", &["vx"], &["v3"]),
            ("v[abc]", &["va"], &["vd"]),
            (r"v[a\-z]", &["v-", "va"], &["vm"]),
            // One Forgejo cannot read is the name of one branch.
            ("v[", &["v["], &["va", "V["]),
        ] {
            for branch in yes {
                assert!(protects(rule, branch), "{rule} protects {branch}");
            }
            for branch in no {
                assert!(!protects(rule, branch), "{rule} does not protect {branch}");
            }
        }
    }

    #[test]
    fn a_required_context_matches_the_checks_forgejo_says_it_does() {
        for (required, check, matches) in [
            ("ci/build", "ci/build", true),
            ("ci/build", "CI/build", false),
            ("ci/*", "ci/build / test (push)", true),
            ("*", "ci/build", true),
            ("c?/build", "ci/build", true),
            ("ci/*", "lint", false),
        ] {
            let glob = Matcher::of_context(required).expect("readable");
            assert_eq!(glob.overlaps(&Matcher::name(check)), matches, "{required} and {check}");
        }
        assert_eq!(Matcher::of_context("ci["), None);
    }

    #[test]
    fn two_rules_overlap_when_a_name_is_matched_by_both() {
        let overlap = |a: &str, b: &str| {
            let (a, b) = (Matcher::of_branch_rule(a), Matcher::of_branch_rule(b));
            assert_eq!(a.overlaps(&b), b.overlaps(&a), "either way round");
            a.overlaps(&b)
        };
        for (a, b) in [
            ("**", "release/*"),
            ("release/*", "**/x"),
            ("*-x", "y-*"),
            ("release/*", "release/1"),
            ("r*", "RELEASE"),
            ("v[0-9]", "v[5-7]*"),
            ("v[!a]", "v[!b]"),
            ("{main,dev}", "d*"),
        ] {
            assert!(overlap(a, b), "{a} and {b}");
        }
        for (a, b) in [
            ("release/*", "*"),
            ("release/*", "hotfix/*"),
            ("*x", "*y"),
            ("v[0-4]", "v[5-7]"),
            ("{main,dev}", "x*"),
            ("main", "main2"),
        ] {
            assert!(!overlap(a, b), "{a} and {b}");
        }
    }

    /// Bug this prevents: a glob of nested braces that takes all the memory there is.
    #[test]
    fn a_glob_with_too_many_alternatives_matches_anything() {
        assert!(protects(&"{a,b}".repeat(64), "main"));
    }
}
