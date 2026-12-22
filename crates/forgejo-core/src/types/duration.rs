//! Go-style durations (`30s`, `2m`, `1h25m`), parsed.
//!
//! Forgejo's own documentation, its web UI hints and `tea` all write durations the way Go's
//! `time.ParseDuration` reads them, so fjo takes the same spelling everywhere a duration is typed:
//! tracked time on the command line, and settings such as `http_timeout` that `fjo config set`
//! validates here, below the binary.
//!
//! # The grammar
//!
//! * **Units**: `h`, `m`, `s`, plus `ms`, `us`/`µs`, `ns` as in Go, and `d` (24 h) and `w` (7 d)
//!   as documented extensions.
//! * **A bare number is refused**, except `0`, as in Go: `90` could mean seconds or minutes, and
//!   guessing either way is silently wrong. The error names both spellings.
//! * **Fractions are allowed** (`1.5h`), like Go.
//! * **A negative duration is refused**; what a caller does about one is its own message.
//! * **Whitespace between components is allowed**, so `1h 25m` (what fjo prints) parses back.
//!
//! Hand-written rather than delegated: `jiff` reads ISO-8601 (`PT1H25M`) and its own friendly
//! format, but not Go's syntax.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use super::decimal::{self, DecimalError};
use crate::error::{Error, usage};

/// One second, in nanoseconds: everything is accumulated in nanoseconds so `1.5h` and `500ms`
/// are both exact before any rounding.
const NANOS_PER_SEC: i128 = 1_000_000_000;

/// Why a duration did not parse. Displays as the reason alone; the caller adds the input and
/// any advice of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurationError {
    /// Nothing but whitespace.
    Empty,
    /// A leading `-`.
    Negative,
    /// A component that does not start with a number; carries the offending word.
    NotANumber(String),
    /// A number with no unit after it (`90`); carries the number as typed.
    NoUnit(String),
    /// A unit this grammar does not know; carries it.
    UnknownUnit(String),
    /// Signs and whitespace, but no component.
    NothingNamed,
    /// Longer than a [`Duration`] holds.
    TooLong,
}

impl fmt::Display for DurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("it is empty"),
            Self::Negative => f.write_str("it is negative"),
            Self::NotANumber(word) => write!(f, "{word:?} is not a number"),
            Self::NoUnit(n) => {
                write!(f, "{n} has no unit; write {n}m for minutes or {n}s for seconds")
            }
            Self::UnknownUnit(word) => {
                write!(f, "{word:?} is not a unit; use w, d, h, m, s, ms, us or ns")
            }
            Self::NothingNamed => f.write_str("it names no duration"),
            Self::TooLong => f.write_str("that is longer than fjo can represent"),
        }
    }
}

impl std::error::Error for DurationError {}

/// Parse a Go-style duration. `0` alone is zero, as in Go.
pub fn parse_go(input: &str) -> Result<Duration, DurationError> {
    let nanos = parse_go_nanos(input)?;
    let secs = u64::try_from(nanos / NANOS_PER_SEC).map_err(|_| DurationError::TooLong)?;
    let sub = u32::try_from(nanos % NANOS_PER_SEC).map_err(|_| DurationError::TooLong)?;
    Ok(Duration::new(secs, sub))
}

