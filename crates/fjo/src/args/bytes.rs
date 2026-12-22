//! Byte sizes, in and out.
//!
//! Quota limits are `int64` bytes on the wire and nobody types `10737418240`. This module is the
//! two directions of that: [`human`] for reading and [`ByteLimit`] for the command line.
//!
//! # `-1` is unlimited
//!
//! Forgejo spells "no limit" as `-1`, and a rule with limit `-1` is the normal way to *exempt*
//! a group from a default. Rendering that as `-1 B` (or, worse, as `18.4 EiB` after an unsigned
//! cast) is the single most confusing thing this module could do, so [`human`] special-cases it
//! and [`ByteLimit`] accepts both `-1` and the word `unlimited`.
//!
//! # Binary units, labelled as such
//!
//! Every unit is a power of 1024, on the way in as on the way out. Forgejo's web UI shows binary
//! units, so [`human`] prints them, as `KiB`, the spelling that means nothing else. [`ByteLimit`]
//! takes `10G`, `10GB` and `10GiB` for the same 10 × 1024³ bytes, so a size reads back as it was
//! printed whichever way it is typed. Forgejo's own `app.ini` reads `GB` as 10⁹, which is why the
//! flags' help says so.

use std::str::FromStr;

use forgejo_core::types::decimal::{self, DecimalError};

use super::Refusal;

/// "no limit", as Forgejo spells it.
pub const UNLIMITED: i64 = -1;

/// The units, smallest first, and how many times two is doubled to make one.
const UNITS: [(&str, u32); 5] = [("KiB", 10), ("MiB", 20), ("GiB", 30), ("TiB", 40), ("PiB", 50)];

/// A quota limit as typed: bytes, a size with a unit, or no limit at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteLimit(i64);

impl ByteLimit {
    /// The limit as the API takes it: bytes, or [`UNLIMITED`].
    pub fn get(self) -> i64 {
        self.0
    }
}

impl FromStr for ByteLimit {
    type Err = Refusal;

    fn from_str(s: &str) -> Result<Self, Refusal> {
        parse(s).map(Self)
    }
}

