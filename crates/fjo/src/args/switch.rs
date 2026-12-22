//! A `--x` / `--no-x` flag pair, read as one optional setting.

/// What a `--x` / `--no-x` pair says: turn it on, turn it off, or leave it as it is.
///
/// Declare the pair as two `bool` fields, the second with `overrides_with` the first so the last
/// one typed wins (as `gh` reads `--x --no-x`), and read them with [`Switch::from_flags`]:
///
/// ```ignore
/// /// Block merging while a review requests changes
/// #[arg(long, overrides_with = "no_block_on_rejected_reviews")]
/// pub block_on_rejected_reviews: bool,
/// /// Allow merging while a review requests changes
/// #[arg(long, overrides_with = "block_on_rejected_reviews")]
/// pub no_block_on_rejected_reviews: bool,
/// ```
///
/// An edit sends the field only when the switch is not [`Switch::Untouched`], so a flag nobody
/// typed never resets a setting somebody else chose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Switch {
    /// Neither flag was given.
    #[default]
    Untouched,
    /// `--x`.
    On,
    /// `--no-x`.
    Off,
}

impl Switch {
    /// The pair's two flags, as clap left them.
    pub fn from_flags(on: bool, off: bool) -> Self {
        match (on, off) {
            (true, _) => Self::On,
            (false, true) => Self::Off,
            (false, false) => Self::Untouched,
        }
    }

    /// `Some(true)`, `Some(false)`, or `None` for untouched: the shape an edit body's field takes.
    pub fn get(self) -> Option<bool> {
        match self {
            Self::Untouched => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_maps_on_off_and_absent() {
        assert_eq!(Switch::from_flags(true, false).get(), Some(true));
        assert_eq!(Switch::from_flags(false, true).get(), Some(false));
        assert_eq!(Switch::from_flags(false, false).get(), None);
        assert_eq!(Switch::default(), Switch::Untouched);
    }

    /// The last of `--x --no-x` wins, through `overrides_with` on both fields.
    #[test]
    fn the_last_flag_typed_wins() {
        #[derive(clap::Parser)]
        struct Harness {
            #[arg(long, overrides_with = "no_x")]
            x: bool,
            #[arg(long, overrides_with = "x")]
            no_x: bool,
        }
        let read = |argv: &[&str]| {
            let h = <Harness as clap::Parser>::try_parse_from(argv).expect("parses");
            Switch::from_flags(h.x, h.no_x)
        };
        assert_eq!(read(&["t", "--x", "--no-x"]), Switch::Off);
        assert_eq!(read(&["t", "--no-x", "--x"]), Switch::On);
        assert_eq!(read(&["t"]), Switch::Untouched);
    }
}