/// [`parse_go`] in nanoseconds, for a caller that rounds or counts further than a [`Duration`].
pub fn parse_go_nanos(input: &str) -> Result<i128, DurationError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(DurationError::Empty);
    }
    if text.starts_with('-') {
        return Err(DurationError::Negative);
    }
    let mut rest = text.trim_start_matches('+');
    // `0` alone is legal in Go and means zero.
    if rest == "0" {
        return Ok(0);
    }

    let mut total: i128 = 0;
    let mut components = 0usize;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
        if digits == 0 {
            return Err(DurationError::NotANumber(first_word(rest).to_owned()));
        }
        let number_text = &rest[..digits];
        rest = &rest[digits..];

        let (unit_len, nanos_per_unit) = unit(rest).ok_or_else(|| {
            if rest.is_empty() {
                DurationError::NoUnit(number_text.to_owned())
            } else {
                DurationError::UnknownUnit(first_word(rest).to_owned())
            }
        })?;
        rest = &rest[unit_len..];

        // Exact, and the sum is checked, so a run of nines is refused rather than a panic.
        let nanos = decimal::times(number_text, nanos_per_unit).map_err(|e| match e {
            DecimalError::Malformed => DurationError::NotANumber(number_text.to_owned()),
            DecimalError::TooLarge => DurationError::TooLong,
        })?;
        total = total.checked_add(nanos).ok_or(DurationError::TooLong)?;
        components += 1;
    }
    if components == 0 {
        return Err(DurationError::NothingNamed);
    }
    Ok(total)
}

/// The nanoseconds one unit is worth, and how many bytes its name took.
///
/// Two-character units are tested before one-character ones: `ms` must not be read as `m`
/// followed by a stray `s`, which would turn 500 milliseconds into 500 minutes.
fn unit(rest: &str) -> Option<(usize, i128)> {
    const MS: i128 = 1_000_000;
    const SEC: i128 = NANOS_PER_SEC;
    const MIN: i128 = 60 * SEC;
    const HOUR: i128 = 60 * MIN;
    const DAY: i128 = 24 * HOUR;
    const WEEK: i128 = 7 * DAY;
    for (name, nanos) in [("ms", MS), ("us", 1_000), ("µs", 1_000), ("μs", 1_000), ("ns", 1)] {
        if rest.starts_with(name) {
            return Some((name.len(), nanos));
        }
    }
    for (name, nanos) in [("w", WEEK), ("d", DAY), ("h", HOUR), ("m", MIN), ("s", SEC)] {
        if rest.starts_with(name) {
            return Some((name.len(), nanos));
        }
    }
    None
}

/// The text up to the next digit or space, or the one character there is before it.
fn first_word(s: &str) -> &str {
    let word = s.split(|c: char| c.is_ascii_digit() || c.is_whitespace()).next().unwrap_or(s);
    if !word.is_empty() {
        return word;
    }
    s.split_inclusive(|_| true).next().unwrap_or(s)
}

// ------------------------------------------------------------------------------ HttpTimeout

/// `http_timeout`: the longest a request may go with nothing moving in either direction before it
/// fails, the wait for the answer included. Not a whole-request deadline: an upload or a download
/// may take as long as it keeps moving, and a request the server is silent on for longer, such as a
/// large migration, is cut off. `None` waits as long as it takes, which is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HttpTimeout(Option<Duration>);

impl HttpTimeout {
    /// No stall timeout.
    pub const NONE: Self = Self(None);

    /// A stall timeout of `d`; zero means none.
    pub fn after(d: Duration) -> Self {
        Self(Some(d).filter(|d| !d.is_zero()))
    }

    /// The timeout, or `None` to wait as long as it takes.
    pub fn get(self) -> Option<Duration> {
        self.0
    }
}

impl FromStr for HttpTimeout {
    type Err = Error;

    /// `0` (or nothing) is no timeout; anything else is a Go duration such as `30s` or `2m`.
    fn from_str(s: &str) -> Result<Self, Error> {
        let text = s.trim();
        if text.is_empty() || text == "0" {
            return Ok(Self::NONE);
        }
        parse_go(text).map(Self::after).map_err(|e| {
            usage(format!(
                "invalid http_timeout {s:?}: {e}. Use a duration such as 30s or 2m, or 0 for none"
            ))
        })
    }
}

