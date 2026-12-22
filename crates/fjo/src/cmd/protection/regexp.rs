//! Whether Go's `regexp`, which Forgejo matches a tag rule between slashes with, takes a pattern.
//!
//! Forgejo keeps a rule it cannot read without a word, and then fails every tag anybody makes in
//! the repository, so a broken one has to be found before it is sent. This follows
//! `regexp/syntax` step by step rather than asking a Rust regex crate, which differs where it
//! matters: it takes `a**`, `(?x)`, `\u0041` and `a{2000}`, which break the repository, and refuses
//! `\Q.\E`, `v{` and `[[a]`, which are fine.
//!
//! Not checked: whether Go's table, which grows, has the name in a `\p{Name}`, and the limits on
//! the memory an expression takes.

type Checked<T> = Result<T, &'static str>;

/// Go refuses more repetitions than this, those of a repeated group multiplied with its own.
const MOST_REPEATS: u32 = 1000;

/// Go refuses an expression whose parts are nested deeper than this, a group, what it holds in a
/// row, its alternatives and its repetition counting one each.
const DEEPEST: u32 = 1000;

const POSIX: [&str; 14] = [
    "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct",
    "space", "upper", "word", "xdigit",
];

/// What has been read of a group, or of the whole expression.
#[derive(Debug, Clone, Copy, Default)]
struct Level {
    /// The largest count of repetitions in it.
    most: u32,
    /// How deep the deepest thing in it is.
    deepest: u32,
    /// How many things it holds, and whether they are alternatives.
    things: u32,
    alternatives: bool,
}

impl Level {
    /// How deep a group with this in it is, at most: Go leaves out some of the levels.
    fn height(self) -> u32 {
        self.deepest.max(1) + u32::from(self.things > 1) + u32::from(self.alternatives) + 1
    }

    fn holds(&mut self, height: u32) {
        self.deepest = self.deepest.max(height);
        self.things += 1;
    }
}

/// What is wrong with `expr`, in words that end a sentence.
pub fn readable(expr: &str) -> Checked<()> {
    let mut p = Parser { rest: expr };
    // How often the last thing is repeated, inside itself: `None` where there is none for a `*`.
    let mut last: Option<u32> = None;
    // The groups that are open around `here`.
    let mut groups: Vec<Level> = Vec::new();
    let empty = Level { most: 1, ..Level::default() };
    let mut here = empty;
    // How deep the last thing is.
    let mut height = 1;
    let mut after_repeat = false;
    while let Some(c) = p.next() {
        let mut repeat = None;
        match c {
            '(' => {
                if p.rest.starts_with('?') && !p.group()? {
                    // `(?i)`: the thing before it is still the last one.
                    after_repeat = false;
                    continue;
                }
                groups.push(here);
                (here, last) = (empty, None);
            }
            ')' => {
                let outside = groups.pop().ok_or("a ')' closes no group")?;
                last = Some(here.most);
                height = here.height();
                here = Level { most: here.most.max(outside.most), ..outside };
                here.holds(height);
                after_repeat = false;
                if height > DEEPEST {
                    return Err(TOO_DEEP);
                }
                continue;
            }
            '|' => (last, here.alternatives) = (None, true),
            '[' => {
                p.class()?;
                last = Some(1);
            }
            '*' | '+' | '?' => repeat = Some(None),
            '{' => match p.counts() {
                Some(count) => repeat = Some(Some(count?)),
                None => last = Some(1),
            },
            '\\' => {
                if p.eat("Q") {
                    let (literal, rest) = p.rest.split_once("\\E").unwrap_or((p.rest, ""));
                    p.rest = rest;
                    last = if literal.is_empty() { last } else { Some(1) };
                } else {
                    if !["A", "b", "B", "z"].iter().any(|s| p.eat(s)) && !p.set_escape()? {
                        p.escape()?;
                    }
                    last = Some(1);
                }
            }
            _ => last = Some(1),
        }
        if let Some(times) = repeat {
            p.eat("?");
            if after_repeat {
                return Err("a repetition is repeated, as in 'a**'");
            }
            let inside = last.ok_or("a repetition has nothing before it to repeat")?;
            let count = match times {
                Some(Count { max: Some(0), .. }) => 1,
                Some(Count { min, max }) => inside * max.unwrap_or(min).max(1),
                None => inside,
            };
            if count > MOST_REPEATS {
                return Err(TOO_OFTEN);
            }
            last = Some(count);
            here.most = here.most.max(count);
            height += 1;
            here.deepest = here.deepest.max(height);
        } else if last.is_some() {
            height = 1;
            here.holds(height);
        }
        after_repeat = repeat.is_some();
    }
    match groups.is_empty() {
        false => Err("a '(' is never closed"),
        // The whole is no group.
        true if here.height() > DEEPEST + 1 => Err(TOO_DEEP),
        true => Ok(()),
    }
}

