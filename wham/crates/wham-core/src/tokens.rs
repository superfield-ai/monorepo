//! Design tokens: named values a host or a kit supplies to restyle wham.
//!
//! wham defines the mechanism and a neutral default. It names no product and ships no brand
//! palette. A kit builds a [`TokenTable`] (a light and a dark [`TokenSet`]) and hands it to
//! [`Theme::from_table`](crate::theme::Theme::from_table). Names are free strings. The
//! [`names`] module lists the ones widgets read.

use std::collections::BTreeMap;

use crate::batch::TextStyle;
use crate::types::Color;

/// Token names that wham widgets read. Any other name is carried for the kit's own use.
pub mod names {
    pub const BACKGROUND: &str = "background";
    pub const SURFACE: &str = "surface";
    pub const TEXT: &str = "text";
    pub const TEXT_MUTED: &str = "text_muted";
    pub const PRIMARY: &str = "primary";
    pub const ERROR: &str = "error";
    pub const SUCCESS: &str = "success";
    pub const FOCUS_RING: &str = "focus_ring";
    /// Text-style token names for the three [`TextRole`](crate::theme::TextRole)s.
    pub const BODY: &str = "body";
    pub const LABEL: &str = "label";
    pub const HEADING: &str = "heading";
}

/// A text-style token: a family from the font registry, a weight and a size in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct TextToken {
    /// Family (with weight and slant) declared in the font registry. `None` is the registry's
    /// default family.
    pub style: TextStyle,
    /// Size in logical pixels, before `font_scale`.
    pub size: f32,
}

impl TextToken {
    pub fn new(style: TextStyle, size: f32) -> Self {
        Self { style, size }
    }
}

/// One set of named tokens: colours, lengths, radii and text styles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenSet {
    pub colors: BTreeMap<String, Color>,
    /// Spacings, sizes and other lengths in logical pixels.
    pub lengths: BTreeMap<String, f32>,
    /// Corner radii in logical pixels.
    pub radii: BTreeMap<String, f32>,
    pub text_styles: BTreeMap<String, TextToken>,
}

impl TokenSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn color(mut self, name: impl Into<String>, color: Color) -> Self {
        self.colors.insert(name.into(), color);
        self
    }

    /// A colour from `#rgb`, `#rrggbb` or `#rrggbbaa`. Returns `Err` when `hex` is not one.
    pub fn color_hex(self, name: impl Into<String>, hex: &str) -> Result<Self, TokenError> {
        let color = parse_hex(hex).ok_or_else(|| TokenError::BadHex(hex.to_string()))?;
        Ok(self.color(name, color))
    }

    pub fn length(mut self, name: impl Into<String>, value: f32) -> Self {
        self.lengths.insert(name.into(), value);
        self
    }

    pub fn radius(mut self, name: impl Into<String>, value: f32) -> Self {
        self.radii.insert(name.into(), value);
        self
    }

    pub fn text_style(mut self, name: impl Into<String>, token: TextToken) -> Self {
        self.text_styles.insert(name.into(), token);
        self
    }

    /// Add every token of `other`, replacing same-named ones.
    pub fn merge(&mut self, other: &TokenSet) {
        self.colors
            .extend(other.colors.iter().map(|(k, v)| (k.clone(), *v)));
        self.lengths
            .extend(other.lengths.iter().map(|(k, v)| (k.clone(), *v)));
        self.radii
            .extend(other.radii.iter().map(|(k, v)| (k.clone(), *v)));
        self.text_styles.extend(
            other
                .text_styles
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
}

/// The light and dark variants of a token vocabulary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TokenTable {
    pub light: TokenSet,
    pub dark: TokenSet,
}

impl TokenTable {
    pub fn variant(&self, dark: bool) -> &TokenSet {
        if dark {
            &self.dark
        } else {
            &self.light
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
    BadHex(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::BadHex(s) => write!(f, "not a #rgb, #rrggbb or #rrggbbaa colour: {s:?}"),
        }
    }
}

impl std::error::Error for TokenError {}

/// Parse `#rgb`, `#rrggbb` or `#rrggbbaa` into a [`Color`].
pub fn parse_hex(hex: &str) -> Option<Color> {
    let digits = hex.strip_prefix('#')?;
    if !digits.is_ascii() {
        return None;
    }
    let byte = |s: &str| u8::from_str_radix(s, 16).ok().map(|v| v as f32 / 255.0);
    let (r, g, b, a) = match digits.len() {
        3 => {
            let n = |i: usize| byte(&digits[i..=i]).map(|v| v * 17.0);
            (n(0)?, n(1)?, n(2)?, 1.0)
        }
        6 => (
            byte(&digits[0..2])?,
            byte(&digits[2..4])?,
            byte(&digits[4..6])?,
            1.0,
        ),
        8 => (
            byte(&digits[0..2])?,
            byte(&digits[2..4])?,
            byte(&digits[4..6])?,
            byte(&digits[6..8])?,
        ),
        _ => return None,
    };
    Some(Color::rgba(r, g, b, a))
}

/// `#rrggbb`, or `#rrggbbaa` when the colour is not opaque.
pub fn to_hex(c: Color) -> String {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if q(c.a) == 255 {
        format!("#{:02x}{:02x}{:02x}", q(c.r), q(c.g), q(c.b))
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", q(c.r), q(c.g), q(c.b), q(c.a))
    }
}

/// WCAG 2.x contrast ratio between two colours, from 1.0 to 21.0. Alpha is ignored.
pub fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn relative_luminance(c: Color) -> f32 {
    let lin = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        for hex in ["#000000", "#ffffff", "#1a1a1a", "#2b5cb8", "#336699cc"] {
            assert_eq!(to_hex(parse_hex(hex).unwrap()), hex);
        }
        assert_eq!(to_hex(parse_hex("#fa0").unwrap()), "#ffaa00");
    }

    #[test]
    fn bad_hex_is_refused() {
        for bad in ["", "fff", "#ff", "#ggg", "#12345", "#1234567", "#é12"] {
            assert!(parse_hex(bad).is_none(), "{bad:?}");
        }
        assert!(TokenSet::new().color_hex("x", "nope").is_err());
    }

    #[test]
    fn contrast_known_values() {
        let black = parse_hex("#000000").unwrap();
        let white = parse_hex("#ffffff").unwrap();
        assert!((contrast_ratio(black, white) - 21.0).abs() < 0.01);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 1e-4);
        // #767676 on white is the well-known 4.54:1 boundary grey.
        let grey = parse_hex("#767676").unwrap();
        assert!((contrast_ratio(grey, white) - 4.54).abs() < 0.02);
    }

    #[test]
    fn merge_replaces_same_names() {
        let mut a = TokenSet::new().length("gap", 4.0).radius("r", 2.0);
        a.merge(&TokenSet::new().length("gap", 8.0).length("pad", 6.0));
        assert_eq!(a.lengths["gap"], 8.0);
        assert_eq!(a.lengths["pad"], 6.0);
        assert_eq!(a.radii["r"], 2.0);
    }
}