impl fmt::Display for HttpTimeout {
    /// `0` for none, else the compact grammar down to the nanosecond (`1m30s`, `1s500ms`,
    /// `250us`), which parses back to the same timeout: a part under a second is never dropped,
    /// so a timeout never prints as `0`, which reads back as none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(d) = self.0 else { return f.write_str("0") };
        let mut rest = d.as_nanos();
        const UNITS: [(&str, u128); 6] = [
            ("h", 3_600_000_000_000),
            ("m", 60_000_000_000),
            ("s", 1_000_000_000),
            ("ms", 1_000_000),
            ("us", 1_000),
            ("ns", 1),
        ];
        for (unit, size) in UNITS {
            let n = rest / size;
            if n > 0 {
                write!(f, "{n}{unit}")?;
                rest -= n * size;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_durations_parse_with_every_unit() {
        assert_eq!(parse_go("1h25m"), Ok(Duration::from_secs(5_100)));
        assert_eq!(parse_go("1.5h"), Ok(Duration::from_secs(5_400)));
        assert_eq!(parse_go(" 1h 25m "), Ok(Duration::from_secs(5_100)));
        assert_eq!(parse_go("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_go("2w"), Ok(Duration::from_secs(14 * 86_400)));
        assert_eq!(parse_go("0"), Ok(Duration::ZERO));
    }

    #[test]
    fn go_durations_name_what_is_wrong() {
        assert_eq!(parse_go(""), Err(DurationError::Empty));
        assert_eq!(parse_go("-1h"), Err(DurationError::Negative));
        assert_eq!(parse_go("90"), Err(DurationError::NoUnit("90".into())));
        assert_eq!(parse_go("1x"), Err(DurationError::UnknownUnit("x".into())));
        assert_eq!(parse_go("h"), Err(DurationError::NotANumber("h".into())));
        assert_eq!(parse_go("+"), Err(DurationError::NothingNamed));
        assert_eq!(parse_go("99999999999999999w"), Err(DurationError::TooLong));
    }

    /// Bug this prevents: `http_timeout = 30` read as thirty of some unit nobody chose, or `0`
    /// read as "time out at once".
    #[test]
    fn http_timeout_parses_go_durations_and_zero_means_none() {
        assert_eq!("30s".parse::<HttpTimeout>().unwrap().get(), Some(Duration::from_secs(30)));
        assert_eq!("2m".parse::<HttpTimeout>().unwrap().get(), Some(Duration::from_secs(120)));
        assert_eq!("0".parse::<HttpTimeout>().unwrap(), HttpTimeout::NONE);
        assert_eq!("0s".parse::<HttpTimeout>().unwrap(), HttpTimeout::NONE);
        assert_eq!("".parse::<HttpTimeout>().unwrap(), HttpTimeout::NONE);
        let e = "30".parse::<HttpTimeout>().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("30s for seconds"), "{e}");
    }

    #[test]
    fn http_timeout_displays_what_it_parses() {
        for text in ["0", "30s", "1m30s", "2h", "1s500ms", "250ms", "1ms500us", "1ns", "2h1ns"] {
            assert_eq!(text.parse::<HttpTimeout>().unwrap().to_string(), text);
        }
    }

    /// Bug this prevents: `config list` showing a timeout that `config set` reads back as
    /// another: `1.5s` printed as `1s`, or 500 microseconds as `0ms`, which is no timeout at
    /// all. Every duration, down to the nanosecond, prints as text that parses to itself.
    #[test]
    fn http_timeout_round_trips_through_its_display() {
        // A fixed xorshift sequence: many durations, the same ones each run.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let edges = [1, 999, 1_000, 1_000_000, 999_999_999, 1_000_000_000, 3_600_000_000_001];
        let random = (0..2_000).map(|_| {
            // Up to a week, at every precision from whole hours down to nanoseconds.
            let nanos = next() % (7 * 24 * 3_600 * 1_000_000_000);
            nanos - nanos % [1, 1_000, 1_000_000, 1_000_000_000][(next() % 4) as usize]
        });
        for nanos in edges.into_iter().chain(random).filter(|n| *n > 0) {
            let timeout = HttpTimeout::after(Duration::from_nanos(nanos));
            let shown = timeout.to_string();
            assert_ne!(shown, "0", "{nanos}ns printed as no timeout");
            assert_eq!(shown.parse::<HttpTimeout>().unwrap(), timeout, "{nanos}ns as {shown}");
        }
    }
}
