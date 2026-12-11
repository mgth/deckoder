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
    let auto_label = tr!("language.auto", language = system.native_name);
    let shown = current.map_or(auto_label.clone(), |l| l.native_name.to_owned());
    let mut wanted = current;
    let mut redetect = false;
    ComboBox::from_id_salt("deckoder-language")
        .selected_text(shown)
        .show_ui(ui, |ui| {
            // Picking "Automatic", even again, reads the desktop's language
            // anew: it may have changed since.
            if ui.selectable_label(current.is_none(), auto_label).clicked() {
                redetect = true;
                wanted = None;
            }
            ui.separator();
            for l in LANGUAGES {
                ui.selectable_value(&mut wanted, Some(l), l.native_name);
            }
        })
        .response
        .on_hover_text(tr!("language.tip"));
    if redetect {
        detect();
        apply(None);
    } else if wanted != current {
        apply(wanted);
    }
    if wanted != current
        && let Some(file) = pref_file()
        && let Err(e) = save(&file, wanted)
    {
        tracing::warn!("language preference {}: {e}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
