//! Label and project-column colours.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A label or column colour: `rgb` or `rrggbb` hex, with or without a leading `#`.
///
/// Held as `#` plus the digits in lowercase, which is the form Forgejo answers with once the `#`
/// is added, so a colour read from `fjo label list` pastes straight back into `-c`. Three digits
/// stay three digits: Forgejo accepts both widths, and expanding one on the way in would change
/// what the server stores. [`rgb`](Self::rgb) expands them for painting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HexColor {
    /// `#` and three or six lowercase hex digits.
    text: String,
}

impl HexColor {
    /// The colour as the API takes it, e.g. `#e11d21`.
    pub fn as_api(&self) -> &str {
        &self.text
    }

    /// The colour's red, green and blue components. A three-digit colour has each digit
    /// doubled, as CSS reads it: `f80` is `ff8800`.
    pub fn rgb(&self) -> (u8, u8, u8) {
        let digits: Vec<u8> = self.text.bytes().skip(1).filter_map(hex_value).collect();
        match digits.as_slice() {
            [r, g, b] => (r * 17, g * 17, b * 17),
            [r1, r0, g1, g0, b1, b0] => (r1 * 16 + r0, g1 * 16 + g0, b1 * 16 + b0),
            // Unreachable by construction: `from_str` admits three or six hex digits only.
            _ => (0, 0, 0),
        }
    }
}

/// One hex digit's value. `None` for anything else.
fn hex_value(b: u8) -> Option<u8> {
    char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok())
}

impl fmt::Display for HexColor {
    /// The API form, as [`as_api`](Self::as_api).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// A colour that is not `rgb` or `rrggbb` hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseColorError {
    /// What was given, as given.
    pub input: String,
}

impl fmt::Display for ParseColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a colour; write it as RRGGBB or RGB hex, e.g. e11d21", self.input)
    }
}

impl std::error::Error for ParseColorError {}

impl FromStr for HexColor {
    type Err = ParseColorError;

    /// Checked here rather than left to the server, so the refusal can say what the format is;
    /// Forgejo's own is "color is not valid".
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.trim();
        let hex = hex.strip_prefix('#').unwrap_or(hex);
        if (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self { text: format!("#{}", hex.to_ascii_lowercase()) })
        } else {
            Err(ParseColorError { input: s.to_owned() })
        }
    }
}

impl TryFrom<String> for HexColor {
    type Error = ParseColorError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<HexColor> for String {
    fn from(c: HexColor) -> Self {
        c.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color(s: &str) -> HexColor {
        s.parse().unwrap()
    }

    #[test]
    fn the_api_form_is_a_hash_and_lowercase_digits_whatever_was_typed() {
        assert_eq!(color("f00").as_api(), "#f00");
        assert_eq!(color("#E11D21").as_api(), "#e11d21");
        assert_eq!(color(" e11d21 ").to_string(), "#e11d21");
    }

    #[test]
    fn three_digits_expand_when_painted() {
        assert_eq!(color("f00").rgb(), (255, 0, 0));
        assert_eq!(color("#f80").rgb(), (0xff, 0x88, 0x00));
        assert_eq!(color("e11d21").rgb(), (0xe1, 0x1d, 0x21));
    }

    /// A named colour is the mistake people actually make, and the message has to name the
    /// format rather than repeat the server's "color is not valid".
    #[test]
    fn anything_but_three_or_six_hex_digits_is_refused_with_the_format() {
        for bad in ["", "#", "red", "#12345", "1234567", "ggg", "##fff"] {
            let e = bad.parse::<HexColor>().expect_err(bad);
            assert!(e.to_string().contains("RRGGBB"), "{e}");
        }
    }

    #[test]
    fn serializes_as_the_api_form() {
        assert_eq!(serde_json::to_string(&color("F00")).unwrap(), r##""#f00""##);
        assert_eq!(serde_json::from_str::<HexColor>(r#""e11d21""#).unwrap(), color("#e11d21"));
        assert!(serde_json::from_str::<HexColor>(r#""red""#).is_err());
    }
}
