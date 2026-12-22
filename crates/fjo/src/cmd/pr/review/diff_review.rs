//! `pr review --in-editor`: write inline comments on the diff itself.
//!
//! The editor opens the pull request's diff under a short help header. A comment is written on
//! the lines below the diff line it is about, each starting with `# ` (a `#` alone is a blank
//! line inside the comment). Comments already on the pull request are shown the same way with
//! `###`, and are never sent again. It is the shape `git add -p`'s hunk editor taught everyone.
//!
//! Everything here is pure: [`annotate`] builds the buffer, [`parse`] reads it back. The anchor
//! of a comment is the diff line above it:
//!
//! * a `+` line: `new_position`, the line's number in the new version;
//! * a `-` line: `old_position`, its number in the old version, under the file's old name;
//! * a context line: `new_position`.
//!
//! Numbers come from the hunk headers (`@@ -12,7 +12,8 @@`).
//!
//! **The diff must come back unchanged**, because a changed line moves every anchor below it:
//! an edited, added or removed diff line is refused ([`Mangled`]) and nothing is sent. Trailing
//! whitespace and CRLF line endings are not changes (editors add and strip both), nor is an empty
//! line below a comment, as long as it leaves no doubt about which line each comment is under.

use std::fmt;
use std::ops::RangeInclusive;

use forgejo_core::types::RepoSlug;
use forgejo_model::PullReviewComment;

use super::create::{LineComment, Side};
use crate::cmd::pr::threads;

/// The header above the diff. Every line starts with `#`; [`parse`] skips the lines above the
/// diff.
pub const HELP: &str = "\
# Write a comment on the lines below the diff line it is about, each starting with \"# \".
# A \"#\" alone is a blank line in the comment, between two of its paragraphs. Lines starting
# \"###\" are comments already on the pull request; they are not sent again.
# Do not change, add or remove the diff's own lines: the comments would land on the wrong
# lines, so an edited diff is refused (what you wrote is kept). Lines above the diff, like
# these, are ignored.
";

/// Why an edited buffer was refused. Lines are counted in the edited buffer, from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mangled {
    /// This line is not the diff line that belongs there.
    Changed { line: usize },
    /// The buffer ended before the diff did.
    Missing { line: usize },
    /// A comment above every line it could be about (a file header, a hunk header).
    Unanchored { line: usize },
    /// A `###` line that is not one of the comments already on the pull request fjo showed.
    Stray { line: usize },
    /// An empty line where the diff has none: no diff line and no comment line.
    Empty { line: usize },
}

impl fmt::Display for Mangled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed { line } => write!(
                f,
                "line {line} of the diff was changed; comments go on their own lines, starting \
                 with \"# \""
            ),
            Self::Missing { line } => {
                write!(f, "the diff was cut short at line {line}; lines of it were removed")
            }
            Self::Unanchored { line } => write!(
                f,
                "the comment on line {line} is not under a line of a file's changes (a +, - or \
                 context line)"
            ),
            Self::Empty { line } => write!(
                f,
                "line {line} is empty, and an empty line is not part of the diff; write a blank \
                 comment line as `#`"
            ),
            Self::Stray { line } => write!(
                f,
                "line {line} starts with \"###\", which marks a comment already on the pull \
                 request, but it is not one; write a comment as lines starting with \"# \""
            ),
        }
    }
}

/// Where a comment below a diff line lands.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Anchor {
    path: String,
    line: i64,
    side: Side,
}

/// One line of the diff, and the anchor a comment under it would have.
#[derive(Debug)]
struct DiffLine<'a> {
    text: &'a str,
    anchor: Option<Anchor>,
}

