//! Cell renderers for human tables and detail views.
//!
//! One implementation of each: relative and absolute times, yes/no flags, state words, label
//! chips and terminal markdown. A command picks the blank and yes/no *form* it has always
//! printed ([`Blank`], [`YesNo`]), so moving a renderer here never changes a column.

use std::fmt::Display;

use forgejo_core::types::{HexColor, Timestamp};
use forgejo_model::Label;
use jiff::tz::TimeZone;

use crate::output::Term;
use crate::output::color::{autocolor, paint};
use crate::output::template::funcs::timeago_ts;

/// What a cell shows when it has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blank {
    /// Nothing: the cell is empty.
    Empty,
    /// `—`.
    EmDash,
    /// `-`.
    Dash,
}

impl Blank {
    /// The text of the blank form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::EmDash => "—",
            Self::Dash => "-",
        }
    }
}

/// How a boolean reads in a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YesNo {
    /// `yes`, or an empty cell: a column scanned for the rows that have the property.
    YesBlank,
    /// `yes` or `no`: a detail view, where every fact is spelled out.
    YesNo,
}

/// `yes` for true; for false, whatever `style` says.
pub const fn yes_no(b: bool, style: YesNo) -> &'static str {
    match (b, style) {
        (true, YesNo::YesBlank | YesNo::YesNo) => "yes",
        (false, YesNo::YesBlank) => "",
        (false, YesNo::YesNo) => "no",
    }
}

/// `-` for an absent value, so a column never collapses.
pub fn dash(s: &str) -> String {
    if s.trim().is_empty() { Blank::Dash.as_str().to_owned() } else { s.to_owned() }
}

/// The timestamp when it is present and set: Forgejo sends Go's zero time or the unix epoch for an
/// unset field, and those are no more a value than an absent one.
fn set(ts: Option<&Timestamp>) -> Option<&Timestamp> {
    ts.filter(|t| !t.is_unset())
}

/// `3 minutes ago`, `in 1 minute`, or `blank` when absent or unset.
///
/// The words are [`timeago_ts`]'s, which the template `timeago` function also uses, so a column
/// and `--template '{{timeago .updated_at}}'` agree on the same field of the same response.
pub fn ago(ts: Option<&Timestamp>, blank: Blank) -> String {
    set(ts).map_or_else(|| blank.as_str().to_owned(), timeago_ts)
}

/// `2026-09-12` (UTC) for a date-only column, or `blank` when absent or unset.
pub fn date(ts: Option<&Timestamp>, blank: Blank) -> String {
    set(ts).map_or_else(
        || blank.as_str().to_owned(),
        |t| t.as_jiff().to_zoned(TimeZone::UTC).strftime("%Y-%m-%d").to_string(),
    )
}

/// A due date as the day it is on for the server, which is the day somebody chose, or `blank` when
/// absent or unset. Its UTC day is another one for a server west of UTC.
pub fn due(ts: Option<&Timestamp>, blank: Blank) -> String {
    set(ts).map_or_else(|| blank.as_str().to_owned(), |t| t.day().to_string())
}

/// `2026-09-12 14:03` in `tz`, or `blank` when absent or unset.
///
/// The zone is a parameter so the formatting is testable: a test that went through the system
/// zone would assert a different string on a developer's machine than in CI. Commands use
/// [`when`].
pub fn local_time(ts: Option<&Timestamp>, tz: &TimeZone, blank: Blank) -> String {
    set(ts).map_or_else(
        || blank.as_str().to_owned(),
        |t| t.as_jiff().to_zoned(tz.clone()).strftime("%Y-%m-%d %H:%M").to_string(),
    )
}

/// [`local_time`] in the reader's own zone, `-` when unset.
///
/// Local rather than UTC because the reader is a person deciding whether something happened this
/// morning, and `git log` sets that expectation.
pub fn when(ts: Option<Timestamp>) -> String {
    local_time(ts.as_ref(), &TimeZone::system(), Blank::Dash)
}

