//! `deckoder`: the profile editor.

mod app;
mod code;
mod disk;
mod doc;
mod drop;
mod icon;
mod language;
mod live;
#[cfg(feature = "screenshot")]
mod screenshot;
mod widgets;

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser)]
#[command(version, about = "Éditeur de profils Deckoder")]
struct Cli {
    /// Profile directory (default: $XDG_CONFIG_HOME/deckoder).
    #[arg(long, short)]
    profile: Option<PathBuf>,
    #[arg(long, default_value_t = 4)]
    rows: u8,
    #[arg(long, default_value_t = 8)]
    cols: u8,
}

fn main() -> eframe::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    language::init();
    let dir = cli.profile.unwrap_or_else(default_profile_dir);
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Deckoder")
        .with_app_id("deckoder")
        .with_inner_size([1400.0, 760.0])
        .with_min_inner_size([900.0, 520.0])
        .with_drag_and_drop(true);
    // On X11 the window carries the icon; on Wayland the compositor takes it
    // from deckoder.desktop, found through the app id.
    if let Some(icon) = icon::rgba(128) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Deckoder",
        options,
        Box::new(move |cc| Ok(Box::new(app::EditorApp::new(cc, dir, cli.rows, cli.cols)))),
    )
}

fn default_profile_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("deckoder")
}
