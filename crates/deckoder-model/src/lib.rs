//! Deckoder profile model.
//!
//! A profile is plain data (TOML files) describing layers of buttons. The layer stack
//! decides, for each key, which layer's button is shown.

mod action;
mod appearance;
mod geometry;
mod layer;
mod profile;
mod stack;

pub use action::{Action, LaunchMode, LayerOp};
pub use appearance::{Appearance, Color, ParseColorError, TextPosition};
pub use geometry::{ParsePosError, ParseZoneError, Pos, Zone};
pub use layer::{ActiveStyle, Button, Layer};
pub use profile::{
    DECK_FILE, DeckSettings, FileError, LAYERS_DIR, LoadError, Profile, RenderOptions,
};
pub use stack::{Cell, LayerStack};