/// The instant exactly as RFC 3339 (`2024-05-01T10:00:00Z`), or empty when absent.
///
/// For the columns that print the server's own value rather than a reading of it. An unset
/// sentinel is printed as sent, so the cell says what the server said.
pub fn rfc3339(ts: Option<&Timestamp>) -> String {
    ts.map(ToString::to_string).unwrap_or_default()
}

/// A state word (`open`, `merged`, `failure`, `running`, ...) coloured by the shared state map;
/// a word the map does not know is printed unchanged.
pub fn state_cell(term: &Term, state: impl Display) -> String {
    autocolor(term, &state.to_string())
}

/// A label's name, painted in the label's own colour on a colour terminal.
///
/// Forgejo stores the colour as `RRGGBB` or `RGB` (sometimes with a leading `#`); anything else,
/// such as a name, leaves the label plain rather than failing. It is applied as a
/// **foreground** colour: as a background it would be unreadable against half the themes in
/// use, since Forgejo does not record whether the label was designed for a light or dark one.
pub fn label_chip(term: &Term, label: &Label) -> String {
    chip(term, &label.name, &label.color)
}

/// [`label_chip`] for a label that is not a [`Label`] (a label set's template): `name` painted in
/// `color` on a colour terminal, plain otherwise.
pub fn chip(term: &Term, name: &str, color: &str) -> String {
    match (term.color, color.parse::<HexColor>()) {
        (true, Ok(color)) => {
            let (r, g, b) = color.rgb();
            let style = anstyle::Style::new()
                .fg_color(Some(anstyle::Color::Rgb(anstyle::RgbColor(r, g, b))));
            paint(term, style, name)
        }
        _ => name.to_owned(),
    }
}

/// A very small markdown renderer for terminal detail views.
///
/// No markdown crate: adding a dependency is out of scope for this change, and the useful
/// subset is small. Headings become bold, list bullets become `•`, fenced code is indented and
/// dimmed, and inline emphasis markers are dropped. Everything else is passed through
/// verbatim, because mangling text nobody asked to be reformatted is worse than leaving a `*`
/// on screen. When output is not a terminal the text is returned unchanged — a piped body must
/// stay byte-identical to what the server holds.
pub fn markdown(term: &Term, text: &str) -> String {
    if !term.tty {
        return text.to_owned();
    }
    let bold = anstyle::Style::new().bold();
    let dim = anstyle::Style::new().dimmed();
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push_str(&paint(term, dim, &format!("    {trimmed}")));
        } else if let Some(rest) = trimmed.trim_start().strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            out.push_str(&paint(term, bold, heading));
        } else if let Some(rest) = bullet(trimmed) {
            out.push_str(&format!("  • {}", inline(rest)));
        } else {
            out.push_str(&inline(trimmed));
        }
        out.push('\n');
    }
    out
}

fn bullet(line: &str) -> Option<&str> {
    let t = line.trim_start();
    ["- ", "* ", "+ "].iter().find_map(|m| t.strip_prefix(m))
}

