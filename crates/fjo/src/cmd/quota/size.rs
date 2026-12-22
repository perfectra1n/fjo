//! How much of a quota is used, as a fraction and as a bar. The sizes themselves are
//! [`crate::args::bytes`]'s.

/// `used / limit` as a percentage, or `None` when there is no limit to be a fraction of. No more
/// than 99 below the limit, so that no rounding makes it look used up.
pub fn percent(used: i64, limit: i64) -> Option<f64> {
    if limit <= 0 {
        return None;
    }
    let percent = used as f64 / limit as f64 * 100.0;
    Some(if used < limit { percent.min(99.0) } else { percent })
}

/// A short usage bar, for the terminal view: `[####------]  42%`.
pub fn bar(used: i64, limit: i64, width: usize) -> String {
    match percent(used, limit) {
        None => "unlimited".to_owned(),
        Some(pct) => {
            let filled = ((pct / 100.0) * width as f64).round().clamp(0.0, width as f64) as usize;
            format!(
                "[{}{}] {pct:>3.0}%",
                "#".repeat(filled),
                "-".repeat(width.saturating_sub(filled))
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::bytes::UNLIMITED;

    /// Bug this prevents: usage drawn as a fraction of `-1`.
    #[test]
    fn no_limit_is_no_fraction() {
        assert_eq!(percent(1_000, UNLIMITED), None);
        assert_eq!(bar(1_000, UNLIMITED, 10), "unlimited");
    }

    #[test]
    fn the_bar_fills_in_proportion_and_never_overflows() {
        assert_eq!(bar(0, 100, 10), "[----------]   0%");
        assert_eq!(bar(50, 100, 10), "[#####-----]  50%");
        assert_eq!(bar(999, 1_000, 10), "[##########]  99%");
        assert_eq!(bar(100, 100, 10), "[##########] 100%");
        // Over quota is the state someone runs this command *in*, so it must render rather than
        // panic on a filled count larger than the width.
        assert_eq!(bar(250, 100, 10), "[##########] 250%");
    }
}
