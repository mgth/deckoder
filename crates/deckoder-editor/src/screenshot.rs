//! `DECKODER_SCREENSHOT=file.png`: captures the window once the layout settled, then
//! quits. `DECKODER_LAYER`, `DECKODER_SELECT` (`row,col`) and `DECKODER_TEST=1` set
//! the state shown first, `DECKODER_CODE` the script open in the code panel; `DECKODER_FRAME` the frame captured (5 by default).

use std::sync::atomic::{AtomicU32, Ordering};

use crate::app::EditorApp;

pub fn step(app: &mut EditorApp, ctx: &egui::Context) {
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    let Some(path) = std::env::var_os("DECKODER_SCREENSHOT") else {
        return;
    };
    let n = FRAMES.fetch_add(1, Ordering::Relaxed);
    let at: u32 = std::env::var("DECKODER_FRAME")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    if n == 0 {
        let layer = std::env::var("DECKODER_LAYER").ok();
        let pos = std::env::var("DECKODER_SELECT")
            .ok()
            .and_then(|s| s.parse().ok());
        let test = std::env::var_os("DECKODER_TEST").is_some();
        let code = std::env::var("DECKODER_CODE").ok();
        app.select_for_screenshot(layer, pos, test, code);
    }
    if n < at {
        ctx.request_repaint();
    }
    if n == at {
        ctx.request_screenshot(move |img| {
            let [w, h] = img.resolution();
            let rgba: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
            if let Err(e) =
                image::save_buffer(&path, &rgba, w as u32, h as u32, image::ColorType::Rgba8)
            {
                eprintln!("capture impossible : {e}");
                std::process::exit(1);
            }
            std::process::exit(0);
        });
        ctx.request_repaint();
    }
}