/// The diff's lines, each with its anchor.
fn lines_of(diff: &str) -> Vec<DiffLine<'_>> {
    let mut out = Vec::new();
    let (mut old_path, mut new_path) = (None::<String>, None::<String>);
    let (mut old, mut new) = (0_i64, 0_i64);
    let mut in_hunk = false;
    for text in diff.lines().map(|l| l.trim_end_matches('\r')) {
        // Forgejo looks a removed line up in the old version, under the old name.
        let named = |first: &Option<String>, other: &Option<String>| {
            first.clone().or_else(|| other.clone()).unwrap_or_default()
        };
        let path = || named(&new_path, &old_path);
        let mut anchor = None;
        if text.starts_with("diff --git ") {
            (old_path, new_path, in_hunk) = (None, None, false);
        } else if let Some((o, n)) = hunk_start(text) {
            (old, new, in_hunk) = (o, n, true);
        } else if !in_hunk && let Some(name) = text.strip_prefix("--- ") {
            old_path = file_name(name);
        } else if !in_hunk && let Some(name) = text.strip_prefix("+++ ") {
            new_path = file_name(name);
        } else if in_hunk {
            match text.chars().next() {
                Some('+') => {
                    anchor = Some(Anchor { path: path(), line: new, side: Side::New });
                    new += 1;
                }
                Some('-') => {
                    anchor = Some(Anchor {
                        path: named(&old_path, &new_path),
                        line: old,
                        side: Side::Old,
                    });
                    old += 1;
                }
                Some(' ') | None => {
                    anchor = Some(Anchor { path: path(), line: new, side: Side::New });
                    (old, new) = (old + 1, new + 1);
                }
                // `\ No newline at end of file` qualifies the line before it, so a comment under
                // it is about that line.
                Some('\\') => anchor = out.last().and_then(|l: &DiffLine<'_>| l.anchor.clone()),
                // Anything unforeseen: no anchor.
                Some(_) => {}
            }
        }
        out.push(DiffLine { text, anchor });
    }
    out
}

/// `@@ -12,7 +14,8 @@ …` → (12, 14).
fn hunk_start(text: &str) -> Option<(i64, i64)> {
    let rest = text.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(' ')?;
    let first = |range: &str| range.split(',').next().and_then(|n| n.parse().ok());
    Some((first(old)?, first(new)?))
}

/// The lines of one side that a file's section of a diff shows, a range for each hunk.
pub fn shown(section: &str, side: Side) -> Vec<RangeInclusive<i64>> {
    let ranges = section.lines().filter_map(|line| {
        let (old, rest) = line.strip_prefix("@@ -")?.split_once(" +")?;
        let range = if side == Side::New { rest.split_once(' ')?.0 } else { old };
        let (first, count) = range.split_once(',').unwrap_or((range, "1"));
        let (first, count): (i64, i64) = (first.parse().ok()?, count.parse().ok()?);
        (count > 0).then(|| first..=first + count - 1)
    });
    ranges.collect()
}

/// The path of a `---`/`+++` line: `a/src/x.rs` → `src/x.rs`, `/dev/null` → none. git ends a
/// name containing a space with a tab, and quotes an unusual one.
fn file_name(raw: &str) -> Option<String> {
    let raw = crate::cmd::diff_view::marker_path(raw);
    if raw == "/dev/null" {
        return None;
    }
    let name = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/")).unwrap_or(&raw);
    Some(name.to_owned())
}

/// The editor's starting text: a title, [`HELP`], then the diff with the comments already on
/// the pull request (`existing`) as `###` lines below the line each is about.
///
/// A comment is placed under its line while that line is in today's diff and reads as it did
/// when it was commented on ([`still_reads`]), the test Forgejo's own invalidation makes. Its
/// `commit_id` and `position` are no guide: Forgejo records the commit that last changed the line
/// (`git blame`) and its number there, not those of the head it was made on. Any other comment (its line changed or gone) is listed apart,
/// as outdated, above the diff (`###` lines, skipped on parse like the rest).
pub fn annotate(index: i64, slug: &RepoSlug, diff: &str, existing: &[PullReviewComment]) -> String {
    let mut out = format!("# Reviewing {slug}#{index}\n{HELP}");
    let lines = lines_of(diff);
    // The diff line each comment is placed under, if any. The marker shares the line before's
    // anchor, whose comments are already shown there.
    let place = |c: &PullReviewComment| {
        lines.iter().position(|line| {
            line.anchor
                .as_ref()
                .filter(|_| !line.text.starts_with('\\'))
                .is_some_and(|anchor| is_on(c, anchor) && still_reads(c, line.text))
        })
    };
    let placed: Vec<(usize, &PullReviewComment)> =
        existing.iter().filter_map(|c| Some((place(c)?, c))).collect();
    let outdated: Vec<&PullReviewComment> =
        existing.iter().filter(|c| place(c).is_none()).collect();
    if !outdated.is_empty() {
        out.push_str(
            "### Outdated: comments on lines that have changed or moved since, not on a line below\n",
        );
        for c in outdated {
            let who = c.user.as_ref().map_or("someone", |u| u.login.as_str());
            let at = threads::location(c);
            for (n, text) in c.body.lines().enumerate() {
                if n == 0 {
                    out.push_str(&format!("### {who} (outdated, {at}): {text}\n"));
                } else {
                    out.push_str(&format!("### {text}\n"));
                }
            }
        }
    }
    for (i, line) in lines.iter().enumerate() {
        out.push_str(line.text);
        out.push('\n');
        for (_, c) in placed.iter().filter(|(at, _)| *at == i) {
            let who = c.user.as_ref().map_or("someone", |u| u.login.as_str());
            for (n, text) in c.body.lines().enumerate() {
                if n == 0 {
                    out.push_str(&format!("### {who}: {text}\n"));
                } else {
                    out.push_str(&format!("### {text}\n"));
                }
            }
        }
    }
    out
}