/// A byte count for a human: `1.5 GiB`, `912 B`, `unlimited`.
///
/// To the nearest tenth of a unit, or the hundredth when that is the whole of it, so a limit set
/// as `10.25GiB` is shown as one. A whole number of ten or more has no `.0`, which a size only close to one keeps. A size that rounds up
/// to 1024 of a unit is one of the next.
pub fn human(bytes: i64) -> String {
    if bytes == UNLIMITED {
        return "unlimited".to_owned();
    }
    // Any other negative is not something Forgejo documents. Printing it rather than clamping
    // keeps the surprise visible instead of turning it into a plausible-looking number.
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let n = i128::from(bytes);
    let rounded = |parts: i128, shift: u32| (n * parts + (1 << (shift - 1))) >> shift;
    let (unit, shift) = UNITS
        .into_iter()
        .find(|&(_, shift)| rounded(10, shift) < 10_240)
        .unwrap_or(UNITS[UNITS.len() - 1]);
    let hundredths = rounded(100, shift);
    if decimal::times(&format!("{}.{:02}", hundredths / 100, hundredths % 100), 1 << shift) == Ok(n)
        && hundredths % 10 != 0
    {
        return format!("{}.{:02} {unit}", hundredths / 100, hundredths % 100);
    }
    let whole = n >> shift;
    if whole >= 10 && whole << shift == n {
        return format!("{whole} {unit}");
    }
    // Not past what an `i64` holds, which is a hair under 8192 PiB.
    let tenths = rounded(10, shift).min(81_919);
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

/// A size a user typed: `10GiB`, `500 MB`, `1024`, `-1`, `unlimited`.
///
/// A bare number is bytes, matching the API. That is safe here in a way it is not for durations:
/// the API's unit *is* bytes and there is no plausible second reading.
fn parse(input: &str) -> Result<i64, Refusal> {
    let text = input.trim();
    let lower = text.to_ascii_lowercase();
    if matches!(lower.as_str(), "unlimited" | "none" | "-1" | "inf" | "infinite") {
        return Ok(UNLIMITED);
    }
    let digits = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let (number, suffix) = text.split_at(digits);
    let suffix = suffix.trim().to_ascii_lowercase();
    let shift = match suffix.as_str() {
        "" | "b" => 0,
        // `kb` is accepted as binary rather than decimal on purpose: someone typing `--bytes
        // 10GB` at a shell means the same thing they mean by `10G`, and a 7% surprise in a quota
        // is worse than a pedantic unit.
        _ => {
            let unit = UNITS.into_iter().find(|(name, _)| {
                let name = name.to_ascii_lowercase();
                suffix == name || suffix == name.replace('i', "") || suffix == name[..1]
            });
            unit.ok_or_else(|| bad(input))?.1
        }
    };
    let bytes = match decimal::times(number, 1 << shift) {
        Ok(bytes) => i64::try_from(bytes).map_err(|_| too_large(input))?,
        Err(DecimalError::TooLarge) => return Err(too_large(input)),
        Err(DecimalError::Malformed) => return Err(bad(input)),
    };
    // A limit of 0 allows nothing, which no size above it says.
    if bytes == 0 && number.contains(|c| matches!(c, '1'..='9')) {
        return Err(Refusal::new(format!(
            "{input:?} is less than one byte; write 0 for a limit that allows nothing"
        )));
    }
    Ok(bytes)
}

fn too_large(input: &str) -> Refusal {
    Refusal::new(format!(
        "{input:?} is too large; the largest size is {} bytes, just under 8192 PiB. For no limit, \
         write `unlimited`",
        i64::MAX
    ))
}

fn bad(input: &str) -> Refusal {
    Refusal::new(format!(
        "{input:?} is not a size; write bytes (1048576) or a unit (512MiB, 10G, 1.5TiB), or \
         `unlimited` / -1 for no limit"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents — the one the task singles out: rendering Forgejo's `-1` as a size.
    /// Cast to unsigned it becomes 16 EiB, which looks like a real, generous quota; printed
    /// literally it is `-1 B`, which looks like a bug. Neither tells the truth.
    #[test]
    fn minus_one_is_unlimited_not_a_size() {
        assert_eq!(human(UNLIMITED), "unlimited");
        assert_eq!(parse("-1").unwrap(), UNLIMITED);
        assert_eq!(parse("unlimited").unwrap(), UNLIMITED);
        assert_eq!(parse("none").unwrap(), UNLIMITED);
    }

    #[test]
    fn sizes_render_in_binary_units_labelled_as_binary() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(912), "912 B");
        assert_eq!(human(1_024), "1.0 KiB");
        assert_eq!(human(1_536), "1.5 KiB");
        assert_eq!(human(10 * 1_024), "10 KiB");
        assert_eq!(human(1_610_612_736), "1.5 GiB");
        // KiB rather than KB, because a mislabelled unit is a 2.4% error per level and nobody
        // notices until a capacity plan is 7% wrong.
        assert!(!human(1_024).contains("KB"));
    }

    #[test]
    fn units_are_accepted_in_every_spelling_someone_types() {
        assert_eq!(parse("1024").unwrap(), 1_024);
        assert_eq!(parse("1KiB").unwrap(), 1_024);
        assert_eq!(parse("1kb").unwrap(), 1_024);
        assert_eq!(parse("1K").unwrap(), 1_024);
        assert_eq!(parse("512MiB").unwrap(), 536_870_912);
        assert_eq!(parse("10G").unwrap(), 10_737_418_240);
        assert_eq!(parse("1.5TiB").unwrap(), 1_649_267_441_664);
        assert_eq!(parse(" 500 MB ").unwrap(), 524_288_000);
    }

    #[test]
    fn malformed_sizes_are_usage_errors_that_name_the_forms() {
        for input in ["", "big", "10 quatloos", "-5G", "1.2.3M"] {
            let e = parse(input).unwrap_err();
            assert!(e.to_string().contains("unlimited"), "{input:?}: {e}");
        }
    }

    /// Bug this prevents: a whole number of bytes read through a float and stored as another, a
    /// size past the largest quietly made the largest, and a size too small to count made a limit
    /// of 0, which allows nothing.
    #[test]
    fn a_size_is_stored_as_typed_or_refused() {
        assert_eq!(parse("9007199254740993").unwrap(), 9_007_199_254_740_993);
        assert_eq!(parse("9223372036854775807").unwrap(), i64::MAX);
        assert_eq!(parse("8191P").unwrap(), 8191 << 50);
        assert_eq!(parse("0").unwrap(), 0);
        assert_eq!(parse("0.0K").unwrap(), 0);
        for input in ["9223372036854775808", "8192P", "8192.0PiB", "99999999999999999999999999T"] {
            assert!(parse(input).unwrap_err().to_string().contains("too large"), "{input}");
        }
        for input in ["0.0001K", "0.4"] {
            assert!(
                parse(input).unwrap_err().to_string().contains("less than one byte"),
                "{input}"
            );
        }
    }

    /// Bug this prevents: `10.4 GiB` shown as `10 GiB`, and 1048575 bytes as `1024 KiB`.
    #[test]
    fn a_size_is_shown_to_a_tenth_and_never_as_1024_of_a_unit() {
        assert_eq!(human(parse("10.4GiB").unwrap()), "10.4 GiB");
        assert_eq!(human(parse("10.25GiB").unwrap()), "10.25 GiB");
        assert_eq!(human(1_048_575), "1.0 MiB");
        assert_eq!(human(1_023), "1023 B");
        assert_eq!(human(1_000 * 1_024), "1000 KiB");
        assert_eq!(human(i64::MAX), "8191.9 PiB");
        assert_eq!(human(-2), "-2 B");
    }

    /// Every size printed is one this reads, within a twentieth of the unit printed, and a size
    /// typed with up to two decimals comes back as itself.
    #[test]
    fn a_printed_size_reads_back_as_nearly_the_same() {
        // A walk over the whole range: every power of two, its neighbours, and steps between.
        let mut sizes = vec![0_i64, 1, i64::MAX];
        for shift in 1..63 {
            let power = 1_i64 << shift;
            sizes.extend([power - 1, power, power + 1]);
            sizes.extend((1..40).map(|n| power + ((power as i128 * n * 37 / 1_481) as i64)));
        }
        for bytes in sizes {
            let text = human(bytes);
            let back = parse(&text).unwrap_or_else(|e| panic!("{bytes}: {text}: {e}"));
            let (_, unit) = text.split_once(' ').unwrap();
            let shift = UNITS.iter().find(|(name, _)| *name == unit).map_or(0, |(_, s)| *s);
            let off = back.abs_diff(bytes);
            // At the very top the tenth below is printed, for the one above is no `i64`.
            let slack = if bytes == i64::MAX { 10 } else { 20 };
            assert!(off <= (1 << shift) / slack, "{bytes} is shown as {text}, which is {back}");
            assert!(!text.starts_with("1024") || unit == "PiB", "{bytes}: {text}");
        }
        for hundredths in (0..102_400).step_by(37) {
            for (unit, _) in UNITS {
                let typed = format!("{}.{:02}{unit}", hundredths / 100, hundredths % 100);
                let bytes = parse(&typed).unwrap();
                assert_eq!(parse(&human(bytes)).unwrap(), bytes, "{typed}: {}", human(bytes));
            }
        }
    }

    /// Bug this prevents: every formatted size failing to parse back, which would make
    /// `fjo quota rules list --json limit` unusable as input to `fjo quota rules edit`.
    #[test]
    fn round_numbers_round_trip_through_both_directions() {
        for bytes in [0i64, 1_024, 536_870_912, 10_737_418_240] {
            let text = human(bytes);
            assert_eq!(parse(&text).unwrap(), bytes, "{text:?}");
        }
    }
}
