//! Interface language: the system's by default, or one the user imposes,
//! kept in `$XDG_CONFIG_HOME/deckoder-editor/language` as LittleBigMouse and
//! Meteroscope do. Not in the profile folder: the editor and the daemon watch
//! it, and a profile opened with `-p` would not carry it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use deckoder_i18n::{LANGUAGES, Language, by_tag, set_language, system_language, tr};
use egui::{ComboBox, Ui};

/// Language imposed by the user (`None`: the system's).
static CHOICE: Mutex<Option<Language>> = Mutex::new(None);

fn pref_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("deckoder-editor").join("language"))
}

fn apply(choice: Option<Language>) {
    set_language(choice.unwrap_or_else(system_language));
    *CHOICE.lock().unwrap_or_else(|e| e.into_inner()) = choice;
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
    apply(pref_file().as_deref().and_then(load));
}

/// Language picker: "Automatic (…)" then each language in its own name.
pub fn selector(ui: &mut Ui) {
    let current = *CHOICE.lock().unwrap_or_else(|e| e.into_inner());
    let auto_label = tr!("language.auto", language = system_language().native_name);
    let shown = current.map_or(auto_label.clone(), |l| l.native_name.to_owned());
    let mut wanted = current;
    ComboBox::from_id_salt("deckoder-language")
        .selected_text(shown)
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut wanted, None, auto_label);
            ui.separator();
            for l in LANGUAGES {
                ui.selectable_value(&mut wanted, Some(l), l.native_name);
            }
        })
        .response
        .on_hover_text(tr!("language.tip"));
    if wanted != current {
        apply(wanted);
        if let Some(file) = pref_file()
            && let Err(e) = save(&file, wanted)
        {
            tracing::warn!("language preference {}: {e}", file.display());
        }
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