/// Whether the diff line `today` reads as the comment's line did: the last line of its
/// `diff_hunk`, which Forgejo cuts to end at the commented line. Compared without the `+`, `-` or
/// ` ` in front, which says how the line stands against the base, not what it says. A comment
/// with no hunk has nothing to tell it by, and stays on its line.
fn still_reads(comment: &PullReviewComment, today: &str) -> bool {
    let was = comment
        .diff_hunk
        .lines()
        .rev()
        .map(|l| l.trim_end_matches('\r'))
        .find(|l| !l.is_empty() && !l.starts_with('\\'));
    let text = |line: &str| line.get(1..).unwrap_or_default().to_owned();
    was.is_none_or(|was| text(was) == text(today))
}

/// Whether an existing comment is shown under this diff line: the last of those it is on, as
/// Forgejo's own page does.
fn is_on(comment: &PullReviewComment, anchor: &Anchor) -> bool {
    comment.path == anchor.path
        && threads::lines_of(comment)
            .is_some_and(|on| (on.side, on.last) == (anchor.side, anchor.line))
}

/// The comments added in `edited`, which [`annotate`] built from `diff` as `shown`.
///
/// A `###` line is skipped only when `shown` has it (a comment already on the pull request);
/// any other is refused ([`Mangled::Stray`]) rather than dropped without a word.
pub fn parse(diff: &str, shown: &str, edited: &str) -> Result<Vec<LineComment>, Mangled> {
    let want = lines_of(diff);
    let existing: std::collections::BTreeSet<&str> = shown
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .filter(|l| l.starts_with("###"))
        .collect();
    let mut next = 0;
    let mut out = Vec::new();
    // The comment being written: its anchor and its lines so far.
    let mut open: Option<(Anchor, Vec<String>)> = None;
    let mut last = 0;
    // Empty lines since the last diff line with text on it. One may be the diff's own (a blank
    // context line, its space trimmed) or have been typed; which matters only when a comment is
    // under it.
    let mut blank = Blank::default();
    let mut commented = false;
    for (i, line) in edited.lines().enumerate() {
        let n = i + 1;
        last = n;
        let line = line.trim_end_matches('\r');
        if line.starts_with("###") {
            if existing.contains(line.trim_end()) {
                continue;
            }
            return Err(Mangled::Stray { line: n });
        }
        if let Some(text) = line.strip_prefix('#') {
            if next == 0 {
                // The help header, or anything else written above the diff.
                continue;
            }
            let Some(anchor) = &want[next - 1].anchor else {
                return Err(Mangled::Unanchored { line: n });
            };
            if let Some(line) = blank.typed {
                return Err(Mangled::Empty { line });
            }
            blank.under = blank.under.or(blank.taken);
            let text = text.strip_prefix(' ').unwrap_or(text).to_owned();
            commented = true;
            match &mut open {
                Some((_, lines)) => lines.push(text),
                None => open = Some((anchor.clone(), vec![text])),
            }
            continue;
        }
        close(&mut open, &mut out);
        match want.get(next) {
            // A blank line where the diff has a blank line (an editor trimmed its space) is that
            // diff line.
            Some(expected) if expected.text.trim_end() == line.trim_end() => {
                next += 1;
                if !line.trim().is_empty() {
                    (blank, commented) = (Blank::default(), false);
                } else if line.is_empty() {
                    blank.taken = blank.taken.or(Some(n));
                }
            }
            // One typed below a comment. With another comment under an empty line that was taken
            // for the diff's, it is not known which of the two was.
            Some(_) if line.trim().is_empty() && commented && blank.under.is_none() => {
                blank.typed = blank.typed.or(Some(n));
            }
            Some(_) if line.trim().is_empty() => return Err(Mangled::Empty { line: n }),
            // Blank lines an editor leaves after the end are not a change.
            None if line.trim().is_empty() => {}
            _ => return Err(Mangled::Changed { line: n }),
        }
    }
    close(&mut open, &mut out);
    // Whitespace-only diff lines at the very end (a blank context line) are what an editor
    // trims with the buffer's trailing whitespace: not missing.
    if want[next.min(want.len())..].iter().any(|l| !l.text.trim().is_empty()) {
        return Err(Mangled::Missing { line: last + 1 });
    }
    Ok(out)
}

