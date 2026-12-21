//! A colour flag on an `edit` command, which can also clear the colour.

use std::str::FromStr;

use forgejo_core::types::HexColor;

use super::Refusal;

/// What an `edit` command's colour flag asks for: a new colour, or none at all.
///
/// An empty value (`--hex ""`) is [`ColorEdit::Clear`]; anything else must be a [`HexColor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColorEdit {
    /// Paint it this colour.
    Set(HexColor),
    /// Take the colour off.
    Clear,
}

impl ColorEdit {
    /// The colour to paint, or `None` to take it off.
    pub fn color(&self) -> Option<&HexColor> {
        match self {
            Self::Set(color) => Some(color),
            Self::Clear => None,
        }
    }

    /// The value the API takes: the colour, or the empty string Forgejo stores as "no colour".
    pub fn as_api(&self) -> &str {
        match self {
            Self::Set(color) => color.as_api(),
            Self::Clear => "",
        }
    }
}

impl FromStr for ColorEdit {
    type Err = Refusal;

    fn from_str(s: &str) -> Result<Self, Refusal> {
        if s.trim().is_empty() {
            return Ok(Self::Clear);
        }
        s.parse().map(Self::Set).map_err(|e| Refusal::new(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_value_clears_and_anything_else_is_a_colour() {
        assert_eq!("".parse::<ColorEdit>(), Ok(ColorEdit::Clear));
        assert_eq!("  ".parse::<ColorEdit>(), Ok(ColorEdit::Clear));
        let set = "#E11D21".parse::<ColorEdit>().expect("a colour");
        assert_eq!(set.as_api(), "#e11d21");
        assert_eq!(ColorEdit::Clear.as_api(), "");
        let refused = "red".parse::<ColorEdit>().expect_err("not a colour");
        assert!(refused.to_string().contains("RRGGBB"), "{refused}");
    }
}
