//! Go-style durations, parsed and formatted.
//!
//! Forgejo's tracked time is an integer number of seconds on the wire, but nobody thinks in
//! seconds: the web UI, `tea`, and every issue tracker anyone has used take `1h25m`. So the
//! command line takes `1h25m` and this module is the only place that knows how.
//!
//! # Where the grammar lives
//!
//! The Go-duration grammar itself is [`forgejo_core::types::duration`]'s, shared with settings such
//! as `http_timeout` that the library validates. This module adds what is particular to tracked
//! time: whole seconds, rounding, refusing zero and negatives with advice, and formatting.

use std::str::FromStr;

use forgejo_core::error::usage;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::duration::{DurationError, parse_go_nanos};

use super::Refusal;

/// One second, in nanoseconds.
const NANOS_PER_SEC: i128 = 1_000_000_000;

/// Why a duration too long for any arithmetic is refused.
const TOO_LONG: &str = "that is longer than the API can represent";

/// A length of tracked work: a Go-style duration of at least one whole second.
///
/// The positional of `fjo times add`, parsed by [`parse_seconds`]'s rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkDuration {
    seconds: i64,
}

impl WorkDuration {
    /// The duration in whole seconds, as the API records it.
    pub fn seconds(self) -> i64 {
        self.seconds
    }
}

impl FromStr for WorkDuration {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        Ok(Self { seconds: parse_seconds(s)? })
    }
}

/// How often a mirror syncs, as Forgejo reads it with Go's `time.ParseDuration`.
///
/// Typed with [`parse_nanos`]'s grammar (`8h`, `30m`, `1h30m`) and re-emitted in the canonical
/// `8h0m0s` form, so what reaches the server never depends on which spellings Go's parser takes.
/// `0` is `0s`: "never on a schedule, only when asked". A negative interval is refused. Forgejo
/// itself refuses anything below its `MIN_INTERVAL` (ten minutes by default) and says so.
///
/// Shared by `fjo mirror add --interval` and `fjo repo migrate --mirror-interval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorInterval {
    /// Whole seconds; `0` is "only when asked".
    seconds: u64,
}

impl MirrorInterval {
    /// The interval as Go writes it, for the request body: `8h0m0s`, or `0s`.
    pub fn as_go(self) -> String {
        if self.is_never() {
            return "0s".to_owned();
        }
        let (h, m, s) = self.parts();
        format!("{h}h{m}m{s}s")
    }

    /// Whether this is `0s`: the mirror syncs only when asked.
    pub fn is_never(self) -> bool {
        self.seconds == 0
    }

    /// Hours, minutes and seconds.
    fn parts(self) -> (u64, u64, u64) {
        (self.seconds / 3_600, self.seconds % 3_600 / 60, self.seconds % 60)
    }
}

impl FromStr for MirrorInterval {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        // Checked before the grammar, whose own negative refusal is about tracked time.
        if s.trim().starts_with('-') {
            return Err(Refusal::new(format!("a mirror interval cannot be negative, not {s:?}")));
        }
        let nanos = parse_nanos(s)?;
        if nanos == 0 {
            return Ok(Self { seconds: 0 });
        }
        let seconds = nanos / NANOS_PER_SEC;
        // Forgejo keeps whole seconds, and `0s` means "never on a schedule": a sub-second
        // interval silently turning into that is the opposite of what was asked for.
        if seconds == 0 {
            return Err(Refusal::new(format!(
                "a mirror interval is whole seconds, and {s:?} is less than one; write 0 for \
                 \"only when asked\", or at least 1s"
            )));
        }
        // Not negative (refused above, and the grammar has no sign). Go's `time.Duration` is
        // `i64` nanoseconds (about 2562047h), so anything longer is one Forgejo cannot read back.
        let seconds = u64::try_from(seconds)
            .ok()
            .filter(|&secs| i128::from(secs) * NANOS_PER_SEC <= i128::from(i64::MAX))
            .ok_or_else(|| Refusal::new(format!("{s:?} is too long for a mirror interval")))?;
        // Forgejo keeps whole seconds; a fraction would be dropped without a word.
        if nanos % NANOS_PER_SEC != 0 {
            return Err(Refusal::new(format!(
                "a mirror interval is whole seconds, and {s:?} is not; write it without the \
                 fraction"
            )));
        }
        Ok(Self { seconds })
    }
}