/// The empty lines [`parse`] has met below one diff line, by their line in the edited buffer.
#[derive(Default)]
struct Blank {
    /// The first taken for a blank line of the diff.
    taken: Option<usize>,
    /// That line, once a comment stands under it.
    under: Option<usize>,
    /// The first that the diff does not have.
    typed: Option<usize>,
}

/// End the comment being written: kept when it has any words, without its edge blank lines.
fn close(open: &mut Option<(Anchor, Vec<String>)>, out: &mut Vec<LineComment>) {
    let Some((anchor, lines)) = open.take() else { return };
    let body = lines.join("\n");
    let body = body.trim_matches('\n').trim_end();
    if body.trim().is_empty() {
        return;
    }
    out.push(LineComment {
        path: anchor.path,
        line: anchor.line,
        body: body.to_owned(),
        side: anchor.side,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,4 +10,4 @@ fn main() {
 keep one
-old line
+new line
 keep two
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";

    fn seed() -> String {
        annotate(42, &RepoSlug::new("o", "r"), DIFF, &[])
    }

    /// Insert `extra` lines after the line of the seed that equals `after`.
    fn with_after(after: &str, extra: &[&str]) -> String {
        let mut out = String::new();
        for line in seed().lines() {
            out.push_str(line);
            out.push('\n');
            if line == after {
                for e in extra {
                    out.push_str(e);
                    out.push('\n');
                }
            }
        }
        out
    }

    fn c(path: &str, line: i64, side: Side, body: &str) -> LineComment {
        LineComment { path: path.to_owned(), line, body: body.to_owned(), side }
    }

    #[test]
    fn added_removed_and_context_lines_anchor_to_the_right_side() {
        let mut edited = with_after("+new line", &["# on the new line"]);
        edited = edited.replace("-old line\n", "-old line\n# on the old line\n");
        edited = edited.replace(" keep two\n", " keep two\n# on context\n");
        edited = edited.replace("-bye\n", "-bye\n# why delete?\n");
        assert_eq!(
            parse(DIFF, &seed(), &edited).unwrap(),
            [
                c("src/a.rs", 11, Side::Old, "on the old line"),
                c("src/a.rs", 11, Side::New, "on the new line"),
                c("src/a.rs", 12, Side::New, "on context"),
                c("gone.txt", 1, Side::Old, "why delete?"),
            ]
        );
    }

    /// Bug this prevents: a comment written under `\ No newline at end of file` refused as
    /// "not under a line", though it is plainly about the line the marker qualifies. It lands
    /// on that line.
    #[test]
    fn a_comment_under_no_newline_takes_the_line_before() {
        let diff = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1 +1 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
";
        let edited = format!("{diff}# about new\n").replacen(
            "-old\n\\ No newline at end of file\n",
            "-old\n\\ No newline at end of file\n# about old\n",
            1,
        );
        let got = parse(diff, diff, &edited).unwrap();
        let at: Vec<(i64, Side)> = got.iter().map(|c| (c.line, c.side)).collect();
        assert_eq!(at, [(1, Side::Old), (1, Side::New)], "{got:?}");
    }

    #[test]
    fn multi_line_comments_join_and_hash_alone_is_blank() {
        let edited = with_after(" keep one", &["# first", "#", "# third", "#second-style"]);
        assert_eq!(
            parse(DIFF, &seed(), &edited).unwrap(),
            [c("src/a.rs", 10, Side::New, "first\n\nthird\nsecond-style")]
        );
    }

    /// A bare `#` inside a comment is a paragraph break in that one comment, the way to write a
    /// blank line in it.
    #[test]
    fn a_bare_hash_is_a_paragraph_break_in_one_comment() {
        let edited = with_after(" keep one", &["# first paragraph", "#", "# second paragraph"]);
        assert_eq!(
            parse(DIFF, &seed(), &edited).unwrap(),
            [c("src/a.rs", 10, Side::New, "first paragraph\n\nsecond paragraph")]
        );
    }

    /// A removed line, a blank context line, an added line.
    const BLANK_CONTEXT: &str = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
-old
 
+new
";

    /// The seed of [`BLANK_CONTEXT`] with its diff lines from `-old` on replaced by `lines`.
    fn blank_context(lines: &[&str]) -> String {
        let seed = annotate(1, &RepoSlug::new("o", "r"), BLANK_CONTEXT, &[]);
        let head = &seed[..seed.find("-old\n").unwrap()];
        format!("{head}{}\n", lines.join("\n"))
    }

    /// Bug this prevents: an empty line typed beside a blank context line putting a comment on
    /// whichever of the two the parser guessed was the diff's. Where that is in doubt, the line is
    /// refused, saying how to write a blank line in a comment, and nothing is placed. An empty
    /// line below a comment with no comment after it leaves no doubt.
    #[test]
    fn an_empty_line_is_refused_only_where_it_leaves_a_comment_in_doubt() {
        let shown = annotate(1, &RepoSlug::new("o", "r"), BLANK_CONTEXT, &[]);
        let parsed = |lines: &[&str]| parse(BLANK_CONTEXT, &shown, &blank_context(lines));
        // The context line, its space trimmed by the editor: it is the diff's.
        assert_eq!(
            parsed(&["-old", "# on old", "", "+new"]).unwrap(),
            [c("a.txt", 1, Side::Old, "on old")]
        );
        // Two empty lines where the diff has one: refused, not placed on either.
        let two = ["-old", "", "# which?", "", "+new"];
        let line = blank_context(&two[..4]).lines().count();
        let e = parsed(&two).unwrap_err();
        assert_eq!(e, Mangled::Empty { line });
        assert!(e.to_string().contains("write a blank comment line as `#`"), "{e}");
        // The second comment is under the first's line, or under the context line.
        assert!(matches!(
            parsed(&["-old", "# on old", "", "# more", " ", "+new"]),
            Err(Mangled::Empty { .. })
        ));
        assert!(matches!(
            parsed(&["-old", "# on old", "", "", "# more", "+new"]),
            Err(Mangled::Empty { .. })
        ));
        assert_eq!(
            parsed(&["-old", "# on old", "", "", "+new"]).unwrap(),
            [c("a.txt", 1, Side::Old, "on old")]
        );
        // The editor kept the context line's space, so the empty line is the one that was typed.
        assert_eq!(
            parsed(&["-old", "# on old", "", " ", "+new", "# on new"]).unwrap(),
            [c("a.txt", 1, Side::Old, "on old"), c("a.txt", 2, Side::New, "on new")]
        );
        // Between a comment and an ordinary diff line too, but not where no comment is.
        let edited = with_after(" keep one", &["# first", ""]);
        assert_eq!(parse(DIFF, &seed(), &edited).unwrap(), [c("src/a.rs", 10, Side::New, "first")]);
        let edited = with_after(" keep one", &["# first", "", "# second"]);
        assert!(matches!(parse(DIFF, &seed(), &edited), Err(Mangled::Empty { .. })));
        let edited = with_after(" keep one", &[""]);
        assert!(matches!(parse(DIFF, &seed(), &edited), Err(Mangled::Empty { .. })));
    }

    #[test]
    fn existing_comments_are_shown_and_ignored_on_parse() {
        let existing = forgejo_model::PullReviewComment {
            path: "src/a.rs".into(),
            position: 11,
            body: "already said\ntwice".into(),
            user: Some(forgejo_model::User { login: "bob".into(), ..Default::default() }),
            ..Default::default()
        };
        let seed = annotate(42, &RepoSlug::new("o", "r"), DIFF, &[existing]);
        assert!(seed.contains("+new line\n### bob: already said\n### twice\n"), "{seed}");
        assert!(seed.starts_with("# Reviewing o/r#42\n"), "{seed}");
        assert_eq!(parse(DIFF, &seed, &seed).unwrap(), []);
    }

    /// Bug this prevents: comments placed by `commit_id == head`, which Forgejo never meant:
    /// its `commit_id` is the commit that last changed the commented line (`git blame`), so a
    /// comment on a line an earlier commit wrote was listed as outdated, and one whose line had
    /// since changed was shown under whatever that line number holds now. As Forgejo's own
    /// invalidation does, a comment stays on its line while that line (its `position`, new side,
    /// or `original_position`, old side) is in today's diff and reads as it did (the last line
    /// of the comment's `diff_hunk`); any other is listed apart as outdated, never dropped.
    #[test]
    fn comments_are_placed_while_their_line_reads_as_it_did() {
        let comment = |body: &str, path: &str, position: u64, hunk_end: &str| {
            forgejo_model::PullReviewComment {
                path: path.into(),
                position,
                body: body.into(),
                // The blamed commit, never today's head: placement does not depend on it.
                commit_id: "blamed0".into(),
                diff_hunk: format!(
                    "@@ -{0},2 +{0},2 @@\n keep one\n{hunk_end}",
                    position.saturating_sub(1)
                ),
                user: Some(forgejo_model::User { login: "bob".into(), ..Default::default() }),
                ..Default::default()
            }
        };
        // Forgejo's number is the line's in the commit that wrote it.
        let recorded = |mut c: forgejo_model::PullReviewComment| {
            c.position = 3;
            c
        };
        let existing = [
            recorded(comment("current", "src/a.rs", 11, "+new line")),
            comment("stale", "src/a.rs", 11, "+what it said before"),
            comment("moved away", "src/a.rs", 99, "+new line"),
            comment("other file", "src/b.rs", 11, "+new line"),
        ];
        let seed = annotate(42, &RepoSlug::new("o", "r"), DIFF, &existing);
        assert!(seed.contains("+new line\n### bob: current\n"), "{seed}");
        let diff_at = seed.find("diff --git").unwrap();
        for (said, at) in
            [("stale", "src/a.rs:11"), ("moved away", "src/a.rs:99"), ("other file", "src/b.rs:11")]
        {
            let listed = seed
                .find(&format!("### bob (outdated, {at}): {said}"))
                .unwrap_or_else(|| panic!("{said} listed as outdated: {seed}"));
            assert!(listed < diff_at, "above the diff: {seed}");
        }
        assert_eq!(parse(DIFF, &seed, &seed).unwrap(), []);
    }

    #[test]
    fn an_edited_diff_line_is_mangled_with_its_number() {
        let seed = seed();
        let help = seed.lines().take_while(|l| l.starts_with('#')).count();
        let edited = seed.replace("+new line", "+newer line");
        // `+new line` is the 8th line of the diff.
        assert_eq!(parse(DIFF, &seed, &edited), Err(Mangled::Changed { line: help + 8 }));
        let removed = seed.replace(" keep two\n", "");
        assert!(matches!(parse(DIFF, &seed, &removed), Err(Mangled::Changed { .. })));
        let cut = seed.replace("-bye\n", "");
        assert!(matches!(parse(DIFF, &seed, &cut), Err(Mangled::Missing { .. })));
        let header = with_after("@@ -10,4 +10,4 @@ fn main() {", &["# on a header"]);
        assert!(matches!(parse(DIFF, &seed, &header), Err(Mangled::Unanchored { .. })));
    }

    #[test]
    fn crlf_editors_parse_the_same() {
        let lf = with_after("+new line", &["# nit", "# more"]);
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(parse(DIFF, &seed(), &crlf).unwrap(), parse(DIFF, &seed(), &lf).unwrap());
        assert_eq!(
            parse(DIFF, &seed(), &crlf).unwrap(),
            [c("src/a.rs", 11, Side::New, "nit\nmore")]
        );
    }

    #[test]
    fn no_comments_parses_to_empty() {
        assert_eq!(parse(DIFF, &seed(), &seed()).unwrap(), []);
        // An editor that strips trailing whitespace and adds a final blank line changes nothing.
        let tidied: String = seed().lines().map(|l| format!("{}\n", l.trim_end())).collect();
        assert_eq!(parse(DIFF, &seed(), &format!("{tidied}\n")).unwrap(), []);
    }

    /// Bug this prevents: a diff ending in a blank context line (` `), which an editor strips
    /// with the buffer's trailing whitespace, refused as cut short. Whitespace-only diff lines
    /// missing at the very end are not a change.
    #[test]
    fn trailing_blank_diff_lines_an_editor_trimmed_are_present() {
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n \n \n";
        let edited = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n# nit\n";
        assert_eq!(parse(diff, diff, edited).unwrap(), [c("f", 1, Side::New, "nit")]);
        // A line with words in it is still missed.
        let cut = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n";
        assert!(matches!(parse(diff, diff, cut), Err(Mangled::Missing { .. })));
    }

    /// Bug this prevents: a `###` line the reviewer wrote (a Markdown heading, say) dropped
    /// without a word, as if it were a comment already on the pull request. Only the `###` lines
    /// fjo showed are skipped; another is refused, naming its line, and nothing is sent.
    #[test]
    fn a_hash_hash_hash_line_fjo_did_not_show_is_refused() {
        let seed = seed();
        let help = seed.lines().take_while(|l| l.starts_with('#')).count();
        let edited = with_after("+new line", &["### Heading", "# body"]);
        assert_eq!(parse(DIFF, &seed, &edited), Err(Mangled::Stray { line: help + 9 }));
        let said = Mangled::Stray { line: 3 }.to_string();
        assert!(said.contains("line 3") && said.contains("\"# \""), "{said}");
    }

    /// Bug this prevents: a comment on a removed line of a renamed file sent under its new name,
    /// which the old version does not have: Forgejo answers a 500.
    #[test]
    fn a_removed_line_of_a_renamed_file_is_under_its_old_name() {
        let diff = "diff --git a/old.txt b/new.txt\nrename from old.txt\nrename to new.txt\n\
                    --- a/old.txt\n+++ b/new.txt\n@@ -1 +1 @@\n-a\n+b\n";
        let edited = diff.replace("-a\n", "-a\n# was\n") + "# is\n";
        assert_eq!(
            parse(diff, diff, &edited).unwrap(),
            [c("old.txt", 1, Side::Old, "was"), c("new.txt", 1, Side::New, "is")]
        );
    }

    #[test]
    fn the_lines_a_diff_shows_come_from_its_hunks() {
        let diff = "@@ -10,4 +10,6 @@ fn main() {\n+@@ x\n@@ -30 +32,0 @@\n@@ -1,2 +1 @@ x\n";
        assert_eq!(shown(diff, Side::Old), [10..=13, 30..=30, 1..=2]);
        assert_eq!(shown(diff, Side::New), [10..=15, 1..=1]);
    }

    #[test]
    fn hunk_headers_and_file_names_are_read() {
        assert_eq!(hunk_start("@@ -1 +0,0 @@"), Some((1, 0)));
        assert_eq!(hunk_start("@@ -12,7 +14,8 @@ fn x"), Some((12, 14)));
        assert_eq!(file_name("b/with space.txt\t").as_deref(), Some("with space.txt"));
        assert_eq!(file_name("/dev/null"), None);
    }

    /// A path git C-quoted (octal UTF-8) anchors comments under its real name.
    #[test]
    fn c_quoted_paths_are_decoded() {
        assert_eq!(file_name(r#""b/caf\303\251.txt""#).as_deref(), Some("café.txt"));
        assert_eq!(file_name("b/with space.txt\t").as_deref(), Some("with space.txt"));
        assert_eq!(file_name("\"b/caf\\303\\251 x.txt\"\t").as_deref(), Some("café x.txt"));
        assert_eq!(file_name("/dev/null"), None);
    }
}
