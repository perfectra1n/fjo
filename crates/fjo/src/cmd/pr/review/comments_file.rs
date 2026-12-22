//! `--comments-file`: inline review comments as a JSON array.
//!
//! ```json
//! [{"path": "src/lex.rs", "body": "CRLF is dropped here", "new_position": 42},
//!  {"path": "README.md", "body": "why remove this?", "old_position": 3}]
//! ```
//!
//! The field names are the API's own (`CreatePullReviewComment`), so a script that already
//! builds that shape writes this file unchanged. Exactly one of `new_position` (a line of the new
//! version) and `old_position` (a removed line) is given, and it is at least 1: the API reads an
//! absent or zero position as "no line", and files such a comment where no view shows it.
//! Unknown fields are refused, so a typo (`new_postion`) is an error rather than a comment on
//! no line. [`write()`] keeps in this form what was written in an editor and could not be sent.

use forgejo_core::Result;

use super::create::{LineComment, Side};
use crate::cmd::support::usage;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    path: String,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_position: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_position: Option<i64>,
}

/// `comments` as [`parse`] reads them.
pub fn write(comments: &[LineComment]) -> String {
    let raw = |c: &LineComment| Raw {
        path: c.path.clone(),
        body: c.body.clone(),
        new_position: (c.side == Side::New).then_some(c.line),
        old_position: (c.side == Side::Old).then_some(c.line),
    };
    let raw: Vec<Raw> = comments.iter().map(raw).collect();
    serde_json::to_string_pretty(&raw).unwrap_or_default()
}

/// Parse the file's text. Errors name the array index of the bad entry.
pub fn parse(text: &str) -> Result<Vec<LineComment>> {
    let raw: Vec<Raw> = serde_json::from_str(text).map_err(|e| {
        usage(format!(
            "--comments-file is not a JSON array of {{\"path\", \"body\", \"new_position\" or \
             \"old_position\"}}: {e}"
        ))
    })?;
    raw.into_iter().enumerate().map(|(i, r)| check(i, r)).collect()
}

fn check(index: usize, raw: Raw) -> Result<LineComment> {
    let bad = |why: &str| usage(format!("--comments-file entry [{index}]: {why}"));
    if raw.path.trim().is_empty() {
        return Err(bad("the path is empty"));
    }
    if raw.body.trim().is_empty() {
        return Err(bad("the body is empty"));
    }
    // The API writes 0 for "no position": read it as absent before asking for exactly one.
    let given = |p: Option<i64>| p.filter(|&n| n != 0);
    let (line, side) = match (given(raw.new_position), given(raw.old_position)) {
        (Some(n), None) => (n, Side::New),
        (None, Some(o)) => (o, Side::Old),
        (Some(_), Some(_)) => return Err(bad("give new_position or old_position, not both")),
        (None, None) => {
            return Err(bad("give new_position (a line) or old_position (a removed line)"));
        }
    };
    if line < 1 {
        return Err(bad("the position is a line number, at least 1"));
    }
    Ok(LineComment { path: raw.path, line, body: raw.body, side })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a comment with `"new_position": 3, "old_position": 0` (the API's own
    /// shape, where 0 means "none") refused as giving both sides. A 0 is no position.
    #[test]
    fn a_zero_position_is_absent() {
        let got =
            parse(r#"[{"path":"a.rs","body":"x","new_position":3,"old_position":0}]"#).unwrap();
        assert_eq!(got[0].side, Side::New);
        let got =
            parse(r#"[{"path":"a.rs","body":"x","new_position":0,"old_position":2}]"#).unwrap();
        assert_eq!((got[0].line, got[0].side), (2, Side::Old));
        let e =
            parse(r#"[{"path":"a.rs","body":"x","new_position":0,"old_position":0}]"#).unwrap_err();
        assert!(e.to_string().contains("give new_position"), "{e}");
    }

    #[test]
    fn comments_file_parses_and_reports_the_bad_index() {
        let ok = parse(
            r#"[{"path":"a.rs","body":"x","new_position":3},{"path":"b.rs","body":"y","old_position":1}]"#,
        )
        .unwrap();
        assert_eq!(
            ok,
            [
                LineComment { path: "a.rs".into(), line: 3, body: "x".into(), side: Side::New },
                LineComment { path: "b.rs".into(), line: 1, body: "y".into(), side: Side::Old },
            ]
        );
        for (text, index, says) in [
            (
                r#"[{"path":"a","body":"x","new_position":1},{"path":"a","body":"x"}]"#,
                1,
                "new_position",
            ),
            (r#"[{"path":"a","body":"x","new_position":1,"old_position":2}]"#, 0, "not both"),
            (r#"[{"path":"","body":"x","new_position":1}]"#, 0, "path"),
            (r#"[{"path":"a","body":" ","new_position":1}]"#, 0, "body"),
            (r#"[{"path":"a","body":"x","new_position":0}]"#, 0, "give new_position"),
            (r#"[{"path":"a","body":"x","new_position":-1}]"#, 0, "at least 1"),
        ] {
            let e = parse(text).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            let m = e.to_string();
            assert!(m.contains(&format!("[{index}]")) && m.contains(says), "{text}: {m}");
        }
    }

    #[test]
    fn what_was_written_is_read_back() {
        let comments = [
            LineComment { path: "a.rs".into(), line: 3, body: "x\n\ny".into(), side: Side::New },
            LineComment { path: "b.rs".into(), line: 1, body: "\"q\"".into(), side: Side::Old },
        ];
        assert_eq!(parse(&write(&comments)).unwrap(), comments);
    }

    /// A misspelt field is refused rather than read as "no position".
    #[test]
    fn unknown_fields_and_other_shapes_are_refused() {
        for text in [r#"[{"path":"a","body":"x","new_postion":1}]"#, r#"{"path":"a"}"#, "nope"] {
            let e = parse(text).unwrap_err();
            assert!(e.to_string().contains("--comments-file"), "{text}: {e}");
        }
    }
}
