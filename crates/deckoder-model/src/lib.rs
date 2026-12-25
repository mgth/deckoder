//! Deckoder profile model.
//!
//! A profile is plain data (TOML files) describing layers of buttons. The layer stack
//! decides, for each key, which layer's button is shown.

mod action;
mod app;
mod appearance;
mod edit;
mod geometry;
mod layer;
mod profile;
mod save;
mod stack;
mod system;

pub use action::{Action, LaunchMode, LayerOp, MAX_WAIT_SECONDS, Typed, is_web_url, typed_parts};
pub use app::{APP_KEY, AppCommand, AppContext, ContextValue, FocusedApp, context_matches};
pub use appearance::{Appearance, Color, ParseColorError, TextPosition};
pub use edit::{EditError, valid_layer_name};
pub use geometry::{ParsePosError, ParseZoneError, Pos, Zone};
pub use layer::{ActiveStyle, Button, Layer};
pub use profile::{
    ClearTypeOptions, DECK_FILE, DeckSettings, FileError, KeyboardSettings, LAYERS_DIR, LoadError,
    Profile, RenderOptions, SCRIPT_EXT, SCRIPTS_DIR,
};
pub use save::{layer_to_toml, settings_to_toml};
pub use stack::{Cell, LayerStack};
pub use system::{AudioDevice, ParseVolumeError, VolumeChange, WindowInfo};