const TOO_OFTEN: &str = "it repeats more than 1000 times";
const TOO_DEEP: &str = "its groups are nested too deeply";
const NO_SUCH_ESCAPE: &str = "a '\\' is before a letter or digit that has no meaning there";
const OPEN_CLASS: &str = "a '[' is never closed; '\\[' is the character itself";

/// The `{min,max}` after something, `max` missing for `{min,}`.
#[derive(Debug, Clone, Copy)]
struct Count {
    min: u32,
    max: Option<u32>,
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn next(&mut self) -> Option<char> {
        let mut chars = self.rest.chars();
        let c = chars.next();
        self.rest = chars.as_str();
        c
    }

    fn eat(&mut self, text: &str) -> bool {
        let Some(rest) = self.rest.strip_prefix(text) else { return false };
        self.rest = rest;
        true
    }

    /// A group from its `?` on: whether one was opened, and not only flags set.
    fn group(&mut self) -> Checked<bool> {
        let named = self.rest.len() > 3 && self.eat("?P<") || self.rest.len() > 2 && self.eat("?<");
        if named {
            let (name, rest) = self.rest.split_once('>').ok_or("a group's name is not closed")?;
            if name.is_empty() || !name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) {
                return Err("the name of a group holds only letters, digits and '_'");
            }
            self.rest = rest;
            return Ok(true);
        }
        self.eat("?");
        let (mut negated, mut flag) = (false, false);
        while let Some(c) = self.next() {
            match c {
                'i' | 'm' | 's' | 'U' => flag = true,
                '-' if !negated => (negated, flag) = (true, false),
                ':' | ')' if flag || !negated => return Ok(c == ':'),
                _ => break,
            }
        }
        Err("Forgejo knows no such '(?…)' group; there is no lookahead or lookbehind")
    }

    /// The `{…}` whose `{` is read, or `None`, with nothing read, for one that is only text.
    fn counts(&mut self) -> Option<Checked<Count>> {
        let (inside, rest) = self.rest.split_once('}')?;
        let number = |digits: &str| {
            let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
            let leading_zero = digits.len() > 1 && digits.starts_with('0');
            // Too big a number is too often as well.
            (plain && !leading_zero).then(|| digits.parse().unwrap_or(u32::MAX))
        };
        let count = match inside.split_once(',') {
            None => number(inside).map(|n| Count { min: n, max: Some(n) })?,
            Some((min, "")) => Count { min: number(min)?, max: None },
            Some((min, max)) => Count { min: number(min)?, max: Some(number(max)?) },
        };
        self.rest = rest;
        Some(if count.min.max(count.max.unwrap_or(0)) > MOST_REPEATS {
            Err(TOO_OFTEN)
        } else if count.max.is_some_and(|max| max < count.min) {
            Err("a '{…}' runs backwards")
        } else {
            Ok(count)
        })
    }

    /// The `[…]` whose `[` is read.
    fn class(&mut self) -> Checked<()> {
        self.eat("^");
        let mut first = true;
        while first || !self.eat("]") {
            first = false;
            if let Some(named) = self.rest.strip_prefix("[:")
                && let Some((name, rest)) = named.split_once(":]")
            {
                if !POSIX.contains(&name.strip_prefix('^').unwrap_or(name)) {
                    return Err("there is no '[:…:]' of that name");
                }
                self.rest = rest;
                continue;
            }
            let escapes = self.rest.strip_prefix('\\').map(|rest| Parser { rest });
            if let Some(mut set) = escapes
                && set.set_escape()?
            {
                self.rest = set.rest;
                continue;
            }
            let from = self.class_char()?;
            if self.rest.len() > 1 && self.rest.starts_with('-') && !self.rest.starts_with("-]") {
                self.eat("-");
                if self.class_char()? < from {
                    return Err("a range runs backwards");
                }
            }
        }
        Ok(())
    }

    fn class_char(&mut self) -> Checked<u32> {
        match self.next().ok_or(OPEN_CLASS)? {
            '\\' => self.escape(),
            c => Ok(u32::from(c)),
        }
    }

    /// The rest of a `\d`, a `\pL` or a `\p{Greek}`, if one of those comes.
    fn set_escape(&mut self) -> Checked<bool> {
        const NO_SUCH_SET: &str = "there is no such '\\p'; it is '\\pL' or '\\p{Greek}'";
        if ["d", "D", "s", "S", "w", "W"].iter().any(|s| self.eat(s)) {
            return Ok(true);
        }
        if !(self.eat("p") || self.eat("P")) {
            return Ok(false);
        }
        if self.eat("{") {
            let (name, rest) = self.rest.split_once('}').ok_or(NO_SUCH_SET)?;
            let name = name.strip_prefix('^').unwrap_or(name);
            // Read ignoring case, and without what may stand between two words.
            let between = |c: char| matches!(c, '_' | ' ' | '-');
            let mut letters = name.chars().filter(|c| !between(*c)).peekable();
            if letters.peek().is_none() || !letters.all(|c| c.is_ascii_alphabetic()) {
                return Err(NO_SUCH_SET);
            }
            self.rest = rest;
            return Ok(true);
        }
        match self.next().map(|c| c.to_ascii_uppercase()) {
            Some('C' | 'L' | 'M' | 'N' | 'P' | 'S' | 'Z') => Ok(true),
            _ => Err(NO_SUCH_SET),
        }
    }

    /// The character a `\`, which is read, and what follows it stand for.
    fn escape(&mut self) -> Checked<u32> {
        let c = self.next().ok_or("it ends in a '\\'")?;
        Ok(match c {
            '1'..='7' if !self.rest.starts_with(|c| matches!(c, '0'..='7')) => {
                return Err("a '\\1' refers to an earlier group, which Forgejo cannot do");
            }
            '0'..='7' => {
                let mut value = c.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    let Some(digit) = self.rest.chars().next().and_then(|c| c.to_digit(8)) else {
                        break;
                    };
                    self.next();
                    value = value * 8 + digit;
                }
                value
            }
            'x' => {
                let digits = if self.eat("{") {
                    let (digits, rest) = self.rest.split_once('}').ok_or(NO_SUCH_ESCAPE)?;
                    self.rest = rest;
                    digits
                } else {
                    let digits = self.rest.get(..2).ok_or(NO_SUCH_ESCAPE)?;
                    self.rest = &self.rest[2..];
                    digits
                };
                // `from_str_radix` takes a sign too.
                Some(digits)
                    .filter(|d| !d.starts_with('+'))
                    .and_then(|d| u32::from_str_radix(d, 16).ok())
                    .filter(|value| *value <= u32::from(char::MAX))
                    .ok_or(NO_SUCH_ESCAPE)?
            }
            'a' => 7,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            c if c.is_ascii() && !c.is_ascii_alphanumeric() => u32::from(c),
            _ => return Err(NO_SUCH_ESCAPE),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::readable;

    /// Each verdict is the one of Go's `regexp.Compile`.
    #[test]
    fn an_expression_is_taken_when_go_takes_it() {
        for good in [
            "",
            "^v[0-9]+(\\.[0-9]+)*$",
            "v{",
            "v{,5}",
            "a{01}",
            "a|",
            "()*",
            "(|a)*",
            "^*",
            "a+?",
            "(?i)v",
            "a(?i)*",
            "(?s-i:v)",
            "(?)a",
            "(?P<n>v)(?<m_1>w)",
            "[]a]",
            "[^]a]",
            "[[a]",
            "[a-]",
            "[+-\\-]",
            "[[:alpha:][:^digit:]_]",
            "[[:a]",
            "\\Q.*\\E+",
            "\\Q(",
            "\\pL\\p{Greek}\\P{^Lu}",
            "\\pl\\p{greek}\\p{lowercase_letter}\\p{Lowercase-Letter}[\\p{^LU}]",
            "\\_\\/\\<",
            "\\0\\12\\x41\\x{0041}",
            "[\\d\\pN-z]",
            "a{1000}",
            "(a{10}){100}",
            "(a{0}b){1000}",
            "é*",
        ] {
            assert_eq!(readable(good), Ok(()), "{good}");
        }
        for (bad, why) in [
            ("v[0-9", "'[' is never closed"),
            ("(v", "'(' is never closed"),
            ("v)", "')' closes no group"),
            ("*v", "nothing before it"),
            ("(+v)", "nothing before it"),
            ("a|?", "nothing before it"),
            ("(?i)*", "nothing before it"),
            ("a**", "repetition is repeated"),
            ("a{2}{3}", "repetition is repeated"),
            ("a+?+", "repetition is repeated"),
            ("a{2,1}", "runs backwards"),
            ("[z-a]", "runs backwards"),
            ("a{1001}", "more than 1000"),
            ("(a{100}){11}", "more than 1000"),
            ("(?=v)", "no lookahead"),
            ("(?x)v", "no such '(?…)' group"),
            ("(?i-)v", "no such '(?…)' group"),
            ("(?P<a-b>v)", "name of a group"),
            ("(?<n", "name is not closed"),
            ("\\", "ends in a '\\'"),
            ("(v)\\1", "earlier group"),
            ("\\u0041", "no meaning"),
            ("\\C", "no meaning"),
            ("\\x{110000}", "no meaning"),
            ("\\x+1", "no meaning"),
            ("[\\b]", "no meaning"),
            ("\\pX", "no such '\\p'"),
            ("\\p{2}", "no such '\\p'"),
            ("\\p{}", "no such '\\p'"),
            ("\\p{_}", "no such '\\p'"),
            ("[[:nope:]]", "of that name"),
        ] {
            let said = readable(bad).expect_err(bad);
            assert!(said.contains(why), "{bad}: {said}");
        }
    }
    /// Bug this prevents: a rule nested too deeply for Go, kept, and every tag failing after it.
    #[test]
    fn an_expression_nested_too_deeply_for_go_is_refused() {
        let nested = |n: usize, open: &str, close: &str| {
            readable(&format!("{}a{}", open.repeat(n), close.repeat(n)))
        };
        // Each last one Go takes, and the first it does not.
        for (open, close, most) in [
            ("(", ")", 999),
            ("(b", ")", 499),
            ("(", ")*", 499),
            ("(b", ")*", 333),
            ("(b", "|x*y)*", 249),
        ] {
            assert_eq!(nested(most, open, close), Ok(()), "{most} {open}{close}");
            let said = nested(most + 2, open, close).expect_err("too deep");
            assert!(said.contains("nested too deeply"), "{said}");
        }
        assert!(nested(1000, "(", ")").is_err());
        assert_eq!(readable(&"(a)".repeat(3000)), Ok(()), "in a row is not nested");
    }
}
