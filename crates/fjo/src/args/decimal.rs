//! A decimal number times a unit, exactly.
//!
//! A size and a duration are both `1.5` of something, counted in whole small units. An `f64`
//! holds 53 bits of that, so a byte count above 2^53 came back as another one; this reads the
//! digits as they are.

/// Why a number was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecimalError {
    /// Not digits with at most one `.` among them.
    Malformed,
    /// More units than an `i128` counts.
    TooLarge,
}

/// Digits past this many after the point are dropped: a unit is at most a week of nanoseconds,
/// and 10^-18 of one is far below the half unit the rounding turns on.
const FRACTION_DIGITS: usize = 18;

/// `text` (`10`, `1.5`, `.5`) times `unit`, rounded to the nearest whole number.
pub(super) fn times(text: &str, unit: i128) -> Result<i128, DecimalError> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !digits(whole) || !digits(fraction) {
        return Err(DecimalError::Malformed);
    }
    // Only digits are left, so the one way either fails to parse is by being too long.
    let number = |s: &str| if s.is_empty() { Ok(0) } else { s.parse::<i128>() };
    let kept = fraction.get(..FRACTION_DIGITS).unwrap_or(fraction);
    let scale = 10_i128.pow(kept.len() as u32);
    let part = number(kept).map_err(|_| DecimalError::TooLarge)? * unit;
    number(whole)
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .and_then(|n| n.checked_add((part + scale / 2) / scale))
        .ok_or(DecimalError::TooLarge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decimal_is_read_exactly() {
        assert_eq!(times("9007199254740993", 1), Ok(9_007_199_254_740_993));
        assert_eq!(times("1.5", 1024), Ok(1536));
        assert_eq!(times(".5", 1024), Ok(512));
        assert_eq!(times("2.", 10), Ok(20));
        assert_eq!(times("0.1", 1), Ok(0));
        assert_eq!(times("0.5", 1), Ok(1));
        assert_eq!(times(&format!("1.{}", "3".repeat(60)), 3), Ok(4));
        assert_eq!(times(&"9".repeat(60), 1), Err(DecimalError::TooLarge));
        for bad in ["", ".", "1.2.3", "1e3", "+1", "-1", "1,5"] {
            assert_eq!(times(bad, 1), Err(DecimalError::Malformed), "{bad:?}");
        }
    }
}