/// Drop **paired** `**` and `__` emphasis markers. Single `*`/`_` are left alone, and so are
/// backticks: in a terminal a backtick is the only signal that `--json` is a literal rather
/// than prose, and unlike emphasis, removing it destroys the one thing the span was carrying.
///
/// # Why the pairing test
///
/// This used to replace unconditionally, which ate any line with an ODD number of markers:
///
/// | input | was | is |
/// | --- | --- | --- |
/// | `capacity is 2 ** 10 bytes` | `capacity is 2  10 bytes` | unchanged |
/// | `**********` (a rule line) | (empty line) | unchanged |
/// | `the separator is ***` | `the separator is *` | unchanged |
/// | `GLOB is a__b` | `GLOB is ab` | unchanged |
///
/// The first turns a true statement false, and the second silently deletes a line that was
/// carrying meaning. Both reach `fjo issue view` and `fjo release view`, on a TTY only.
///
/// The rule is `cmd/repo/view.rs::inline`'s, arrived at independently there and correct; this
/// copy had drifted. It is a heuristic, not a parser, and it is still wrong for an even number
/// of markers that were never emphasis — `if __name__ == "__main__":` renders as
/// `if name == "main":` here and in `repo`'s copy alike. A real fix is a markdown parser, which
/// is a larger decision than either renderer should make on its own.
fn inline(line: &str) -> String {
    let mut out = line.to_owned();
    for marker in ["**", "__"] {
        let n = out.matches(marker).count();
        if n >= 2 && n.is_multiple_of(2) {
            out = out.replace(marker, "");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Found by diffing this against `cmd/repo/view.rs::inline` on the same inputs, after the
    /// two were noticed to disagree. Every row here was wrong before the pairing test.
    #[test]
    fn an_odd_run_of_markers_is_not_emphasis_and_must_survive() {
        for line in [
            "capacity is 2 ** 10 bytes",
            "the separator is ***",
            "**********",
            "**Note: this is unclosed",
            "GLOB is a__b",
        ] {
            assert_eq!(inline(line), line, "an odd run of markers was eaten: {line:?}");
        }
    }

    /// The pairing test must not stop it doing its job.
    #[test]
    fn paired_emphasis_is_still_dropped_and_backticks_are_still_kept() {
        assert_eq!(inline("a **bold** word"), "a bold word");
        assert_eq!(inline("an __underlined__ word"), "an underlined word");
        // A backtick is the only mark that survives, deliberately: without it `--json` reads
        // as prose rather than as something to type.
        assert_eq!(inline("pass `--json` to it"), "pass `--json` to it");
        // Single markers were never touched, despite what the old doc comment claimed.
        assert_eq!(inline("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(inline("snake_case_name"), "snake_case_name");
    }

    /// Bug this prevents: a label created with a three-digit colour (`-c f00`, which Forgejo
    /// accepts) printed uncoloured, because only six digits were read.
    #[test]
    fn label_chips_are_painted_in_three_or_six_digit_colours_and_never_panic() {
        let term = Term { color: true, ..Term::tty(80) };
        let chip = |color: &str| {
            let label = Label { name: "bug".into(), color: color.into(), ..Label::default() };
            label_chip(&term, &label)
        };
        assert_eq!(chip("#e11d21"), "\x1b[38;2;225;29;33mbug\x1b[0m");
        assert_eq!(chip("e11d21"), chip("#e11d21"));
        assert_eq!(chip("f00"), "\x1b[38;2;255;0;0mbug\x1b[0m");
        assert_eq!(chip("red"), "bug");
        assert_eq!(chip(""), "bug");
        assert_eq!(chip("#12345"), "bug");
    }

    /// A piped body must be byte-identical to what the server holds: a script doing
    /// `fjo issue view 1 --json body --jq .body > file` and one doing `fjo issue view 1`
    /// should not disagree about the text.
    #[test]
    fn markdown_is_untouched_when_output_is_not_a_terminal() {
        let src = "# Title\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n";
        assert_eq!(markdown(&Term::piped(), src), src);
        let rendered = markdown(&Term::tty(80), src);
        assert!(rendered.contains("Title"), "{rendered}");
        assert!(rendered.contains("• one"), "{rendered}");
        assert!(!rendered.contains("```"), "{rendered}");
    }

    fn at(s: &str) -> Timestamp {
        Timestamp::from_jiff(s.parse().expect("a valid instant"))
    }

    /// Go's zero time, which is what Forgejo actually sends for an unset field.
    fn go_zero() -> Timestamp {
        at("0001-01-01T00:00:00Z")
    }

    #[test]
    fn each_blank_form_is_its_own_text() {
        assert_eq!(Blank::Empty.as_str(), "");
        assert_eq!(Blank::EmDash.as_str(), "—");
        assert_eq!(Blank::Dash.as_str(), "-");
    }

    #[test]
    fn each_yes_no_form_says_yes_and_differs_only_on_false() {
        assert_eq!(yes_no(true, YesNo::YesBlank), "yes");
        assert_eq!(yes_no(false, YesNo::YesBlank), "");
        assert_eq!(yes_no(true, YesNo::YesNo), "yes");
        assert_eq!(yes_no(false, YesNo::YesNo), "no");
    }

    #[test]
    fn an_absent_value_becomes_a_dash_so_a_column_never_collapses() {
        assert_eq!(dash(""), "-");
        assert_eq!(dash("   "), "-");
        assert_eq!(dash("main"), "main");
    }

    /// Bug this prevents: rendering Forgejo's "unset" sentinel (Go's zero time, or the unix epoch)
    /// as `55 years ago`, `0001-01-01` or `1970-01-01` in a column.
    #[test]
    fn absent_and_unset_timestamps_render_as_the_blank_form_asked_for() {
        for blank in [Blank::Empty, Blank::EmDash, Blank::Dash] {
            for ts in [None, Some(Timestamp::default()), Some(go_zero())] {
                let ts = ts.as_ref();
                assert_eq!(ago(ts, blank), blank.as_str(), "{ts:?}");
                assert_eq!(date(ts, blank), blank.as_str(), "{ts:?}");
                assert_eq!(local_time(ts, &TimeZone::UTC, blank), blank.as_str(), "{ts:?}");
            }
        }
        assert_eq!(when(None), "-");
        assert_eq!(when(Some(go_zero())), "-");
    }

    /// Pinned in UTC, because the point is the *format*.
    #[test]
    fn a_real_timestamp_is_a_date_or_a_time_to_the_minute() {
        let ts = at("2026-09-10T09:15:42Z");
        assert_eq!(date(Some(&ts), Blank::EmDash), "2026-09-10");
        assert_eq!(local_time(Some(&ts), &TimeZone::UTC, Blank::Dash), "2026-09-10 09:15");
    }

    /// The raw form keeps whatever the server sent, sentinel included: it is the column of
    /// record, not a reading of it.
    #[test]
    fn rfc3339_prints_the_instant_as_sent_and_nothing_when_absent() {
        assert_eq!(rfc3339(Some(&at("2024-05-01T10:00:00Z"))), "2024-05-01T10:00:00Z");
        assert_eq!(rfc3339(Some(&go_zero())), "0001-01-01T00:00:00Z");
        assert_eq!(rfc3339(None), "");
    }

    #[test]
    fn a_state_cell_is_coloured_only_on_a_colour_terminal_and_unknown_words_pass_through() {
        let colour = Term { color: true, ..Term::tty(80) };
        assert_eq!(state_cell(&colour, "open"), "\x1b[32mopen\x1b[0m");
        assert_eq!(state_cell(&colour, "needs_rebase"), "needs_rebase");
        assert_eq!(state_cell(&Term::piped(), "open"), "open");
    }

    /// Bug this prevents: a column and `--template '{{timeago .updated_at}}'` printing
    /// different words for the same field of the same response.
    ///
    /// A copy of the buckets once lived beside the issue commands and drifted: `about 3 minutes
    /// ago` against `3 minutes ago`, `just now` against `less than a minute ago`, and no future
    /// case at all. The offsets sit in the ranges the snapshots do not reach.
    #[test]
    fn the_column_and_the_template_helper_render_the_same_words() {
        for offset_secs in [0_i64, 30, 60, 180, 2_700, 5_400, 90_000, 3_000_000, -60, -3_600] {
            let then = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(offset_secs);
            let column = ago(Some(&Timestamp::from_jiff(then)), Blank::EmDash);
            let text = then.to_string();
            let template = crate::output::template::funcs::timeago(text.as_str());
            assert_eq!(column, template, "offset {offset_secs}s");
        }
    }
}
