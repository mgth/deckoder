//! Interface language: the system's by default, or one the user imposes,
//! kept in `$XDG_CONFIG_HOME/deckoder-editor/language` as LittleBigMouse and
//! Meteroscope do. Not in the profile folder: the editor and the daemon watch
//! it, and a profile opened with `-p` would not carry it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use deckoder_i18n::{LANGUAGES, Language, by_tag, config_home, set_language, system_language, tr};
use egui::{ComboBox, Ui};

/// The user's choice, and the system's language as detected: one value for
/// the "Automatic (…)" label and for the texts, read again only when the
/// user picks "Automatic", not on every frame.
struct State {
    /// Imposed by the user; `None`: the system's.
    choice: Option<Language>,
    system: Language,
}

static STATE: Mutex<State> = Mutex::new(State {
    choice: None,
    system: LANGUAGES[0],
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Under an absolute configuration folder only: an empty or relative
/// `XDG_CONFIG_HOME` would move the choice with the working directory.
fn pref_file() -> Option<PathBuf> {
    Some(config_home()?.join("deckoder-editor").join("language"))
}

/// Applies `choice`, the system's language as last detected if `None`.
fn apply(choice: Option<Language>) {
    let mut state = state();
    state.choice = choice;
    set_language(choice.unwrap_or(state.system));
}

/// Reads the system's language again (the desktop's may have changed).
fn detect() {
    let system = system_language();
    state().system = system;
}

/// Reads the saved preference, `None` (the system's) if there is none or it
/// names no language on offer.
fn load(file: &Path) -> Option<Language> {
    by_tag(&std::fs::read_to_string(file).ok()?)
}

fn save(file: &Path, choice: Option<Language>) -> std::io::Result<()> {
    match choice {
        Some(lang) => {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(file, lang.tag)
        }
        None => match std::fs::remove_file(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        },
    }
}

/// To call at startup, before the first frame.
pub fn init() {
    // Read once, even when a language is imposed: the list still names it.
    detect();
    apply(pref_file().as_deref().and_then(load));
}

/// Language picker: "Automatic (…)" then each language in its own name.
pub fn selector(ui: &mut Ui) {
    let (current, system) = {
        let state = state();
        (state.choice, state.system)
    };
    if let Some(choice) = picker(ui, current, system) {
        choose(choice);
    }
}

/// Draws the picker; `Some` with the entry clicked, even the one already
/// selected: another editor may have saved a different choice since.
fn picker(ui: &mut Ui, current: Option<Language>, system: Language) -> Option<Option<Language>> {
    let auto_label = tr!("language.auto", language = system.native_name);
    let shown = current.map_or(auto_label.clone(), |l| l.native_name.to_owned());
    let mut picked = None;
    ComboBox::from_id_salt("deckoder-language")
        .selected_text(shown)
        .show_ui(ui, |ui| {
            if ui.selectable_label(current.is_none(), auto_label).clicked() {
                picked = Some(None);
            }
            ui.separator();
            for l in LANGUAGES {
                if ui
                    .selectable_label(current == Some(l), l.native_name)
                    .clicked()
                {
                    picked = Some(Some(l));
                }
            }
        })
        .response
        .on_hover_text(tr!("language.tip"));
    picked
}

/// Applies the choice just made and saves it, even when it looks unchanged,
/// so that the last choice made in any editor is the one kept. "Automatic"
/// reads the desktop's language anew: it may have changed since.
fn choose(choice: Option<Language>) {
    if choice.is_none() {
        detect();
    }
    apply(choice);
    if let Some(file) = pref_file()
        && let Err(e) = save(&file, choice)
    {
        tracing::warn!("language preference {}: {e}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// Clicking an entry reports it even when it is already selected, so
    /// that it is saved again over what another editor may have written.
    #[test]
    fn clicking_the_selected_entry_picks_it_again() {
        use egui::{Event, PointerButton, Pos2, Rect};
        let fr = by_tag("fr").unwrap();
        let auto_label = tr!("language.auto", language = fr.native_name);
        for (current, label, expected) in [
            (Some(fr), fr.native_name.to_owned(), Some(fr)),
            (None, auto_label, None),
        ] {
            let ctx = egui::Context::default();
            // Records the widgets' labels, so an entry can be found by name.
            ctx.all_styles_mut(|s| s.debug.show_interactive_widgets = true);
            let frame = |events: Vec<Event>| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 300.0))),
                    events,
                    ..Default::default()
                };
                let (mut combo, mut picked) = (Rect::NOTHING, None);
                let mut out = ctx.run_ui(input, |ui| {
                    picked = picker(ui, current, fr);
                    combo = ui.min_rect();
                });
                out.textures_delta.clear();
                (combo, picked)
            };
            let click = |pos: Pos2| {
                [true, false].map(|pressed| Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                })
            };
            let (combo, picked) = frame(vec![]);
            assert_eq!(picked, None, "nothing clicked yet");
            let [down, up] = click(combo.center());
            frame(vec![Event::PointerMoved(combo.center()), down]);
            frame(vec![up]);
            frame(vec![]);
            // The entry in the open list, not the button showing the choice.
            let entry = ctx.viewport(|v| {
                let widgets = &v.prev_pass.widgets;
                widgets.layers().find_map(|(_, list)| {
                    list.iter()
                        .find(|w| {
                            !combo.contains(w.rect.center())
                                && widgets.info(w.id).and_then(|i| i.label.as_deref())
                                    == Some(label.as_str())
                        })
                        .map(|w| w.rect.center())
                })
            });
            let entry = entry.unwrap_or_else(|| panic!("the list shows {label}"));
            let [down, up] = click(entry);
            frame(vec![Event::PointerMoved(entry), down]);
            let (_, picked) = frame(vec![up]);
            assert_eq!(picked, Some(expected), "{label}");
        }
    }

    #[test]
    fn preference_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deckoder-editor").join("language");
        assert_eq!(load(&file), None);
        let fr = by_tag("fr");
        save(&file, fr).unwrap();
        assert_eq!(load(&file), fr);
        save(&file, None).unwrap();
        assert!(!file.exists());
        // Removing an absent preference is not an error.
        save(&file, None).unwrap();
    }

    #[test]
    fn unknown_saved_tag_means_system() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("language");
        std::fs::write(&file, "tlh").unwrap();
        assert_eq!(load(&file), None);
    }
}