/// For a reader: the non-zero parts only, `30m`, `1h30m`, `8h`; `0s` for "only when asked".
impl std::fmt::Display for MirrorInterval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_never() {
            return f.write_str("0s");
        }
        let (h, m, s) = self.parts();
        for (n, unit) in [(h, "h"), (m, "m"), (s, "s")] {
            if n > 0 {
                write!(f, "{n}{unit}")?;
            }
        }
        Ok(())
    }
}

/// Parse a Go-style duration into whole seconds.
///
/// The API records integer seconds, so the result is rounded to nearest rather than truncated:
/// `90.6s` recorded as 90 loses time the user said they spent, and always-down accumulates.
pub fn parse_seconds(input: &str) -> Result<i64> {
    let nanos = parse_nanos(input)?;
    if nanos == 0 {
        return Err(bad(input, "a duration of zero would record nothing"));
    }
    let secs =
        nanos.checked_add(NANOS_PER_SEC / 2).ok_or_else(|| bad(input, TOO_LONG))? / NANOS_PER_SEC;
    if secs == 0 {
        return Err(bad(
            input,
            "Forgejo records tracked time in whole seconds, and this rounds to zero",
        ));
    }
    i64::try_from(secs).map_err(|_| bad(input, TOO_LONG))
}

/// Parse a Go-style duration into nanoseconds.
///
/// The grammar is [`forgejo_core::types::duration`]'s; this adds tracked time's own refusal of a
/// negative duration, which names the commands that do what a negative one would.
pub fn parse_nanos(input: &str) -> Result<i128> {
    parse_go_nanos(input).map_err(|e| match e {
        DurationError::Negative => bad(
            input,
            "tracked time cannot be negative; to remove an entry use `fjo times delete`, or \
             `fjo times reset` to clear an issue",
        ),
        DurationError::TooLong => bad(input, TOO_LONG),
        e => bad(input, &e.to_string()),
    })
}

