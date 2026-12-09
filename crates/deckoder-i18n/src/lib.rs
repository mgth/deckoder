//! Interface strings, on the model of LittleBigMouse, Omniphony Studio and
//! Meteroscope: one JSON catalogue per language (key → text), embedded at
//! build time, English as the fallback for a missing entry.
//!
//! ```ignore
//! ui.button(tr!("menu.save"));
//! self.info(tr!("status.key_copied", pos = p));   // "Key {pos} copied"
//! ```
//!
//! The language is process-wide (one interface per process) and changes on the
//! fly: egui redraws every frame. Tests check that every catalogue has the
//! keys and `{placeholders}` of English, so the fallback never hides a gap.
//!
//! Adding a language: `locales/<tag>.json` with every key of `en.json`, and
//! one entry in [`LANGUAGES`] and `SOURCES`.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A language on offer: its BCP 47 tag and its name written in itself, the way
/// a reader looking for it recognises it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Language {
    pub tag: &'static str,
    pub native_name: &'static str,
}

/// Supported languages, English (the fallback) first. One catalogue per
/// primary subtag: `fr-CA` reads French, `pt-PT` would read `pt-BR`.
pub const LANGUAGES: [Language; 2] = [
    Language {
        tag: "en",
        native_name: "English",
    },
    Language {
        tag: "fr",
        native_name: "Français",
    },
];

/// Catalogues, in the order of [`LANGUAGES`].
const SOURCES: [&str; LANGUAGES.len()] = [
    include_str!("../locales/en.json"),
    include_str!("../locales/fr.json"),
];

type Catalog = HashMap<&'static str, &'static str>;

fn catalogs() -> &'static [Catalog] {
    static PARSED: OnceLock<Vec<Catalog>> = OnceLock::new();
    PARSED.get_or_init(|| {
        SOURCES
            .iter()
            .zip(LANGUAGES)
            .map(|(src, lang)| {
                let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(src)
                    .unwrap_or_else(|e| panic!("catalogue {}.json: {e}", lang.tag));
                map.into_iter()
                    .filter_map(|(k, v)| {
                        let v = v.as_str()?.to_owned();
                        // Parsed once, kept for the life of the process.
                        Some((
                            &*Box::leak(k.into_boxed_str()),
                            &*Box::leak(v.into_boxed_str()),
                        ))
                    })
                    .collect()
            })
            .collect()
    })
}

/// Index in [`LANGUAGES`] of the language `tr` reads.
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// The language in force.
pub fn language() -> Language {
    LANGUAGES[CURRENT.load(Ordering::Relaxed)]
}

/// Switches the interface to `lang`.
pub fn set_language(lang: Language) {
    let i = LANGUAGES.iter().position(|l| *l == lang).unwrap_or(0);
    CURRENT.store(i, Ordering::Relaxed);
}

/// The language with this exact tag, as saved in a preference.
pub fn by_tag(tag: &str) -> Option<Language> {
    LANGUAGES.iter().copied().find(|l| l.tag == tag.trim())
}

/// The environment's language, mapped onto a catalogue; English if none fits.
///
/// The POSIX variables come first, so a shell can still force a language:
/// `LANGUAGE` (GNU's list of preferences, `fr:en`, which KDE sets), then
/// `LC_ALL`, `LC_MESSAGES` and `LANG`. The system's preferred languages follow,
/// for a desktop that sets none of them.
pub fn system_language() -> Language {
    let env = |key| std::env::var(key).ok();
    let preferences = env("LANGUAGE")
        .into_iter()
        .flat_map(|list| list.split(':').map(str::to_owned).collect::<Vec<_>>());
    let variables = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(env);
    first_supported(
        preferences
            .chain(variables)
            .chain(sys_locale::get_locales()),
    )
}

/// The first of `candidates` that [`resolve`]s, else English. Apart from the
/// environment so that its rules are tested without touching it.
fn first_supported(candidates: impl IntoIterator<Item = String>) -> Language {
    candidates
        .into_iter()
        .find_map(|tag| resolve(&tag))
        .unwrap_or(LANGUAGES[0])
}

/// Maps any tag (`fr-CA`, `fr_FR.UTF-8`, `de_DE@euro`, `zh-Hant-TW`…) onto a
/// supported language by its primary subtag, as LittleBigMouse does. `None`
/// for a language without a catalogue and for the `C`/`POSIX` locale.
pub fn resolve(tag: &str) -> Option<Language> {
    let lower = tag.trim().replace('_', "-").to_ascii_lowercase();
    let lower = lower.split(['.', '@']).next().unwrap_or("");
    let primary = lower.split('-').next().unwrap_or("");
    if primary.is_empty() || primary == "c" || primary == "posix" {
        return None;
    }
    LANGUAGES
        .iter()
        .copied()
        .find(|l| l.tag.split('-').next() == Some(primary))
}

/// Text of `key` in the current language, else in English, else the key.
pub fn tr(key: &'static str) -> &'static str {
    let cats = catalogs();
    cats[CURRENT.load(Ordering::Relaxed)]
        .get(key)
        .or_else(|| cats[0].get(key))
        .copied()
        .unwrap_or(key)
}

/// Replaces the named parameters `{name}` of `template`.
pub fn fill(template: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

/// `tr!("key")` → `&'static str`; `tr!("key", n = 3, name = x)` → `String`.
///
/// The key must be a literal: a test checks that every key the code cites is
/// in `en.json`, and that `en.json` holds no key the code no longer cites.
#[macro_export]
macro_rules! tr {
    ($key:literal) => {
        $crate::tr($key)
    };
    ($key:literal, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::fill(
            $crate::tr($key),
            &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),+],
        )
    };
}

#[cfg(test)]
mod tests;
