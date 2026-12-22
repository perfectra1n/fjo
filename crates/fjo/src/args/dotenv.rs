//! `NAME=value` files, as `--env-file` reads them.
//!
//! The dialect is the common subset of what `docker --env-file`, `gh secret set --env-file` and
//! the dotenv libraries accept: blank lines and `#` comments are skipped, an `export ` prefix is
//! allowed, a value may be bare, `'single quoted'` (taken literally) or `"double quoted"` (with
//! `\n`, `\t`, `\"` and `\\` escapes). A line that is none of these is refused with its number,
//! rather than half-read: a secret set from a misread line is worse than no secret.

use super::Refusal;

/// Every `NAME=value` of a file, in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DotEnv(pub Vec<Entry>);

/// One `NAME=value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its 1-based line number, for a message about it.
    pub line: usize,
    pub name: String,
    pub value: String,
}

/// Read `text` as a dotenv file.
pub fn parse_dotenv(text: &str) -> Result<DotEnv, Refusal> {
    let mut pairs = Vec::new();
    // A byte-order mark some editors save the file with is not part of its first name.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map_or(line, str::trim_start);
        let refuse = |why: &str| Refusal::new(format!("line {}: {why}", n + 1));
        let Some((name, rest)) = line.split_once('=') else {
            return Err(refuse("expected NAME=value"));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(refuse("the name before `=` is empty"));
        }
        // Untrimmed at the front: `A= # later` is an empty value and a comment, which only the
        // space before `#` tells apart from the value `# later`.
        let value = value(rest.trim_end()).map_err(|why| refuse(&why))?;
        pairs.push(Entry { line: n + 1, name: name.to_owned(), value });
    }
    Ok(DotEnv(pairs))
}

/// A value: quoted, or bare up to a ` #` comment. `raw` is everything after the `=`.
fn value(raw: &str) -> Result<String, String> {
    let rest = raw.trim_start();
    if let Some(inner) = rest.strip_prefix('\'') {
        let (body, after) = inner.split_once('\'').ok_or("a single quote is not closed")?;
        trailing(after)?;
        return Ok(body.to_owned());
    }
    if let Some(inner) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    trailing(chars.as_str())?;
                    return Ok(out);
                }
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other @ ('"' | '\\')) => out.push(other),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => break,
                },
                other => out.push(other),
            }
        }
        return Err("a double quote is not closed".to_owned());
    }
    // A comment starts at a `#` after whitespace (a space or a tab); one inside a word is the
    // value's.
    let comment = raw
        .char_indices()
        .find(|&(i, c)| c == '#' && raw[..i].ends_with(char::is_whitespace))
        .map_or(raw.len(), |(i, _)| i);
    Ok(raw[..comment].trim().to_owned())
}

/// After a closing quote only a comment may follow. The refusal never quotes the text: it is
/// most likely the rest of a value quoted only in part, which may be a secret.
fn trailing(after: &str) -> Result<(), String> {
    let after = after.trim();
    if after.is_empty() || after.starts_with('#') {
        Ok(())
    } else {
        Err("unexpected text after the closing quote".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a file saved with a byte-order mark (as some Windows editors do)
    /// naming its first variable `\u{feff}TOKEN`, which Forgejo refuses or sets under a name
    /// nobody can type.
    #[test]
    fn a_leading_byte_order_mark_is_not_part_of_the_first_name() {
        let DotEnv(pairs) = parse_dotenv("\u{feff}TOKEN=abc\nNEXT=1\n").unwrap();
        assert_eq!(pairs[0].name, "TOKEN");
        assert_eq!(pairs[0].line, 1);
        assert_eq!(pairs[1].name, "NEXT");
        // Only a leading one: elsewhere it is the text's own.
        assert!(parse_dotenv("A=1\n\u{feff}B=2\n").is_ok_and(|DotEnv(p)| p[1].name != "B"));
    }

    #[test]
    fn dotenv_parses_quotes_exports_comments_and_refuses_bad_lines() {
        let text = "\
# a comment

TOKEN=abc123
export REGION = eu-west # where
LITERAL='a \\n stays'
DOUBLE=\"two\\nlines \\\"quoted\\\"\"
EMPTY=
export\tTABBED=eu-west\t# primary
HASHED=a#b
LATER= # fill in
POUND=#x
";
        let DotEnv(pairs) = parse_dotenv(text).unwrap();
        let get = |k: &str| pairs.iter().find(|e| e.name == k).map(|e| e.value.as_str());
        assert_eq!(get("TOKEN"), Some("abc123"));
        assert_eq!(get("REGION"), Some("eu-west"));
        assert_eq!(get("LITERAL"), Some("a \\n stays"));
        assert_eq!(get("DOUBLE"), Some("two\nlines \"quoted\""));
        assert_eq!(get("EMPTY"), Some(""));
        assert_eq!(get("TABBED"), Some("eu-west"));
        assert_eq!(get("HASHED"), Some("a#b"));
        assert_eq!(get("LATER"), Some(""));
        assert_eq!(get("POUND"), Some("#x"));
        assert_eq!(pairs.iter().find(|e| e.name == "REGION").map(|e| e.line), Some(4));

        for (bad, line) in [
            ("A=1\nno equals here\n", "line 2"),
            ("=value\n", "line 1"),
            ("A='open\n", "line 1"),
            ("A=\"open\n", "line 1"),
            ("A='x' y\n", "line 1"),
        ] {
            let err = parse_dotenv(bad).unwrap_err();
            assert!(err.to_string().starts_with(line), "{bad:?}: {err}");
        }
        // Bug this prevents: a value quoted only in part printing the rest of the secret.
        let err = parse_dotenv("DB_PASSWORD='s3cr'et!x9\n").unwrap_err().to_string();
        assert!(!err.contains("et!x9"), "{err}");
    }
}