/// Render seconds the way [`parse_seconds`] accepts them: `1h 25m`, `3d 4h`, `45s`, `0s`.
///
/// Zero components are omitted, so a two-week total does not read `14d 0h 0m 0s`. Days and
/// weeks are used because a repository total of `1w 2d 3h` is legible and `219h` is not.
pub fn format(seconds: i64) -> String {
    if seconds == 0 {
        return "0s".to_owned();
    }
    let negative = seconds < 0;
    let mut rest = seconds.unsigned_abs();
    let mut parts: Vec<String> = Vec::new();
    for (unit, size) in [("w", 604_800u64), ("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
        let n = rest / size;
        if n > 0 {
            parts.push(format!("{n}{unit}"));
            rest -= n * size;
        }
    }
    let body = parts.join(" ");
    // A negative total should be impossible — `parse_seconds` refuses one — but the API is the
    // source of truth for what is stored, and printing `-1h` is more honest than `1h`.
    if negative { format!("-{body}") } else { body }
}

/// The compact form, for a table column where every character costs width: `1h25m`.
pub fn format_compact(seconds: i64) -> String {
    format(seconds).replace(' ', "")
}

fn bad(input: &str, why: &str) -> Error {
    usage(format!(
        "invalid duration {input:?}: {why}. Use units, such as 1h25m, 90m, 2h, 45s, 1.5h, or 3d. Spaces between parts are allowed."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_work_duration_is_whole_seconds_and_refuses_what_parse_seconds_refuses() {
        assert_eq!("1h25m".parse::<WorkDuration>().unwrap().seconds(), 5_100);
        let e = forgejo_core::Error::from("90".parse::<WorkDuration>().unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("write 90m for minutes"), "{e}");
    }

    /// Bug this prevents: a duration too long to add up panicking on the overflow instead of
    /// being refused as a usage error.
    #[test]
    fn a_duration_too_long_to_count_is_refused_not_a_panic() {
        let nines = "9".repeat(400);
        for input in [
            format!("{nines}w{nines}w"),
            format!("{nines}w 1s"),
            format!("{nines}ns"),
            "170141183460469231731687303715884105727ns".to_owned(),
            "9223372036854775808s".to_owned(),
        ] {
            let e = parse_seconds(&input).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
        }
        assert_eq!(parse_seconds("1000000000w").unwrap(), 604_800_000_000_000);
    }

    /// Bug this prevents: a no-break space, which a paste from a web page has, cut through its
    /// middle by the message that names it, and the panic that is.
    #[test]
    fn a_character_of_several_bytes_is_named_not_a_panic() {
        for (input, named) in [
            ("1\u{a0}h", "\\u{a0}"),
            ("\u{2003}1h x", "x"),
            ("1h \u{e9}", "\u{e9}"),
            ("1\u{2028}5m", "\\u{2028}"),
            ("\u{ff11}h", "\u{ff11}h"),
        ] {
            let e = parse_seconds(input).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{input:?}: {e}");
            assert!(e.to_string().contains(named), "{input:?}: {e}");
        }
    }

    #[test]
    fn a_long_whole_number_keeps_every_digit() {
        assert_eq!(parse_seconds("9007199254740993s").unwrap(), 9_007_199_254_740_993);
    }

    /// Re-emitted in Go's own canonical form, so the server never sees a spelling its parser
    /// might read differently; `0` means "never on a schedule".
    #[test]
    fn mirror_interval_canonicalises_like_go() {
        let go = |s: &str| s.parse::<MirrorInterval>().map(MirrorInterval::as_go);
        assert_eq!(go("8h").unwrap(), "8h0m0s");
        assert_eq!(go("30m").unwrap(), "0h30m0s");
        assert_eq!(go("10m0s").unwrap(), "0h10m0s");
        assert_eq!(go("1h30m").unwrap(), "1h30m0s");
        assert_eq!(go("0").unwrap(), "0s");
        assert!("0".parse::<MirrorInterval>().unwrap().is_never());
        assert!(!"8h".parse::<MirrorInterval>().unwrap().is_never());
        assert!(go("soon").is_err());
        assert!(go("8").is_err(), "a bare number is as ambiguous here as anywhere");
        let e = go("-1h").unwrap_err();
        assert!(e.to_string().contains("cannot be negative"), "{e}");
    }

    /// Only zero means never: an interval under a second would otherwise truncate to `0s` and
    /// turn the schedule off.
    #[test]
    fn a_sub_second_mirror_interval_is_refused() {
        for typed in ["500ms", "999ms", "1us"] {
            let e = typed.parse::<MirrorInterval>().unwrap_err();
            assert!(e.to_string().contains("less than one"), "{typed}: {e}");
        }
        assert!("0s".parse::<MirrorInterval>().unwrap().is_never());
        assert!("1500ms".parse::<MirrorInterval>().is_err(), "1.5s would be sent as 1s");
        assert!("10m0.9s".parse::<MirrorInterval>().is_err());
        assert_eq!("2000ms".parse::<MirrorInterval>().unwrap().as_go(), "0h0m2s");
    }

    /// What a reader is shown: the non-zero parts, not Go's `0h30m0s`.
    #[test]
    fn a_mirror_interval_reads_compactly() {
        let shown = |s: &str| s.parse::<MirrorInterval>().unwrap().to_string();
        assert_eq!(shown("30m"), "30m");
        assert_eq!(shown("1h30m"), "1h30m");
        assert_eq!(shown("8h"), "8h");
        assert_eq!(shown("90s"), "1m30s");
        assert_eq!(shown("0"), "0s");
        let e = "1000000000w".parse::<MirrorInterval>().unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");
        assert!("2562047h".parse::<MirrorInterval>().is_ok(), "Go's own ceiling still parses");
    }

    #[test]
    fn the_shapes_people_actually_type_all_parse() {
        assert_eq!(parse_seconds("1h25m").unwrap(), 5_100);
        assert_eq!(parse_seconds("90m").unwrap(), 5_400);
        assert_eq!(parse_seconds("2h").unwrap(), 7_200);
        assert_eq!(parse_seconds("45s").unwrap(), 45);
        assert_eq!(parse_seconds("1h25m30s").unwrap(), 5_130);
        assert_eq!(parse_seconds("1.5h").unwrap(), 5_400);
        assert_eq!(parse_seconds("3d").unwrap(), 259_200);
        assert_eq!(parse_seconds("1w").unwrap(), 604_800);
        // Whitespace and mixed case, because both arrive from shells and copy-paste.
        assert_eq!(parse_seconds(" 1h 25m ").unwrap(), 5_100);
    }

    /// Bug this prevents: reading `500ms` as 500 minutes. `m` is a legal unit and a prefix of
    /// `ms`, so a parser that tests one-character units first is off by a factor of 60_000.
    #[test]
    fn milliseconds_are_not_minutes() {
        assert_eq!(parse_nanos("500ms").unwrap(), 500_000_000);
        assert_eq!(parse_nanos("2m").unwrap(), 120 * NANOS_PER_SEC);
        assert_eq!(parse_nanos("1500us").unwrap(), 1_500_000);
        assert_eq!(parse_nanos("1500µs").unwrap(), 1_500_000);
        assert_eq!(parse_nanos("42ns").unwrap(), 42);
    }

    /// Bug this prevents: guessing a unit for a bare number. The API's unit is seconds and a
    /// human's is minutes, so `fjo times add 42 90` is ambiguous by a factor of 60 — and both
    /// readings are plausible enough that nobody would notice the wrong one for weeks.
    #[test]
    fn a_bare_number_is_refused_and_the_message_names_both_readings() {
        let e = parse_seconds("90").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("90m"), "{msg}");
        assert!(msg.contains("90s") || msg.contains("s for seconds"), "{msg}");
    }

    #[test]
    fn malformed_durations_are_rejected() {
        for input in ["", "  ", "h", "1x", "1h m", "abc", "1..5h", "m30"] {
            let e = parse_seconds(input).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{input:?} should be a usage error");
        }
    }

    /// Bug this prevents: accepting `-1h` and silently *reducing* an issue's recorded time,
    /// which the API will happily do.
    #[test]
    fn a_negative_duration_is_refused_and_points_at_delete() {
        let e = parse_seconds("-1h").unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("times delete"), "{msg}");
        assert!(msg.contains("times reset"), "{msg}");
    }

    #[test]
    fn zero_is_refused_because_it_would_record_nothing() {
        assert!(parse_seconds("0").is_err());
        assert!(parse_seconds("0s").is_err());
        // …but zero *nanoseconds* is a legal parse; only recording it is refused.
        assert_eq!(parse_nanos("0").unwrap(), 0);
    }

    #[test]
    fn sub_second_input_that_rounds_to_zero_is_refused_rather_than_recorded_as_nothing() {
        assert!(parse_seconds("100ms").is_err());
        // Rounding is to nearest, so half a second and above survives.
        assert_eq!(parse_seconds("600ms").unwrap(), 1);
    }

    #[test]
    fn formatting_omits_zero_components() {
        assert_eq!(format(0), "0s");
        assert_eq!(format(45), "45s");
        assert_eq!(format(5_100), "1h 25m");
        assert_eq!(format(3_600), "1h");
        assert_eq!(format(90_000), "1d 1h");
        assert_eq!(format(788_400), "1w 2d 3h");
        assert_eq!(format_compact(5_100), "1h25m");
    }

    /// Bug this prevents: a formatter whose output its own parser rejects. Anyone piping
    /// `fjo times list` into `fjo times add` would hit it, and so would every doc example.
    #[test]
    fn every_formatted_duration_parses_back_to_itself() {
        for secs in [1i64, 45, 60, 61, 3_599, 3_600, 5_100, 86_399, 86_400, 604_800, 788_400] {
            let text = format(secs);
            assert_eq!(parse_seconds(&text).unwrap(), secs, "{text:?} did not round-trip");
            let compact = format_compact(secs);
            assert_eq!(parse_seconds(&compact).unwrap(), secs, "{compact:?} did not round-trip");
        }
    }
}
