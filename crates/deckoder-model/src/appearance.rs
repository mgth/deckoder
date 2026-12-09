//! What a key looks like.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An sRGB colour, written `"#rrggbb"` or `"#rrggbbaa"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const BLACK: Color = Color::rgb(0, 0, 0);
    pub const WHITE: Color = Color::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("couleur invalide « {0} » : attendu « #rrggbb » ou « #rrggbbaa »")]
pub struct ParseColorError(String);

impl FromStr for Color {
    type Err = ParseColorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseColorError(s.to_owned());
        let hex = s.strip_prefix('#').ok_or_else(err)?;
        if !matches!(hex.len(), 6 | 8) || !hex.is_ascii() {
            return Err(err());
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| err());
        Ok(Color {
            r: byte(0)?,
            g: byte(2)?,
            b: byte(4)?,
            a: if hex.len() == 8 { byte(6)? } else { 255 },
        })
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)?;
        if self.a != 255 {
            write!(f, "{:02x}", self.a)?;
        }
        Ok(())
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextPosition {
    Top,
    Center,
    #[default]
    Bottom,
}

/// Visual description of a key. Every field is optional so that appearances can be
/// layered: profile defaults, then the button, then its "active" style.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Background colour of the key.
    pub background: Option<Color>,
    /// Icon: a file path (SVG, PNG, JPEG), relative to the profile directory or
    /// absolute, or the name of an icon of the desktop icon theme (`"firefox"`).
    pub icon: Option<String>,
    /// Size of the icon relative to the key, 0–1.
    pub icon_scale: Option<f32>,
    /// Label; `\n` makes several lines.
    pub text: Option<String>,
    pub text_position: Option<TextPosition>,
    pub text_color: Option<Color>,
    /// Font size relative to the key height, 0–1.
    pub text_size: Option<f32>,
    pub bold: Option<bool>,
}

impl Appearance {
    /// `self` with every field that `over` sets replaced by `over`'s value.
    pub fn overlay(&self, over: &Appearance) -> Appearance {
        Appearance {
            background: over.background.or(self.background),
            icon: over.icon.clone().or_else(|| self.icon.clone()),
            icon_scale: over.icon_scale.or(self.icon_scale),
            text: over.text.clone().or_else(|| self.text.clone()),
            text_position: over.text_position.or(self.text_position),
            text_color: over.text_color.or(self.text_color),
            text_size: over.text_size.or(self.text_size),
            bold: over.bold.or(self.bold),
        }
    }
}

// Floats are hashed by bit pattern: appearances are hashed to key the render cache,
// where two bit-identical values must give the same key and nothing more is needed.
impl Hash for Appearance {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.background.hash(h);
        self.icon.hash(h);
        self.icon_scale.map(f32::to_bits).hash(h);
        self.text.hash(h);
        self.text_position.hash(h);
        self.text_color.hash(h);
        self.text_size.map(f32::to_bits).hash(h);
        self.bold.hash(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_parses_both_forms() {
        assert_eq!("#ff8000".parse::<Color>().unwrap(), Color::rgb(255, 128, 0));
        let c: Color = "#10203040".parse().unwrap();
        assert_eq!((c.r, c.g, c.b, c.a), (0x10, 0x20, 0x30, 0x40));
        assert_eq!(c.to_string(), "#10203040");
        assert!("ff8000".parse::<Color>().is_err());
        assert!("#ff80".parse::<Color>().is_err());
        assert!("#gg8000".parse::<Color>().is_err());
    }

    #[test]
    fn overlay_keeps_unset_fields() {
        let base = Appearance {
            background: Some(Color::BLACK),
            icon_scale: Some(0.5),
            text: Some("a".into()),
            ..Default::default()
        };
        let over = Appearance {
            icon_scale: Some(0.8),
            ..Default::default()
        };
        let r = base.overlay(&over);
        assert_eq!(r.background, Some(Color::BLACK));
        assert_eq!(r.icon_scale, Some(0.8));
        assert_eq!(r.text.as_deref(), Some("a"));
    }
}
